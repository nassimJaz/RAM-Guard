//! Signaux de thrashing tirés de `/proc/vmstat`.

use std::io;
use std::os::fd::OwnedFd;

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

pub const SYSTEM_VMSTAT: &str = "/proc/vmstat";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmCounters {
    pub refault_anon: u64,
    pub refault_file: u64,
    pub pswpin: u64,
    pub pgmajfault: u64,
}

/// Débits par seconde entre deux relevés.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VmRates {
    pub refault_per_s: f32,
    pub pswpin_per_s: f32,
    pub majfault_per_s: f32,
}

pub fn parse(text: &str) -> VmCounters {
    let mut c = VmCounters::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let slot = match key {
            "workingset_refault_anon" => &mut c.refault_anon,
            "workingset_refault_file" => &mut c.refault_file,
            "pswpin" => &mut c.pswpin,
            "pgmajfault" => &mut c.pgmajfault,
            _ => continue,
        };
        *slot = value.trim().parse().unwrap_or(0);
    }
    c
}

impl VmCounters {
    pub fn rates_since(&self, prev: &VmCounters, elapsed_ms: u64) -> VmRates {
        if elapsed_ms == 0 {
            return VmRates::default();
        }
        let per_s =
            |now: u64, before: u64| now.saturating_sub(before) as f32 * 1000.0 / elapsed_ms as f32;
        VmRates {
            refault_per_s: per_s(
                self.refault_anon + self.refault_file,
                prev.refault_anon + prev.refault_file,
            ),
            pswpin_per_s: per_s(self.pswpin, prev.pswpin),
            majfault_per_s: per_s(self.pgmajfault, prev.pgmajfault),
        }
    }
}

/// `/proc/vmstat` ouvert une fois, relu dans un tampon préalloué.
pub struct VmstatFile {
    fd: OwnedFd,
    buf: Box<[u8]>,
}

impl VmstatFile {
    pub fn open() -> io::Result<Self> {
        let fd = rustix::fs::open(
            SYSTEM_VMSTAT,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            fd,
            buf: vec![0; 16 * 1024].into_boxed_slice(),
        })
    }

    pub fn read(&mut self) -> io::Result<VmCounters> {
        let mut len = 0;
        loop {
            let n = rustix::io::pread(&self.fd, &mut self.buf[len..], len as u64)?;
            if n == 0 || len + n == self.buf.len() {
                len += n;
                break;
            }
            len += n;
        }
        // Une ligne coupée en fin de tampon n'est pas l'une des nôtres : on l'ignore.
        Ok(parse(&String::from_utf8_lossy(&self.buf[..len])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "nr_free_pages 1234\nworkingset_refault_anon 100\n\
                          workingset_refault_file 900\npswpin 50\npgmajfault 7\n";

    #[test]
    fn parse_counters() {
        let c = parse(SAMPLE);
        assert_eq!(
            c,
            VmCounters {
                refault_anon: 100,
                refault_file: 900,
                pswpin: 50,
                pgmajfault: 7
            }
        );
    }

    #[test]
    fn rates() {
        let prev = parse(SAMPLE);
        let now = VmCounters {
            refault_anon: 600,
            refault_file: 1400,
            pswpin: 250,
            pgmajfault: 7,
        };
        let r = now.rates_since(&prev, 2000);
        assert_eq!(r.refault_per_s, 500.0);
        assert_eq!(r.pswpin_per_s, 100.0);
        assert_eq!(r.majfault_per_s, 0.0);
        assert_eq!(now.rates_since(&prev, 0), VmRates::default());
    }

    #[test]
    fn reads_live_vmstat() {
        VmstatFile::open().unwrap().read().unwrap();
    }
}
