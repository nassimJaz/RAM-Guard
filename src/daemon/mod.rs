//! Daemon `ram-guardiand` : une seule boucle `poll()`, mémoire verrouillée (R-01, R-02).
//!
//! En M1, il observe et notifie ; il n'agit sur aucun processus, quel que soit le mode.

mod ipc;
mod notify;

use std::io;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::mm::MlockAllFlags;

use crate::config::Config;
use crate::proto::{self, MAX_WHY, Request, Response};
use crate::psi::{self, PsiFile, PsiSnapshot, StallKind, Trigger};
use crate::ringlog::{Record, RingLog};
use crate::state::{Level, StateMachine, Transition};
use crate::vmstat::{VmCounters, VmstatFile};

const MIN_KERNEL: (u32, u32) = (6, 4);
const WINDOW_US: u32 = 2_000_000;
const LOG_CAPACITY: usize = 512;
/// Période d'échantillonnage hors `NORMAL`, pour suivre la descente.
const ACTIVE_TICK: Timespec = Timespec {
    tv_sec: 1,
    tv_nsec: 0,
};

pub fn run() -> io::Result<()> {
    check_kernel()?;
    let mut cfg = Config::load().unwrap_or_else(|e| {
        eprintln!("config illisible, valeurs par défaut utilisées : {e}");
        Config::default()
    });

    let th = cfg.thresholds;
    let triggers = [
        (StallKind::Some, th.watch_some, Level::Watch),
        (StallKind::Some, th.warning_some, Level::Warning),
        (StallKind::Full, th.critical_full, Level::Critical),
    ]
    .map(|(kind, pct, level)| {
        Trigger::new(
            psi::SYSTEM_MEMORY,
            kind,
            psi::stall_us_for_percent(pct, WINDOW_US),
            WINDOW_US,
        )
        .map(|t| (t, level))
    });
    let triggers: Vec<(Trigger, Level)> = triggers.into_iter().collect::<io::Result<_>>()?;

    let mut psi_file = PsiFile::open(psi::SYSTEM_MEMORY)?;
    let mut vm_file = VmstatFile::open()?;
    let mut server = ipc::Server::bind(&proto::socket_path())?;
    let mut notifier = notify::Notifier::new();
    let mut log = RingLog::new(LOG_CAPACITY);

    let memory_locked = match rustix::mm::mlockall(MlockAllFlags::CURRENT | MlockAllFlags::FUTURE) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("mlockall impossible ({e}) : le daemon peut geler avec le système");
            false
        }
    };

    let start = Instant::now();
    let now_ms = || start.elapsed().as_millis() as u64;
    let mut machine = StateMachine::new(cfg.thresholds, now_ms());
    let mut level_since_unix_ms = unix_ms();
    let mut snap = psi_file.read()?;
    let mut prev_vm: VmCounters = vm_file.read()?;
    let mut prev_vm_ms = now_ms();
    eprintln!(
        "ram-guardiand démarré : mode {}, mémoire verrouillée : {memory_locked}",
        cfg.mode.as_str()
    );

    loop {
        let mut trigger_ready = [false; 3];
        let mut listener_ready = false;
        let mut client_ready = [false; ipc::MAX_CLIENTS];
        {
            let mut fds: Vec<PollFd<'_>> = Vec::with_capacity(4 + ipc::MAX_CLIENTS);
            fds.extend(triggers.iter().map(|(t, _)| PollFd::new(t, PollFlags::PRI)));
            let listener = server.listener_fd();
            fds.push(PollFd::new(&listener, PollFlags::IN));
            let clients: Vec<_> = server.client_fds().collect();
            fds.extend(clients.iter().map(|fd| PollFd::new(fd, PollFlags::IN)));

            let timeout = (machine.level() != Level::Normal).then_some(&ACTIVE_TICK);
            match rustix::event::poll(&mut fds, timeout) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            for (i, fd) in fds.iter().enumerate() {
                let ev = fd.revents();
                if i < triggers.len() {
                    if ev.contains(PollFlags::ERR) {
                        return Err(io::Error::other("trigger PSI invalidé par le noyau"));
                    }
                    trigger_ready[i] = ev.contains(PollFlags::PRI);
                } else if i == triggers.len() {
                    listener_ready = ev.contains(PollFlags::IN);
                } else {
                    client_ready[i - triggers.len() - 1] = !ev.is_empty();
                }
            }
        }

        let now = now_ms();
        let fired = trigger_ready.iter().any(|&r| r);
        if fired || machine.level() != Level::Normal {
            snap = psi_file.read()?;
            let vm_now = vm_file.read()?;
            let rates = vm_now.rates_since(&prev_vm, now - prev_vm_ms);
            prev_vm = vm_now;
            prev_vm_ms = now;

            let mut record = |t: Transition| {
                log.push(Record {
                    unix_ms: unix_ms(),
                    from: t.from,
                    to: t.to,
                    cause: t.cause,
                    some_avg10: snap.some.avg10,
                    full_avg10: snap.full.avg10,
                    vm: rates,
                });
                level_since_unix_ms = unix_ms();
                notifier.on_transition(&t, &snap);
            };
            for (i, (_, level)) in triggers.iter().enumerate() {
                if trigger_ready[i]
                    && let Some(t) = machine.trigger(now, *level)
                {
                    record(t);
                }
            }
            if let Some(t) = machine.sample(now, &snap) {
                record(t);
            }
        }

        if listener_ready {
            server.accept_all();
        }
        let status = Status {
            level: machine.level(),
            level_since_unix_ms,
            psi: snap,
            memory_locked,
            notifications: notifier.available(),
        };
        server.service(&client_ready, |req| handle(req, &mut cfg, &status, &log));

        if machine.level() == Level::Normal && log.has_unflushed() {
            log.flush_to(&mut io::stderr().lock());
        }
    }
}

struct Status {
    level: Level,
    level_since_unix_ms: u64,
    psi: PsiSnapshot,
    memory_locked: bool,
    notifications: bool,
}

fn handle(req: Request, cfg: &mut Config, status: &Status, log: &RingLog) -> Response {
    match req {
        Request::Status => Response::Status {
            level: status.level,
            mode: cfg.mode,
            level_since_unix_ms: status.level_since_unix_ms,
            psi: status.psi,
            memory_locked: status.memory_locked,
            notifications: status.notifications,
        },
        Request::SetMode { mode } => {
            let previous = cfg.mode;
            cfg.mode = mode;
            match cfg.save() {
                Ok(()) => Response::Mode { mode },
                Err(e) => {
                    cfg.mode = previous;
                    Response::Error {
                        message: format!("config non enregistrée : {e}"),
                    }
                }
            }
        }
        Request::Why { last } => Response::Why {
            records: log.last(last.min(MAX_WHY)).copied().collect(),
        },
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn check_kernel() -> io::Result<()> {
    let uname = rustix::system::uname();
    let release = uname.release().to_string_lossy();
    let mut parts = release
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse::<u32>().ok());
    let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if version < MIN_KERNEL {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("noyau {release} : RAM Guardian demande Linux ≥ 6.4 (triggers PSI sans root)"),
        ));
    }
    Ok(())
}
