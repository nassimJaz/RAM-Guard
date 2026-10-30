//! Pression mémoire (PSI) : lecture de `/proc/pressure/memory` et triggers noyau.
//!
//! La lecture se fait dans un tampon fixe pour ne rien allouer pendant une crise.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

pub const SYSTEM_MEMORY: &str = "/proc/pressure/memory";

/// Fenêtre imposée aux triggers sans root : un multiple de 2 s.
pub const UNPRIVILEGED_WINDOW_STEP_US: u32 = 2_000_000;
const MIN_WINDOW_US: u32 = 500_000;
const MAX_WINDOW_US: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Avg {
    pub avg10: f32,
    pub avg60: f32,
    pub avg300: f32,
    pub total_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiSnapshot {
    pub some: Avg,
    pub full: Avg,
}

/// Au-delà, une moyenne entre deux relevés ne dit plus rien de l'instant présent.
pub const MAX_MEASURE_INTERVAL_MS: u64 = 3_000;

/// Pression mesurée entre deux relevés : part du temps (en %) passée en stall.
///
/// Contrairement à `avg10`, qui lisse sur 10 s, elle suit l'instant présent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pressure {
    pub some_pct: f32,
    pub full_pct: f32,
}

impl Pressure {
    /// `None` si l'intervalle est nul ou trop long pour être parlant.
    pub fn between(prev: &PsiSnapshot, now: &PsiSnapshot, elapsed_ms: u64) -> Option<Self> {
        if elapsed_ms == 0 || elapsed_ms > MAX_MEASURE_INTERVAL_MS {
            return None;
        }
        // total est en µs : Δtotal / (elapsed_ms × 1000) × 100 = Δtotal / (elapsed_ms × 10).
        let pct = |now: u64, before: u64| {
            (now.saturating_sub(before) as f32 / (elapsed_ms as f32 * 10.0)).min(100.0)
        };
        Some(Self {
            some_pct: pct(now.some.total_us, prev.some.total_us),
            full_pct: pct(now.full.total_us, prev.full.total_us),
        })
    }
}

/// Parse le contenu d'un fichier PSI (`some …` puis `full …`).
pub fn parse(text: &str) -> Option<PsiSnapshot> {
    let mut snap = PsiSnapshot::default();
    let mut seen_some = false;
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        let target = match words.next()? {
            "some" => {
                seen_some = true;
                &mut snap.some
            }
            "full" => &mut snap.full,
            _ => continue,
        };
        for word in words {
            let (key, value) = word.split_once('=')?;
            match key {
                "avg10" => target.avg10 = value.parse().ok()?,
                "avg60" => target.avg60 = value.parse().ok()?,
                "avg300" => target.avg300 = value.parse().ok()?,
                "total" => target.total_us = value.parse().ok()?,
                _ => {}
            }
        }
    }
    seen_some.then_some(snap)
}

/// Fichier PSI ouvert une fois, relu par `pread` dans un tampon fixe.
pub struct PsiFile {
    fd: OwnedFd,
    buf: [u8; 256],
}

impl PsiFile {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let fd = rustix::fs::open(
            path.as_ref(),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self { fd, buf: [0; 256] })
    }

    pub fn read(&mut self) -> io::Result<PsiSnapshot> {
        let n = rustix::io::pread(&self.fd, &mut self.buf, 0)?;
        let text = std::str::from_utf8(&self.buf[..n])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "PSI non UTF-8"))?;
        parse(text).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PSI illisible"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallKind {
    Some,
    Full,
}

impl StallKind {
    fn as_str(self) -> &'static str {
        match self {
            StallKind::Some => "some",
            StallKind::Full => "full",
        }
    }
}

/// Trigger PSI : le noyau signale `POLLPRI` quand le stall dépasse `stall_us` sur `window_us`.
pub struct Trigger {
    fd: OwnedFd,
}

impl Trigger {
    pub fn new(
        path: impl AsRef<Path>,
        kind: StallKind,
        stall_us: u32,
        window_us: u32,
    ) -> io::Result<Self> {
        validate(stall_us, window_us)?;
        let fd = rustix::fs::open(
            path.as_ref(),
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let spec = format!("{} {stall_us} {window_us}\0", kind.as_str());
        rustix::io::write(&fd, spec.as_bytes())?;
        Ok(Self { fd })
    }
}

impl AsFd for Trigger {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

fn validate(stall_us: u32, window_us: u32) -> io::Result<()> {
    let invalid = |msg| Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
    if !(MIN_WINDOW_US..=MAX_WINDOW_US).contains(&window_us) {
        return invalid("fenêtre PSI hors de [0,5 s ; 10 s]");
    }
    if !window_us.is_multiple_of(UNPRIVILEGED_WINDOW_STEP_US) {
        return invalid("fenêtre PSI non multiple de 2 s (requis sans root)");
    }
    if stall_us == 0 || stall_us > window_us {
        return invalid("seuil de stall PSI hors de ]0 ; fenêtre]");
    }
    Ok(())
}

/// Convertit un pourcentage de stall en microsecondes sur la fenêtre.
pub fn stall_us_for_percent(percent: f32, window_us: u32) -> u32 {
    ((percent / 100.0) * window_us as f32).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "some avg10=12.50 avg60=3.00 avg300=0.75 total=37342943\n\
                          full avg10=4.10 avg60=1.00 avg300=0.20 total=32919215\n";

    #[test]
    fn parse_system_file() {
        let snap = parse(SAMPLE).unwrap();
        assert_eq!(snap.some.avg10, 12.5);
        assert_eq!(snap.some.total_us, 37_342_943);
        assert_eq!(snap.full.avg10, 4.1);
        assert_eq!(snap.full.avg300, 0.2);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse("").is_none());
        assert!(parse("some avg10=abc").is_none());
    }

    #[test]
    fn window_rules() {
        assert!(validate(100_000, 2_000_000).is_ok());
        assert!(validate(100_000, 1_000_000).is_err());
        assert!(validate(100_000, 12_000_000).is_err());
        assert!(validate(3_000_000, 2_000_000).is_err());
        assert!(validate(0, 2_000_000).is_err());
    }

    #[test]
    fn percent_to_stall() {
        assert_eq!(stall_us_for_percent(5.0, 2_000_000), 100_000);
        assert_eq!(stall_us_for_percent(20.0, 2_000_000), 400_000);
    }

    #[test]
    fn pressure_between_two_reads() {
        let at = |some: u64, full: u64| PsiSnapshot {
            some: Avg {
                total_us: some,
                ..Avg::default()
            },
            full: Avg {
                total_us: full,
                ..Avg::default()
            },
        };
        // 250 ms de stall some et 100 ms de full sur 1 s.
        let p = Pressure::between(&at(1_000_000, 500_000), &at(1_250_000, 600_000), 1_000).unwrap();
        assert_eq!(p.some_pct, 25.0);
        assert_eq!(p.full_pct, 10.0);
        assert!(Pressure::between(&at(0, 0), &at(0, 0), 0).is_none());
        assert!(Pressure::between(&at(0, 0), &at(0, 0), MAX_MEASURE_INTERVAL_MS + 1).is_none());
    }

    #[test]
    fn reads_live_system_file() {
        if Path::new(SYSTEM_MEMORY).exists() {
            PsiFile::open(SYSTEM_MEMORY).unwrap().read().unwrap();
        }
    }
}
