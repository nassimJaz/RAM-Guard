//! Serveur IPC (F-10) : socket Unix 0600, réservée à l'utilisateur du daemon.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

use crate::proto::{MAX_REQUEST, Request, Response};

pub const MAX_CLIENTS: usize = 8;
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);

struct Client {
    stream: UnixStream,
    buf: Vec<u8>,
}

pub struct Server {
    listener: UnixListener,
    clients: Vec<Client>,
}

impl Server {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "un daemon RAM Guardian tourne déjà",
                ));
            }
            fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            clients: Vec::with_capacity(MAX_CLIENTS),
        })
    }

    pub fn listener_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    pub fn client_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.clients.iter().map(|c| c.stream.as_fd())
    }

    pub fn accept_all(&mut self) {
        let uid = rustix::process::getuid();
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let same_user = rustix::net::sockopt::socket_peercred(&stream)
                        .is_ok_and(|cred| cred.uid == uid);
                    if same_user
                        && self.clients.len() < MAX_CLIENTS
                        && stream.set_nonblocking(true).is_ok()
                    {
                        self.clients.push(Client {
                            stream,
                            buf: Vec::with_capacity(256),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    eprintln!("accept IPC : {e}");
                    return;
                }
            }
        }
    }

    /// Lit les clients prêts (`ready[i]`), répond à chaque requête complète et ferme la connexion.
    pub fn service(&mut self, ready: &[bool], mut handle: impl FnMut(Request) -> Response) {
        let mut i = 0;
        self.clients.retain_mut(|client| {
            let is_ready = ready.get(i).copied().unwrap_or(false);
            i += 1;
            !is_ready || serve(client, &mut handle)
        });
    }
}

/// Renvoie `true` si la connexion doit rester ouverte.
fn serve(client: &mut Client, handle: &mut impl FnMut(Request) -> Response) -> bool {
    let mut chunk = [0u8; 512];
    loop {
        match client.stream.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => {
                client.buf.extend_from_slice(&chunk[..n]);
                if client.buf.len() > MAX_REQUEST {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => return false,
        }
    }
    let Some(end) = client.buf.iter().position(|&b| b == b'\n') else {
        return true;
    };
    let response = match serde_json::from_slice::<Request>(&client.buf[..end]) {
        Ok(req) => handle(req),
        Err(e) => Response::Error {
            message: format!("requête invalide : {e}"),
        },
    };
    let mut line = serde_json::to_vec(&response).unwrap_or_default();
    line.push(b'\n');
    let _ = client
        .stream
        .set_nonblocking(false)
        .and_then(|_| client.stream.set_write_timeout(Some(WRITE_TIMEOUT)))
        .and_then(|_| client.stream.write_all(&line));
    false
}
