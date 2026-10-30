//! Crée une vraie pression mémoire, à lancer dans un scope borné pour ne pas risquer la machine :
//!
//! ```sh
//! cargo build --release --example pressure-gen
//! systemd-run --user --scope -p MemoryMax=1G -p MemorySwapMax=256M \
//!     target/release/examples/pressure-gen 1500M 30
//! ```
//!
//! Arguments : taille à allouer (suffixes K, M, G) et durée en secondes (20 par défaut).

use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const PAGE: usize = 4096;

fn parse_size(s: &str) -> Option<usize> {
    let (digits, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: usize = digits.parse().ok()?;
    let mult = match unit.to_ascii_uppercase().as_str() {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(size) = args.next().as_deref().and_then(parse_size) else {
        eprintln!("usage : pressure-gen <taille, ex. 1500M> [durée en s]");
        return ExitCode::FAILURE;
    };
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);

    let mut mem = vec![0u8; size];
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut pass = 0u8;
    while Instant::now() < deadline {
        pass = pass.wrapping_add(1);
        // Toucher chaque page force le noyau à la ramener : refaults et swap en continu.
        for i in (0..size).step_by(PAGE) {
            mem[i] = pass;
        }
        black_box(&mem);
        eprintln!("passe {pass} sur {} Mio", size >> 20);
    }
    ExitCode::SUCCESS
}
