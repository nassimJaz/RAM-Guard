//! Notifications bureau via `org.freedesktop.Notifications` (F-09).
//!
//! Un échec D-Bus est journalisé et ne fait jamais tomber le daemon.

use std::io;
use std::time::{Duration, Instant};

use super::bus::{Bus, Call, Writer};
use crate::psi::Pressure;
use crate::state::{Level, Transition};

const MIN_INTERVAL: Duration = Duration::from_secs(10);
const RECONNECT_DELAY: Duration = Duration::from_secs(10);

pub struct Notifier {
    bus: Option<Bus>,
    retry_at: Option<Instant>,
    replaces_id: u32,
    last_sent: Option<Instant>,
    last_level: Level,
}

impl Notifier {
    pub fn new() -> Self {
        let mut n = Self {
            bus: None,
            retry_at: None,
            replaces_id: 0,
            last_sent: None,
            last_level: Level::Normal,
        };
        n.connect();
        n
    }

    pub fn available(&self) -> bool {
        self.bus.is_some()
    }

    /// `note` décrit une action du daemon (conteneurs mis en pause ou relancés) : elle est
    /// toujours notifiée, même quand la transition seule ne le serait pas.
    pub fn on_transition(&mut self, t: &Transition, pressure: &Pressure, note: Option<&str>) {
        let now = Instant::now();
        let fallback = || {
            note.map(|_| match t.to {
                Level::Critical => ("Pression mémoire critique", String::new(), 2u8),
                _ => ("Pression mémoire en baisse", String::new(), 0u8),
            })
        };
        let Some((summary, mut body, urgency)) = self.message(t, pressure, now).or_else(fallback)
        else {
            return;
        };
        if let Some(note) = note {
            if !body.is_empty() {
                body.push(' ');
            }
            body.push_str(note);
        }
        match self.send(summary, &body, urgency) {
            Ok(()) => {
                self.last_sent = Some(now);
                self.last_level = t.to;
            }
            Err(e) => {
                eprintln!("échec de notification : {e}");
                self.bus = None;
                self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
            }
        }
    }

    fn message(
        &self,
        t: &Transition,
        pressure: &Pressure,
        now: Instant,
    ) -> Option<(&'static str, String, u8)> {
        Some(match t.to {
            Level::Warning | Level::Critical => {
                let recent = self
                    .last_sent
                    .is_some_and(|at| now.duration_since(at) < MIN_INTERVAL);
                if recent && t.to.rank() <= self.last_level.rank() {
                    return None;
                }
                if t.to == Level::Critical {
                    (
                        "Pression mémoire critique",
                        format!(
                            "Tout est bloqué {:.0} % du temps : le système commence à geler.",
                            pressure.full_pct
                        ),
                        2u8,
                    )
                } else {
                    (
                        "Pression mémoire élevée",
                        format!(
                            "Des processus attendent la mémoire {:.0} % du temps : un build lourd risque de geler le poste.",
                            pressure.some_pct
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
            _ => return None,
        })
    }

    fn connect(&mut self) {
        match Bus::session() {
            Ok(bus) => {
                self.bus = Some(bus);
                self.retry_at = None;
            }
            Err(e) => {
                eprintln!("notifications indisponibles : {e}");
                self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
            }
        }
    }

    fn send(&mut self, summary: &str, body: &str, urgency: u8) -> io::Result<()> {
        if self.bus.is_none() && self.retry_at.is_none_or(|at| Instant::now() >= at) {
            self.connect();
        }
        let Some(bus) = &mut self.bus else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "pas de bus de session",
            ));
        };

        // Notify(app_name s, replaces_id u, app_icon s, summary s, body s,
        //        actions as, hints a{sv}, expire_timeout i) -> u
        let mut w = Writer::default();
        w.string("RAM Guardian");
        w.u32(self.replaces_id);
        w.string("dialog-warning");
        w.string(summary);
        w.string(body);
        let actions = w.begin_array(4);
        w.end_array(actions);
        let hints = w.begin_array(8);
        w.pad(8);
        w.string("urgency");
        w.signature("y");
        w.u8(urgency);
        w.end_array(hints);
        w.i32(-1);

        let reply = bus.call(&Call {
            destination: "org.freedesktop.Notifications",
            path: "/org/freedesktop/Notifications",
            interface: "org.freedesktop.Notifications",
            member: "Notify",
            signature: "susssasa{sv}i",
            body: &w.buf,
        })?;
        if let Some(id) = reply.get(..4) {
            self.replaces_id = u32::from_le_bytes([id[0], id[1], id[2], id[3]]);
        }
        Ok(())
    }
}
