//! Client D-Bus minimal et synchrone : juste de quoi appeler une méthode sur le bus de session.
//!
//! Il remplace libdbus, qui chargeait libsystemd, libgcrypt et trois bibliothèques de
//! compression, soit environ 3,8 Mio verrouillés en mémoire par `mlockall` (R-03).
//! Seul le boutisme little-endian est géré, comme sur x86-64 et arm64.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(300);
const MAX_MESSAGE: usize = 64 * 1024;

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

/// Un appel de méthode ; `body` est déjà encodé selon `signature`.
pub struct Call<'a> {
    pub destination: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
    pub member: &'a str,
    pub signature: &'a str,
    pub body: &'a [u8],
}

pub struct Bus {
    stream: UnixStream,
    serial: u32,
}

impl Bus {
    /// Se connecte au bus de session, s'authentifie et s'annonce (`Hello`).
    pub fn session() -> io::Result<Self> {
        let stream = UnixStream::connect(session_bus_path()?)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut bus = Self { stream, serial: 0 };
        bus.authenticate()?;
        bus.call(&Call {
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "Hello",
            signature: "",
            body: &[],
        })?;
        Ok(bus)
    }

    /// Envoie l'appel et renvoie le corps de la réponse ; les autres messages (signaux) sont ignorés.
    pub fn call(&mut self, call: &Call) -> io::Result<Vec<u8>> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        self.stream.write_all(&encode_call(serial, call))?;
        loop {
            let reply = read_message(&mut self.stream)?;
            if reply.reply_serial != Some(serial) {
                continue;
            }
            return match reply.kind {
                METHOD_RETURN => Ok(reply.body),
                ERROR => Err(io::Error::other(format!(
                    "erreur D-Bus {}",
                    reply.error_name.as_deref().unwrap_or("inconnue")
                ))),
                _ => Err(io::Error::other("réponse D-Bus inattendue")),
            };
        }
    }

    fn authenticate(&mut self) -> io::Result<()> {
        let uid = rustix::process::getuid().as_raw().to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        self.stream.write_all(b"\0")?;
        self.stream
            .write_all(format!("AUTH EXTERNAL {hex}\r\n").as_bytes())?;
        let line = read_line(&mut self.stream)?;
        if !line.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("authentification D-Bus refusée : {line}"),
            ));
        }
        self.stream.write_all(b"BEGIN\r\n")
    }
}

/// Chemin de la socket du bus de session : `DBUS_SESSION_BUS_ADDRESS`, sinon `$XDG_RUNTIME_DIR/bus`.
fn session_bus_path() -> io::Result<PathBuf> {
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        let path = addr
            .split(';')
            .filter_map(|a| a.strip_prefix("unix:"))
            .flat_map(|kv| kv.split(','))
            .find_map(|kv| kv.strip_prefix("path="));
        if let Some(path) = path {
            return Ok(PathBuf::from(path));
        }
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("bus"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bus de session introuvable"))
}

fn read_line(stream: &mut UnixStream) -> io::Result<String> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while line.len() < 512 {
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).trim_end().to_string());
        }
        line.push(byte[0]);
    }
    Err(io::Error::other(
        "ligne d'authentification D-Bus trop longue",
    ))
}

/// Encodeur du format binaire D-Bus. Les alignements sont relatifs au début du tampon,
/// ce qui est correct pour l'en-tête comme pour le corps (qui commence sur 8 octets).
#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

/// Position d'un tableau en cours d'écriture, pour reporter sa longueur à la fin.
pub struct ArrayMark {
    len_at: usize,
    start: usize,
}

