//! Notifications bureau via `org.freedesktop.Notifications` (F-09).
//!
//! Un échec D-Bus est journalisé et ne fait jamais tomber le daemon.

use std::time::{Duration, Instant};

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;

use crate::psi::PsiSnapshot;
use crate::state::{Level, Transition};

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const CALL_TIMEOUT: Duration = Duration::from_millis(300);
const MIN_INTERVAL: Duration = Duration::from_secs(10);
const RECONNECT_DELAY: Duration = Duration::from_secs(10);

pub struct Notifier {
    conn: Option<Connection>,
    retry_at: Option<Instant>,
    replaces_id: u32,
    last_sent: Option<Instant>,
    last_level: Level,
}

impl Notifier {
    pub fn new() -> Self {
        let mut n = Self {
            conn: None,
            retry_at: None,
            replaces_id: 0,
            last_sent: None,
            last_level: Level::Normal,
        };
        n.connect();
        n
    }

    pub fn available(&self) -> bool {
        self.conn.is_some()
    }

    pub fn on_transition(&mut self, t: &Transition, snap: &PsiSnapshot) {
        let now = Instant::now();
        let (summary, body, urgency) = match t.to {
            Level::Warning | Level::Critical => {
                let recent = self
                    .last_sent
                    .is_some_and(|at| now.duration_since(at) < MIN_INTERVAL);
                if recent && t.to.rank() <= self.last_level.rank() {
                    return;
                }
                if t.to == Level::Critical {
                    (
                        "Pression mémoire critique",
                        format!(
                            "full avg10 = {:.0} % : le système commence à geler.",
                            snap.full.avg10
                        ),
                        2u8,
                    )
                } else {
                    (
                        "Pression mémoire élevée",
                        format!(
                            "some avg10 = {:.0} % : un build lourd risque de geler le poste.",
                            snap.some.avg10
                        ),
                        1u8,
                    )
                }
            }
            Level::Normal if self.last_level.rank() >= Level::Warning.rank() => (
                "Pression mémoire retombée",
                String::from("Retour à la normale."),
                0u8,
            ),
            _ => return,
        };
        if self.send(summary, &body, urgency) {
            self.last_sent = Some(now);
            self.last_level = t.to;
        }
    }

    fn connect(&mut self) {
        match Connection::new_session() {
            Ok(c) => {
                self.conn = Some(c);
                self.retry_at = None;
            }
            Err(e) => {
                eprintln!("notifications indisponibles : {e}");
                self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
            }
        }
    }

    fn send(&mut self, summary: &str, body: &str, urgency: u8) -> bool {
        if self.conn.is_none() && self.retry_at.is_none_or(|at| Instant::now() >= at) {
            self.connect();
        }
        let Some(conn) = &self.conn else { return false };

        let mut hints = PropMap::new();
        hints.insert(
            "urgency".into(),
            Variant(Box::new(urgency) as Box<dyn RefArg>),
        );
        let proxy = conn.with_proxy(DEST, PATH, CALL_TIMEOUT);
        let result: Result<(u32,), dbus::Error> = proxy.method_call(
            DEST,
            "Notify",
            (
                "RAM Guardian",
                self.replaces_id,
                "dialog-warning",
                summary,
                body,
                Vec::<&str>::new(),
                hints,
                -1i32,
            ),
        );
        match result {
            Ok((id,)) => {
                self.replaces_id = id;
                true
            }
            Err(e) => {
                eprintln!("échec de notification : {e}");
                self.conn = None;
                self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
                false
            }
        }
    }
}
