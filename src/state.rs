//! Machine à états (cahier v2, §3). Pure : le temps est passé en paramètre.
//!
//! Hystérésis asymétrique : on monte d'état tout de suite (trigger ou échantillon),
//! on ne redescend qu'après `calm_secs` continus sous le seuil.

use serde::{Deserialize, Serialize};

use crate::psi::PsiSnapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Level {
    Normal,
    Watch,
    Warning,
    Critical,
    Recovery,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Normal => "NORMAL",
            Level::Watch => "WATCH",
            Level::Warning => "WARNING",
            Level::Critical => "CRITICAL",
            Level::Recovery => "RECOVERY",
        }
    }

    /// Rang d'escalade ; `Recovery` se place juste sous `Critical`.
    pub fn rank(self) -> u8 {
        match self {
            Level::Normal => 0,
            Level::Watch => 1,
            Level::Warning => 2,
            Level::Recovery => 3,
            Level::Critical => 4,
        }
    }

    fn step_down(self) -> Level {
        match self {
            Level::Watch => Level::Normal,
            Level::Warning => Level::Watch,
            other => other,
        }
    }
}

/// Seuils en pourcentage `avg10` (valeurs de départ du cahier, à calibrer).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    pub watch_some: f32,
    pub warning_some: f32,
    pub critical_full: f32,
    pub recovery_full: f32,
    pub calm_secs: u32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            watch_some: 5.0,
            warning_some: 20.0,
            critical_full: 10.0,
            recovery_full: 2.0,
            calm_secs: 30,
        }
    }
}