impl Writer {
    pub fn pad(&mut self, align: usize) {
        while !self.buf.len().is_multiple_of(align) {
            self.buf.push(0);
        }
    }

    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn u32(&mut self, v: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn i32(&mut self, v: i32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Type `s` (et `o`, même encodage).
    pub fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    /// Type `g`.
    pub fn signature(&mut self, s: &str) {
        self.buf.push(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    /// Ouvre un tableau dont les éléments sont alignés sur `elem_align` (8 pour struct et dict).
    pub fn begin_array(&mut self, elem_align: usize) -> ArrayMark {
        self.u32(0);
        let len_at = self.buf.len() - 4;
        self.pad(elem_align);
        ArrayMark {
            len_at,
            start: self.buf.len(),
        }
    }

    pub fn end_array(&mut self, mark: ArrayMark) {
        let len = (self.buf.len() - mark.start) as u32;
        self.buf[mark.len_at..mark.len_at + 4].copy_from_slice(&len.to_le_bytes());
    }

    fn header_field(&mut self, code: u8, type_sig: &str, value: &str) {
        self.pad(8);
        self.u8(code);
        self.signature(type_sig);
        if type_sig == "g" {
            self.signature(value);
        } else {
            self.string(value);
        }
    }
}

fn encode_call(serial: u32, call: &Call) -> Vec<u8> {
    let mut w = Writer::default();
    w.u8(b'l');
    w.u8(METHOD_CALL);
    w.u8(0);
    w.u8(1);
    w.u32(call.body.len() as u32);
    w.u32(serial);
    let fields = w.begin_array(8);
    w.header_field(FIELD_PATH, "o", call.path);
    w.header_field(FIELD_INTERFACE, "s", call.interface);
    w.header_field(FIELD_MEMBER, "s", call.member);
    w.header_field(FIELD_DESTINATION, "s", call.destination);
    if !call.signature.is_empty() {
        w.header_field(FIELD_SIGNATURE, "g", call.signature);
    }
    w.end_array(fields);
    w.pad(8);
    w.buf.extend_from_slice(call.body);
    w.buf
}

struct Incoming {
    kind: u8,
    reply_serial: Option<u32>,
    error_name: Option<String>,
    body: Vec<u8>,
}

/// Lecteur borné : toute lecture hors du tampon est une erreur, jamais un panic.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn align(&mut self, n: usize) {
        self.pos = self.pos.next_multiple_of(n);
    }

    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len());
        let end = end.ok_or_else(|| io::Error::other("message D-Bus tronqué"))?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        self.align(4);
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn string(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        let s = String::from_utf8_lossy(self.take(len)?).into_owned();
        self.take(1)?;
        Ok(s)
    }

    fn signature(&mut self) -> io::Result<String> {
        let len = self.u8()? as usize;
        let s = String::from_utf8_lossy(self.take(len)?).into_owned();
        self.take(1)?;
        Ok(s)
    }
}

fn read_message(r: &mut impl Read) -> io::Result<Incoming> {
    let mut fixed = [0u8; 16];
    r.read_exact(&mut fixed)?;
    if fixed[0] != b'l' {
        return Err(io::Error::other("message D-Bus big-endian non géré"));
    }
    let le = |i: usize| u32::from_le_bytes([fixed[i], fixed[i + 1], fixed[i + 2], fixed[i + 3]]);
    let body_len = le(4) as usize;
    let fields_len = le(12) as usize;
    if body_len > MAX_MESSAGE || fields_len > MAX_MESSAGE {
        return Err(io::Error::other("message D-Bus trop gros"));
    }
    // Les champs commencent à l'octet 16, aligné sur 8 : on peut aligner relativement à eux.
    let fields_padded = fields_len.next_multiple_of(8);
    let mut rest = vec![0u8; fields_padded + body_len];
    r.read_exact(&mut rest)?;

    let mut msg = Incoming {
        kind: fixed[1],
        reply_serial: None,
        error_name: None,
        body: rest[fields_padded..].to_vec(),
    };
    let mut c = Cursor {
        buf: &rest[..fields_len],
        pos: 0,
    };
    while c.pos < fields_len {
        c.align(8);
        let code = c.u8()?;
        let sig = c.signature()?;
        match (code, sig.as_str()) {
            (FIELD_REPLY_SERIAL, "u") => msg.reply_serial = Some(c.u32()?),
            (FIELD_ERROR_NAME, "s") => msg.error_name = Some(c.string()?),
            (_, "u") => {
                c.u32()?;
            }
            (_, "s" | "o") => {
                c.string()?;
            }
            (_, "g") => {
                c.signature()?;
            }
            _ => return Err(io::Error::other("champ d'en-tête D-Bus inconnu")),
        }
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_aligns_like_the_spec() {
        let mut w = Writer::default();
        w.u8(1);
        w.u32(7);
        assert_eq!(w.buf, [1, 0, 0, 0, 7, 0, 0, 0]);
        w.string("ab");
        assert_eq!(&w.buf[8..], [2, 0, 0, 0, b'a', b'b', 0]);
        let mark = w.begin_array(8);
        w.u32(1);
        w.end_array(mark);
        // longueur 4 à l'offset 16, éléments à 24 après alignement sur 8
        assert_eq!(&w.buf[16..20], [4, 0, 0, 0]);
        assert_eq!(w.buf.len(), 28);
    }

    #[test]
    fn encoded_call_parses_back() {
        let msg = encode_call(
            9,
            &Call {
                destination: "org.example.Dest",
                path: "/org/example",
                interface: "org.example.Iface",
                member: "Ping",
                signature: "u",
                body: &42u32.to_le_bytes(),
            },
        );
        assert_eq!(
            msg.len() % 8,
            4,
            "en-tête aligné sur 8, puis 4 octets de corps"
        );
        let parsed = read_message(&mut msg.as_slice()).unwrap();
        assert_eq!(parsed.kind, METHOD_CALL);
        assert_eq!(parsed.reply_serial, None);
        assert_eq!(parsed.body, 42u32.to_le_bytes());
    }

    #[test]
    fn truncated_message_is_an_error() {
        let msg = encode_call(
            1,
            &Call {
                destination: "a.b",
                path: "/",
                interface: "a.b",
                member: "C",
                signature: "",
                body: &[],
            },
        );
        assert!(read_message(&mut &msg[..msg.len() - 3]).is_err());
    }

    #[test]
    fn talks_to_the_real_session_bus() {
        let Ok(mut bus) = Bus::session() else {
            return; // pas de bus de session (CI, conteneur) : rien à tester
        };
        let body = bus
            .call(&Call {
                destination: "org.freedesktop.DBus",
                path: "/org/freedesktop/DBus",
                interface: "org.freedesktop.DBus",
                member: "GetId",
                signature: "",
                body: &[],
            })
            .unwrap();
        let id = Cursor { buf: &body, pos: 0 }.string().unwrap();
        assert_eq!(
            id.len(),
            32,
            "l'identifiant du bus fait 32 caractères hexadécimaux"
        );
    }
}
