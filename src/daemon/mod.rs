//! Daemon `ram-guardiand` : une seule boucle `poll()`, mémoire verrouillée (R-01, R-02).
//!
//! En M1, il observe et notifie ; il n'agit sur aucun processus, quel que soit le mode.

mod bus;
mod ipc;
mod notify;

use std::io;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::mm::MlockAllFlags;

use crate::config::Config;
use crate::proto::{self, MAX_WHY, Request, Response};
use crate::psi::{self, Pressure, PsiFile, PsiSnapshot, StallKind, Trigger};
use crate::ringlog::{Record, RingLog};
use crate::state::{Level, StateMachine};
use crate::vmstat::{VmCounters, VmstatFile};

const MIN_KERNEL: (u32, u32) = (6, 4);
const WINDOW_US: u32 = 2_000_000;
const LOG_CAPACITY: usize = 512;
/// Période de mesure hors `NORMAL` ou pendant une montée à confirmer.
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
    let mut snap_ms = now_ms();
    let mut pressure = Pressure::default();
    let mut prev_vm: VmCounters = vm_file.read()?;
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

            let timeout = machine.needs_sampling().then_some(&ACTIVE_TICK);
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
        // Le plus haut trigger qui a sonné ; un trigger seul ne fait que lancer les mesures.
        let fired = triggers
            .iter()
            .zip(trigger_ready)
            .filter(|(_, ready)| *ready)
            .map(|((_, level), _)| *level)
            .max_by_key(|level| level.rank());
        if fired.is_some() || machine.needs_sampling() {
            let prev = snap;
            snap = psi_file.read()?;
            let measured = Pressure::between(&prev, &snap, now - snap_ms);
            let vm_now = vm_file.read()?;
            let rates = vm_now.rates_since(&prev_vm, now - snap_ms);
            snap_ms = now;
            prev_vm = vm_now;
            if let Some(m) = measured {
                pressure = m;
            }

            if let Some(t) = machine.observe(now, fired, measured.as_ref()) {
                log.push(Record {
                    unix_ms: unix_ms(),
                    from: t.from,
                    to: t.to,
                    cause: t.cause,
                    pressure,
                    some_avg10: snap.some.avg10,
                    full_avg10: snap.full.avg10,
                    vm: rates,
                });
                level_since_unix_ms = unix_ms();
                notifier.on_transition(&t, &pressure);
            }
        }

        if listener_ready {
            server.accept_all();
        }
        let status = Status {
            level: machine.level(),
            level_since_unix_ms,
            psi: snap,
            pressure,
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
    pressure: Pressure,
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
            pressure: status.pressure,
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