impl Thresholds {
    pub fn classify(&self, snap: &PsiSnapshot) -> Level {
        if snap.full.avg10 >= self.critical_full {
            Level::Critical
        } else if snap.some.avg10 >= self.warning_some {
            Level::Warning
        } else if snap.some.avg10 >= self.watch_some {
            Level::Watch
        } else {
            Level::Normal
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Trigger,
    Sample,
    Calm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub from: Level,
    pub to: Level,
    pub at_ms: u64,
    pub cause: Cause,
}

pub struct StateMachine {
    thresholds: Thresholds,
    level: Level,
    since_ms: u64,
    calm_since_ms: Option<u64>,
}

impl StateMachine {
    pub fn new(thresholds: Thresholds, now_ms: u64) -> Self {
        Self {
            thresholds,
            level: Level::Normal,
            since_ms: now_ms,
            calm_since_ms: None,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn since_ms(&self) -> u64 {
        self.since_ms
    }

    /// Un trigger noyau a franchi le seuil de `level`.
    pub fn trigger(&mut self, now_ms: u64, level: Level) -> Option<Transition> {
        self.escalate(now_ms, level, Cause::Trigger)
    }

    /// Nouvel échantillon PSI : escalade éventuelle, puis descente si le calme a assez duré.
    pub fn sample(&mut self, now_ms: u64, snap: &PsiSnapshot) -> Option<Transition> {
        let target = self.thresholds.classify(snap);
        if let Some(t) = self.escalate(now_ms, target, Cause::Sample) {
            return Some(t);
        }

        let calm = match self.level {
            Level::Normal => return None,
            Level::Critical => snap.full.avg10 < self.thresholds.recovery_full,
            Level::Recovery => target < Level::Critical,
            other => target.rank() < other.rank(),
        };
        if !calm {
            self.calm_since_ms = None;
            return None;
        }
        let calm_since = *self.calm_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(calm_since) < u64::from(self.thresholds.calm_secs) * 1000 {
            return None;
        }

        let next = match self.level {
            Level::Critical => Level::Recovery,
            Level::Recovery => target,
            other => other.step_down(),
        };
        Some(self.enter(now_ms, next, Cause::Calm))
    }

    fn escalate(&mut self, now_ms: u64, target: Level, cause: Cause) -> Option<Transition> {
        let higher = if self.level == Level::Recovery {
            target == Level::Critical
        } else {
            target.rank() > self.level.rank()
        };
        higher.then(|| self.enter(now_ms, target, cause))
    }

    fn enter(&mut self, now_ms: u64, to: Level, cause: Cause) -> Transition {
        let t = Transition {
            from: self.level,
            to,
            at_ms: now_ms,
            cause,
        };
        self.level = to;
        self.since_ms = now_ms;
        self.calm_since_ms = None;
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::psi::Avg;

    fn snap(some: f32, full: f32) -> PsiSnapshot {
        PsiSnapshot {
            some: Avg {
                avg10: some,
                ..Avg::default()
            },
            full: Avg {
                avg10: full,
                ..Avg::default()
            },
        }
    }

    fn machine() -> StateMachine {
        StateMachine::new(Thresholds::default(), 0)
    }

    #[test]
    fn classify_by_thresholds() {
        let t = Thresholds::default();
        assert_eq!(t.classify(&snap(1.0, 0.0)), Level::Normal);
        assert_eq!(t.classify(&snap(5.0, 0.0)), Level::Watch);
        assert_eq!(t.classify(&snap(25.0, 3.0)), Level::Warning);
        assert_eq!(t.classify(&snap(25.0, 10.0)), Level::Critical);
    }

    #[test]
    fn escalation_is_immediate_and_can_skip_levels() {
        let mut m = machine();
        let t = m.sample(1_000, &snap(30.0, 12.0)).unwrap();
        assert_eq!(
            (t.from, t.to, t.cause),
            (Level::Normal, Level::Critical, Cause::Sample)
        );
    }

    #[test]
    fn trigger_escalates_even_when_avg10_lags() {
        let mut m = machine();
        let t = m.trigger(500, Level::Warning).unwrap();
        assert_eq!((t.to, t.cause), (Level::Warning, Cause::Trigger));
        assert!(
            m.trigger(600, Level::Watch).is_none(),
            "un trigger plus bas ne fait pas descendre"
        );
    }

    #[test]
    fn descent_waits_for_calm_and_goes_one_notch() {
        let mut m = machine();
        m.sample(0, &snap(25.0, 0.0));
        assert_eq!(m.level(), Level::Warning);
        assert!(m.sample(1_000, &snap(0.0, 0.0)).is_none());
        assert!(m.sample(30_999, &snap(0.0, 0.0)).is_none());
        let t = m.sample(31_000, &snap(0.0, 0.0)).unwrap();
        assert_eq!((t.to, t.cause), (Level::Watch, Cause::Calm));
        // Le cran suivant demande une nouvelle période de calme.
        assert!(m.sample(32_000, &snap(0.0, 0.0)).is_none());
        assert_eq!(m.sample(62_000, &snap(0.0, 0.0)).unwrap().to, Level::Normal);
    }

    #[test]
    fn a_spike_resets_the_calm_timer() {
        let mut m = machine();
        m.sample(0, &snap(6.0, 0.0));
        m.sample(1_000, &snap(0.0, 0.0));
        m.sample(20_000, &snap(6.0, 0.0));
        assert!(m.sample(40_000, &snap(0.0, 0.0)).is_none());
        assert_eq!(m.sample(70_000, &snap(0.0, 0.0)).unwrap().to, Level::Normal);
    }

    #[test]
    fn critical_goes_through_recovery() {
        let mut m = machine();
        m.sample(0, &snap(40.0, 15.0));
        // full entre 2 % et 10 % : pas encore calme.
        assert!(m.sample(40_000, &snap(10.0, 5.0)).is_none());
        m.sample(41_000, &snap(10.0, 1.0));
        let t = m.sample(71_000, &snap(10.0, 1.0)).unwrap();
        assert_eq!(t.to, Level::Recovery);
        // Recovery ne remonte qu'en Critical, et redescend vers l'état ciblé.
        assert!(m.sample(72_000, &snap(25.0, 1.0)).is_none());
        assert_eq!(
            m.sample(102_000, &snap(25.0, 1.0)).unwrap().to,
            Level::Warning
        );
    }

    #[test]
    fn recovery_refreezes_on_new_critical() {
        let mut m = machine();
        m.sample(0, &snap(40.0, 15.0));
        m.sample(1_000, &snap(0.0, 0.0));
        m.sample(31_000, &snap(0.0, 0.0));
        assert_eq!(m.level(), Level::Recovery);
        assert_eq!(
            m.trigger(32_000, Level::Critical).unwrap().to,
            Level::Critical
        );
    }
}
