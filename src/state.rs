//! Machine à états (cahier v2, §3). Pure : le temps est passé en paramètre.
//!
//! Hystérésis asymétrique : on monte d'état dès que `confirm_samples` observations
//! consécutives le justifient (un pic isolé ne suffit pas), et on ne redescend
//! qu'après `calm_secs` continus sous le seuil.

use serde::{Deserialize, Serialize};

use crate::psi::Pressure;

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

    fn higher(self, other: Level) -> Level {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    fn lower(self, other: Level) -> Level {
        if other.rank() < self.rank() {
            other
        } else {
            self
        }
    }
}

/// Seuils en % du temps passé en stall, mesuré seconde par seconde
/// (valeurs de départ du cahier, à calibrer).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    pub watch_some: f32,
    pub warning_some: f32,
    pub critical_full: f32,
    pub recovery_full: f32,
    pub calm_secs: u32,
    /// Observations consécutives nécessaires pour monter d'état.
    pub confirm_samples: u32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            watch_some: 5.0,
            warning_some: 20.0,
            critical_full: 10.0,
            recovery_full: 2.0,
            calm_secs: 30,
            confirm_samples: 2,
        }
    }
}

impl Thresholds {
    pub fn classify(&self, p: &Pressure) -> Level {
        if p.full_pct >= self.critical_full {
            Level::Critical
        } else if p.some_pct >= self.warning_some {
            Level::Warning
        } else if p.some_pct >= self.watch_some {
            Level::Watch
        } else {
            Level::Normal
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// La pression a dépassé le seuil sur assez d'observations consécutives.
    Sustained,
    /// La pression est restée sous le seuil pendant `calm_secs`.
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
    /// Observations consécutives au-dessus de l'état courant, et le plus bas niveau vu parmi elles.
    streak: u32,
    streak_level: Level,
}

impl StateMachine {
    pub fn new(thresholds: Thresholds, now_ms: u64) -> Self {
        Self {
            thresholds,
            level: Level::Normal,
            since_ms: now_ms,
            calm_since_ms: None,
            streak: 0,
            streak_level: Level::Normal,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn since_ms(&self) -> u64 {
        self.since_ms
    }

    /// Vrai tant que le daemon doit mesurer chaque seconde : hors `NORMAL`, ou une montée à confirmer.
    pub fn needs_sampling(&self) -> bool {
        self.level != Level::Normal || self.streak > 0
    }

    /// Une observation par réveil : le plus haut trigger qui a sonné, et/ou la pression mesurée
    /// depuis le relevé précédent (`None` si l'intervalle était trop long pour être parlant).
    pub fn observe(
        &mut self,
        now_ms: u64,
        trigger: Option<Level>,
        pressure: Option<&Pressure>,
    ) -> Option<Transition> {
        let measured = pressure.map(|p| self.thresholds.classify(p));
        let observed = match (trigger, measured) {
            (Some(t), Some(m)) => t.higher(m),
            (t, m) => t.or(m)?,
        };

        if self.is_above(observed) {
            self.streak_level = if self.streak == 0 {
                observed
            } else {
                self.streak_level.lower(observed)
            };
            self.streak += 1;
            self.calm_since_ms = None;
            if self.streak >= self.thresholds.confirm_samples.max(1) {
                let to = self.streak_level;
                return Some(self.enter(now_ms, to, Cause::Sustained));
            }
            return None;
        }
        self.streak = 0;

        let (p, target) = (pressure?, measured?);
        let calm = match self.level {
            Level::Normal => return None,
            Level::Critical => p.full_pct < self.thresholds.recovery_full,
            Level::Recovery => target != Level::Critical,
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

    fn is_above(&self, observed: Level) -> bool {
        if self.level == Level::Recovery {
            observed == Level::Critical
        } else {
            observed.rank() > self.level.rank()
        }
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
        self.streak = 0;
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(some: f32, full: f32) -> Pressure {
        Pressure {
            some_pct: some,
            full_pct: full,
        }
    }

    fn machine() -> StateMachine {
        StateMachine::new(Thresholds::default(), 0)
    }

    /// Mesure une pression chaque seconde de `from` à `to` (exclu).
    fn hold(m: &mut StateMachine, from_s: u64, to_s: u64, pr: Pressure) -> Vec<Transition> {
        (from_s..to_s)
            .filter_map(|s| m.observe(s * 1000, None, Some(&pr)))
            .collect()
    }

    #[test]
    fn classify_by_thresholds() {
        let t = Thresholds::default();
        assert_eq!(t.classify(&p(1.0, 0.0)), Level::Normal);
        assert_eq!(t.classify(&p(5.0, 0.0)), Level::Watch);
        assert_eq!(t.classify(&p(25.0, 3.0)), Level::Warning);
        assert_eq!(t.classify(&p(25.0, 10.0)), Level::Critical);
    }

    #[test]
    fn a_single_spike_does_not_escalate() {
        let mut m = machine();
        assert!(m.observe(0, Some(Level::Critical), None).is_none());
        assert!(m.needs_sampling(), "le trigger lance les mesures");
        assert!(m.observe(1_000, None, Some(&p(0.5, 0.2))).is_none());
        assert_eq!(m.level(), Level::Normal);
        assert!(!m.needs_sampling());
    }

    #[test]
    fn trigger_confirmed_by_next_sample_escalates_directly() {
        let mut m = machine();
        m.observe(0, Some(Level::Critical), None);
        let t = m.observe(1_000, None, Some(&p(40.0, 15.0))).unwrap();
        assert_eq!(
            (t.from, t.to, t.cause),
            (Level::Normal, Level::Critical, Cause::Sustained)
        );
    }

    #[test]
    fn escalates_to_the_lowest_level_seen_in_the_streak() {
        let mut m = machine();
        m.observe(0, None, Some(&p(30.0, 12.0)));
        let t = m.observe(1_000, None, Some(&p(25.0, 3.0))).unwrap();
        assert_eq!(t.to, Level::Warning);
    }

    #[test]
    fn missing_measure_gives_no_information() {
        let mut m = machine();
        assert!(m.observe(0, None, None).is_none());
        assert!(!m.needs_sampling());
    }

    #[test]
    fn descent_waits_for_calm_and_goes_one_notch() {
        let mut m = machine();
        hold(&mut m, 0, 2, p(25.0, 0.0));
        assert_eq!(m.level(), Level::Warning);
        assert!(hold(&mut m, 2, 32, p(0.0, 0.0)).is_empty());
        let t = m.observe(32_000, None, Some(&p(0.0, 0.0))).unwrap();
        assert_eq!((t.to, t.cause), (Level::Watch, Cause::Calm));
        // Le cran suivant demande une nouvelle période de calme.
        let next = hold(&mut m, 33, 64, p(0.0, 0.0));
        assert_eq!(next.len(), 1);
        assert_eq!((next[0].to, next[0].at_ms), (Level::Normal, 63_000));
    }

    #[test]
    fn a_spike_resets_the_calm_timer() {
        let mut m = machine();
        hold(&mut m, 0, 2, p(6.0, 0.0));
        assert_eq!(m.level(), Level::Watch);
        hold(&mut m, 2, 20, p(0.0, 0.0));
        hold(&mut m, 20, 21, p(6.0, 0.0));
        let t = hold(&mut m, 21, 60, p(0.0, 0.0));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].at_ms, 51_000);
    }

    #[test]
    fn critical_goes_through_recovery() {
        let mut m = machine();
        hold(&mut m, 0, 2, p(40.0, 15.0));
        assert_eq!(m.level(), Level::Critical);
        // full entre 2 % et 10 % : pas encore calme.
        assert!(hold(&mut m, 2, 40, p(10.0, 5.0)).is_empty());
        let t = hold(&mut m, 40, 71, p(10.0, 1.0));
        assert_eq!(t.last().unwrap().to, Level::Recovery);
        // Recovery ne remonte qu'en Critical, et redescend vers l'état mesuré.
        let t = hold(&mut m, 71, 102, p(25.0, 1.0));
        assert_eq!(t.last().unwrap().to, Level::Warning);
    }

    #[test]
    fn recovery_refreezes_on_sustained_critical() {
        let mut m = machine();
        hold(&mut m, 0, 2, p(40.0, 15.0));
        hold(&mut m, 2, 33, p(0.0, 0.0));
        assert_eq!(m.level(), Level::Recovery);
        assert!(m.observe(33_000, Some(Level::Critical), None).is_none());
        let t = m.observe(34_000, None, Some(&p(40.0, 15.0))).unwrap();
        assert_eq!(t.to, Level::Critical);
    }

    #[test]
    fn confirm_samples_of_one_restores_immediate_escalation() {
        let mut m = StateMachine::new(
            Thresholds {
                confirm_samples: 1,
                ..Thresholds::default()
            },
            0,
        );
        assert_eq!(
            m.observe(0, Some(Level::Warning), None).unwrap().to,
            Level::Warning
        );
    }
}
