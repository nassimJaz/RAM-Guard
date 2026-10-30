//! Journal des décisions en mémoire (R-04) : capacité fixe, aucune allocation après `new`.
//!
//! Il est vidé vers stderr (donc journald) seulement hors crise, car journald peut bloquer
//! pendant le thrashing.

use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::psi::Pressure;
use crate::state::{Cause, Level};
use crate::vmstat::VmRates;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub unix_ms: u64,
    pub from: Level,
    pub to: Level,
    pub cause: Cause,
    /// Pression mesurée sur la dernière seconde : ce qui a causé la transition.
    pub pressure: Pressure,
    pub some_avg10: f32,
    pub full_avg10: f32,
    pub vm: VmRates,
    /// Ce que le daemon a fait à cette transition.
    #[serde(default)]
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    None,
    /// Conteneurs Docker mis en pause.
    Paused(u16),
    /// Conteneurs Docker relancés.
    Resumed(u16),
}

impl Action {
    pub fn describe(self) -> String {
        match self {
            Action::None => String::from("-"),
            Action::Paused(n) => format!("pause {n}"),
            Action::Resumed(n) => format!("relance {n}"),
        }
    }
}

pub struct RingLog {
    slots: Box<[Option<Record>]>,
    next: usize,
    /// Nombre d'entrées écrites mais pas encore vidées vers stderr.
    unflushed: usize,
}

impl RingLog {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            slots: vec![None; capacity].into_boxed_slice(),
            next: 0,
            unflushed: 0,
        }
    }

    pub fn push(&mut self, rec: Record) {
        self.slots[self.next] = Some(rec);
        self.next = (self.next + 1) % self.slots.len();
        self.unflushed = (self.unflushed + 1).min(self.slots.len());
    }

    /// Les `n` dernières entrées, de la plus ancienne à la plus récente.
    pub fn last(&self, n: usize) -> impl Iterator<Item = &Record> {
        let cap = self.slots.len();
        let n = n.min(cap);
        (0..n).filter_map(move |i| self.slots[(self.next + cap - n + i) % cap].as_ref())
    }

    pub fn has_unflushed(&self) -> bool {
        self.unflushed > 0
    }

    pub fn flush_to(&mut self, out: &mut impl Write) {
        let pending = self.unflushed;
        for rec in self.last(pending) {
            let _ = writeln!(
                out,
                "{} -> {} ({:?}) some={:.1}% full={:.1}% some10={:.2} full10={:.2} refault/s={:.0} pswpin/s={:.0} majflt/s={:.0} action={}",
                rec.from.as_str(),
                rec.to.as_str(),
                rec.cause,
                rec.pressure.some_pct,
                rec.pressure.full_pct,
                rec.some_avg10,
                rec.full_avg10,
                rec.vm.refault_per_s,
                rec.vm.pswpin_per_s,
                rec.vm.majfault_per_s,
                rec.action.describe(),
            );
        }
        self.unflushed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ms: u64) -> Record {
        Record {
            unix_ms: ms,
            from: Level::Normal,
            to: Level::Watch,
            cause: Cause::Sustained,
            pressure: Pressure::default(),
            some_avg10: 6.0,
            full_avg10: 0.0,
            vm: VmRates::default(),
            action: Action::None,
        }
    }

    #[test]
    fn keeps_the_most_recent_entries() {
        let mut log = RingLog::new(3);
        for ms in 1..=5 {
            log.push(rec(ms));
        }
        let kept: Vec<u64> = log.last(10).map(|r| r.unix_ms).collect();
        assert_eq!(kept, [3, 4, 5]);
        let tail: Vec<u64> = log.last(2).map(|r| r.unix_ms).collect();
        assert_eq!(tail, [4, 5]);
    }

    #[test]
    fn flush_writes_only_new_entries() {
        let mut log = RingLog::new(4);
        log.push(rec(1));
        let mut out = Vec::new();
        log.flush_to(&mut out);
        log.push(rec(2));
        log.flush_to(&mut out);
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 2);
        assert!(!log.has_unflushed());
    }
}
