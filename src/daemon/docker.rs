//! Pause des conteneurs Docker listés dans la config (F-16, opt-in).
//!
//! On parle HTTP/1.1 directement sur `/var/run/docker.sock` plutôt que de lancer la CLI
//! `docker` : un fork+exec pendant le thrashing aggraverait la crise. La liste des conteneurs
//! que *nous* avons mis en pause est tenue dans `$XDG_RUNTIME_DIR` (un tmpfs : aucune
//! écriture disque), pour qu'un redémarrage du daemon les relance (R-05).

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SOCKET: &str = "/var/run/docker.sock";
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_NAME: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Pause,
    Unpause,
}

impl Op {
    fn path(self) -> &'static str {
        match self {
            Op::Pause => "pause",
            Op::Unpause => "unpause",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Le conteneur a changé d'état.
    Done,
    /// Il était déjà dans cet état, ou n'est pas en marche : on n'y a pas touché.
    Unchanged,
    /// Aucun conteneur de ce nom.
    Missing,
    /// Autre refus de Docker. Exemple : 500 pour relancer un conteneur qui n'est pas en pause
    /// (quelqu'un l'a relancé à la main).
    Refused(u16),
}

/// Noms acceptés par Docker, sans rien qui puisse casser la ligne de requête HTTP.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn request(op: Op, name: &str) -> String {
    format!(
        "POST /containers/{name}/{} HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        op.path()
    )
}

/// Code de la ligne de statut, par exemple `HTTP/1.1 204 No Content`.
fn parse_status(head: &[u8]) -> Option<u16> {
    let line = head.split(|&b| b == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split(' ');
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn outcome(code: u16) -> Outcome {
    match code {
        204 => Outcome::Done,
        304 | 409 => Outcome::Unchanged,
        404 => Outcome::Missing,
        other => Outcome::Refused(other),
    }
}

pub fn apply(socket: &Path, op: Op, name: &str) -> io::Result<Outcome> {
    if !valid_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nom de conteneur invalide",
        ));
    }
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(request(op, name).as_bytes())?;
    // Seule la ligne de statut nous intéresse ; elle tient largement dans 64 octets.
    let mut head = [0u8; 64];
    let mut len = 0;
    while len < head.len() && !head[..len].contains(&b'\r') {
        match stream.read(&mut head[len..])? {
            0 => break,
            n => len += n,
        }
    }
    let code = parse_status(&head[..len])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "réponse HTTP illisible"))?;
    Ok(outcome(code))
}

/// Les conteneurs que le daemon a lui-même mis en pause.
pub struct Pauser {
    socket: PathBuf,
    state_path: PathBuf,
    paused: Vec<String>,
}

impl Pauser {
    pub fn new(socket: PathBuf, state_path: PathBuf) -> Self {
        Self {
            socket,
            state_path,
            paused: Vec::new(),
        }
    }

    pub fn paused(&self) -> &[String] {
        &self.paused
    }

    /// Relance ce qu'une instance précédente du daemon a laissé en pause.
    pub fn recover(&mut self) {
        let text = match fs::read_to_string(&self.state_path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                eprintln!("liste des conteneurs en pause illisible : {e}");
                return;
            }
        };
        self.paused = text
            .lines()
            .filter(|n| valid_name(n))
            .map(String::from)
            .collect();
        let resumed = self.resume_all();
        if !resumed.is_empty() {
            eprintln!(
                "conteneurs laissés en pause par l'instance précédente, relancés : {}",
                resumed.join(", ")
            );
        }
    }

    /// Met en pause chaque conteneur de `names` ; renvoie ceux qu'on vient de mettre en pause.
    pub fn pause_all(&mut self, names: &[String]) -> Vec<String> {
        let mut done = Vec::new();
        for name in names {
            if self.paused.contains(name) {
                continue;
            }
            // Noté avant d'agir : un crash juste après la pause ne doit pas la rendre définitive.
            self.paused.push(name.clone());
            self.save();
            match apply(&self.socket, Op::Pause, name) {
                Ok(Outcome::Done) => done.push(name.clone()),
                result => {
                    // Déjà en pause (peut-être par l'utilisateur), arrêté, absent ou erreur :
                    // ce n'est pas notre pause, on ne la lèvera pas.
                    self.paused.pop();
                    self.save();
                    report(Op::Pause, name, result);
                }
            }
        }
        done
    }

    /// Relance tout ce qu'on a mis en pause ; renvoie ceux qui ont effectivement été relancés.
    pub fn resume_all(&mut self) -> Vec<String> {
        let mut done = Vec::new();
        let mut kept = Vec::new();
        for name in std::mem::take(&mut self.paused) {
            match apply(&self.socket, Op::Unpause, &name) {
                Ok(Outcome::Done) => done.push(name),
                // Docker a répondu : plus rien à relancer de notre côté.
                Ok(other) => report(Op::Unpause, &name, Ok(other)),
                Err(e) => {
                    // Docker injoignable : on retentera à la prochaine occasion.
                    eprintln!("relance de {name} impossible : {e}");
                    kept.push(name);
                }
            }
        }
        self.paused = kept;
        self.save();
        done
    }

    fn save(&self) {
        let result = if self.paused.is_empty() {
            match fs::remove_file(&self.state_path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        } else {
            let tmp = self.state_path.with_extension("tmp");
            let mut text = self.paused.join("\n");
            text.push('\n');
            fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, &self.state_path))
        };
        if let Err(e) = result {
            eprintln!("liste des conteneurs en pause non enregistrée : {e}");
        }
    }
}

