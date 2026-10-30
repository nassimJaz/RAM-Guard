//! Protocole IPC entre la CLI et le daemon : une requête JSON par ligne, une réponse par ligne.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Mode;
use crate::psi::{Pressure, PsiSnapshot};
use crate::ringlog::Record;
use crate::state::Level;

/// Taille maximale d'une requête ; au-delà, le daemon coupe la connexion.
pub const MAX_REQUEST: usize = 4096;
/// Nombre maximal d'entrées renvoyées par `why`.
pub const MAX_WHY: usize = 200;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    SetMode {
        mode: Mode,
    },
    Why {
        last: usize,
    },
    /// Relance tout de suite les conteneurs que le daemon a mis en pause.
    Resume,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Status {
        level: Level,
        mode: Mode,
        level_since_unix_ms: u64,
        psi: PsiSnapshot,
        /// Dernière pression mesurée seconde par seconde.
        pressure: Pressure,
        memory_locked: bool,
        notifications: bool,
        /// Conteneurs que le daemon a mis en pause et pas encore relancés.
        #[serde(default)]
        paused_containers: Vec<String>,
    },
    Mode {
        mode: Mode,
    },
    Why {
        records: Vec<Record>,
    },
    Resumed {
        containers: Vec<String>,
    },
    Error {
        message: String,
    },
}

pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()))
        })
        .join("ram-guardian.sock")
}

/// Côté client : envoie une requête et attend la réponse.
pub fn call(req: &Request) -> io::Result<Response> {
    let mut stream = UnixStream::connect(socket_path())?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(serde_json::from_str(&reply)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        let json = serde_json::to_string(&Request::SetMode { mode: Mode::Auto }).unwrap();
        assert_eq!(json, r#"{"cmd":"set_mode","mode":"auto"}"#);
        let back: Request = serde_json::from_str(r#"{"cmd":"why","last":5}"#).unwrap();
        assert_eq!(back, Request::Why { last: 5 });
    }
}