fn report(op: Op, name: &str, result: io::Result<Outcome>) {
    match result {
        Ok(Outcome::Done) => {}
        Ok(Outcome::Unchanged) => {
            eprintln!("{name} : déjà dans cet état ou arrêté, laissé tel quel")
        }
        Ok(Outcome::Missing) => eprintln!("{name} : aucun conteneur de ce nom"),
        Ok(Outcome::Refused(code)) => {
            eprintln!("{} de {name} refusé par Docker ({code})", op.path())
        }
        Err(e) => eprintln!("{} de {name} impossible : {e}", op.path()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn names_are_checked() {
        assert!(valid_name("api-gateway"));
        assert!(valid_name("infra_db.1"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/../b"));
        assert!(!valid_name("a b"));
        assert!(!valid_name("a\r\nX: y"));
        assert!(!valid_name(&"a".repeat(MAX_NAME + 1)));
    }

    #[test]
    fn request_line() {
        assert!(
            request(Op::Pause, "api-gateway")
                .starts_with("POST /containers/api-gateway/pause HTTP/1.1\r\n")
        );
        assert!(
            request(Op::Unpause, "x").ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n")
        );
    }

    #[test]
    fn status_codes() {
        assert_eq!(parse_status(b"HTTP/1.1 204 No Content\r\n"), Some(204));
        assert_eq!(parse_status(b"HTTP/1.0 409 Conflict"), Some(409));
        assert_eq!(parse_status(b"garbage"), None);
        assert_eq!(outcome(204), Outcome::Done);
        assert_eq!(outcome(409), Outcome::Unchanged);
        assert_eq!(outcome(404), Outcome::Missing);
        assert_eq!(outcome(500), Outcome::Refused(500));
    }

    /// Faux dockerd : répond selon le nom du conteneur et note les requêtes reçues.
    fn fake_docker(dir: &Path) -> (PathBuf, Arc<Mutex<Vec<String>>>) {
        let socket = dir.join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                io::BufReader::new(&stream).read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                let code = if path.contains("/paused-by-user/pause") {
                    "409 Conflict"
                } else if path.contains("/resumed-by-hand/unpause") {
                    "500 Internal Server Error"
                } else if path.contains("/ghost/") {
                    "404 Not Found"
                } else {
                    "204 No Content"
                };
                log.lock().unwrap().push(path);
                let _ = write!(stream, "HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n");
            }
        });
        (socket, seen)
    }

    fn scratch(name: &str) -> PathBuf {
        // Chemin court : un chemin de socket Unix ne dépasse pas 108 octets.
        let base =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("rg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_our_own_pauses_are_lifted() {
        let dir = scratch("pause");
        let (socket, seen) = fake_docker(&dir);
        let state = dir.join("paused");
        let mut p = Pauser::new(socket, state.clone());

        let names = ["api", "paused-by-user", "ghost"].map(String::from);
        assert_eq!(p.pause_all(&names), ["api"]);
        assert_eq!(p.paused(), ["api"]);
        assert_eq!(fs::read_to_string(&state).unwrap(), "api\n");
        // Une deuxième entrée en CRITICAL ne refait pas la pause.
        assert!(p.pause_all(&names[..1]).is_empty());

        assert_eq!(p.resume_all(), ["api"]);
        assert!(p.paused().is_empty());
        assert!(!state.exists());
        let seen = seen.lock().unwrap();
        assert!(!seen.contains(&"/containers/paused-by-user/unpause".to_string()));
        assert_eq!(seen.last().unwrap(), "/containers/api/unpause");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recover_resumes_what_a_crashed_instance_left_paused() {
        let dir = scratch("recover");
        let (socket, seen) = fake_docker(&dir);
        let state = dir.join("paused");
        fs::write(&state, "api\nbad name\n").unwrap();
        let mut p = Pauser::new(socket, state.clone());
        p.recover();
        assert!(p.paused().is_empty());
        assert!(!state.exists());
        assert_eq!(*seen.lock().unwrap(), ["/containers/api/unpause"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_container_resumed_by_hand_leaves_the_list() {
        let dir = scratch("byhand");
        let (socket, _) = fake_docker(&dir);
        let mut p = Pauser::new(socket, dir.join("paused"));
        p.pause_all(&["resumed-by-hand".into()]);
        assert!(p.resume_all().is_empty());
        assert!(p.paused().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreachable_docker_keeps_the_list_for_later() {
        let dir = scratch("down");
        let state = dir.join("paused");
        fs::write(&state, "api\n").unwrap();
        let mut p = Pauser::new(dir.join("absent.sock"), state.clone());
        p.recover();
        assert_eq!(p.paused(), ["api"]);
        assert_eq!(fs::read_to_string(&state).unwrap(), "api\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
