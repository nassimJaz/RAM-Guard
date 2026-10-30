use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand, ValueEnum};
use ram_guardian::config::Mode;
use ram_guardian::proto::{self, Request, Response};

const UNIT_NAME: &str = "ram-guardian.service";
const UNIT_TEMPLATE: &str = include_str!("../../dist/ram-guardian.service");

#[derive(Parser)]
#[command(
    name = "ram-guardian",
    version,
    about = "Garde-fou mémoire pour les builds lourds"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Affiche l'état courant du daemon.
    Status,
    /// Affiche le mode, ou le change (observe : jamais d'action ; auto : met en pause les conteneurs listés).
    Mode { mode: Option<ModeArg> },
    /// Affiche les dernières décisions et les valeurs qui les ont causées.
    Why {
        #[arg(short = 'n', default_value_t = 20)]
        last: usize,
    },
    /// Relance tout de suite les conteneurs que le daemon a mis en pause.
    Resume,
    /// Installe et démarre le service systemd utilisateur.
    Setup {
        /// Arrête et retire le service (la config est gardée).
        #[arg(long)]
        uninstall: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Observe,
    Auto,
}

impl From<ModeArg> for Mode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::Observe => Mode::Observe,
            ModeArg::Auto => Mode::Auto,
        }
    }
}

fn main() -> ExitCode {
    let result = match Cli::parse().cmd {
        Cmd::Status => status(),
        Cmd::Mode { mode } => set_or_show_mode(mode),
        Cmd::Why { last } => why(last),
        Cmd::Resume => resume(),
        Cmd::Setup { uninstall: false } => setup(),
        Cmd::Setup { uninstall: true } => uninstall(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ram-guardian : {e}");
            ExitCode::FAILURE
        }
    }
}

fn call(req: Request) -> io::Result<Response> {
    let resp = proto::call(&req).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => io::Error::new(
            e.kind(),
            "le daemon ne tourne pas ; lance `ram-guardian setup`",
        ),
        _ => e,
    })?;
    match resp {
        Response::Error { message } => Err(io::Error::other(message)),
        other => Ok(other),
    }
}

fn status() -> io::Result<()> {
    let Response::Status {
        level,
        mode,
        level_since_unix_ms,
        psi,
        pressure,
        memory_locked,
        notifications,
        paused_containers,
    } = call(Request::Status)?
    else {
        return Err(io::Error::other("réponse inattendue"));
    };
    println!(
        "état      {} depuis {}",
        level.as_str(),
        ago(level_since_unix_ms)
    );
    println!("mode      {}", mode.as_str());
    println!(
        "pression  some {:.1} %   full {:.1} %   (dernière mesure sur 1 s)",
        pressure.some_pct, pressure.full_pct
    );
    println!(
        "moyenne   some {:.1} %   full {:.1} %   (avg10, lissée sur 10 s)",
        psi.some.avg10, psi.full.avg10
    );
    println!(
        "mémoire   {}",
        if memory_locked {
            "verrouillée"
        } else {
            "NON verrouillée"
        }
    );
    println!(
        "notifs    {}",
        if notifications {
            "actives"
        } else {
            "indisponibles"
        }
    );
    if !paused_containers.is_empty() {
        println!("en pause  {}", paused_containers.join(", "));
    }
    Ok(())
}

fn resume() -> io::Result<()> {
    let Response::Resumed { containers } = call(Request::Resume)? else {
        return Err(io::Error::other("réponse inattendue"));
    };
    if containers.is_empty() {
        println!("aucun conteneur en pause");
    } else {
        println!("relancés : {}", containers.join(", "));
    }
    Ok(())
}

fn set_or_show_mode(mode: Option<ModeArg>) -> io::Result<()> {
    let shown = match mode {
        Some(m) => match call(Request::SetMode { mode: m.into() })? {
            Response::Mode { mode } => mode,
            _ => return Err(io::Error::other("réponse inattendue")),
        },
        None => match call(Request::Status)? {
            Response::Status { mode, .. } => mode,
            _ => return Err(io::Error::other("réponse inattendue")),
        },
    };
    println!("{}", shown.as_str());
    Ok(())
}

fn why(last: usize) -> io::Result<()> {
    let Response::Why { records } = call(Request::Why { last })? else {
        return Err(io::Error::other("réponse inattendue"));
    };
    if records.is_empty() {
        println!("aucune décision depuis le démarrage du daemon");
    }
    for r in records {
        println!(
            "{:>12}  {:>8} -> {:<8}  {:<9}  some {:5.1} %  full {:5.1} %  refault/s {:>6.0}  pswpin/s {:>5.0}  majflt/s {:>5.0}  {}",
            ago(r.unix_ms),
            r.from.as_str(),
            r.to.as_str(),
            format!("{:?}", r.cause).to_lowercase(),
            r.pressure.some_pct,
            r.pressure.full_pct,
            r.vm.refault_per_s,
            r.vm.pswpin_per_s,
            r.vm.majfault_per_s,
            r.action.describe(),
        );
    }
    Ok(())
}

fn ago(unix_ms: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let s = now.saturating_sub(unix_ms) / 1000;
    match s {
        0..60 => format!("il y a {s} s"),
        60..3600 => format!("il y a {} min", s / 60),
        _ => format!("il y a {} h", s / 3600),
    }
}

fn unit_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("systemd/user")
        .join(UNIT_NAME)
}

fn systemctl(args: &[&str]) -> io::Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`systemctl --user {}` a échoué",
            args.join(" ")
        )))
    }
}

fn setup() -> io::Result<()> {
    let daemon = std::env::current_exe()?.with_file_name("ram-guardiand");
    if !daemon.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} introuvable ; installe avec `cargo install --path .`",
                daemon.display()
            ),
        ));
    }
    let path = unit_path();
    fs::create_dir_all(path.parent().expect("chemin d'unité sans parent"))?;
    fs::write(
        &path,
        UNIT_TEMPLATE.replace("@DAEMON@", &daemon.to_string_lossy()),
    )?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT_NAME])?;
    systemctl(&["restart", UNIT_NAME])?;
    println!("service installé : {}", path.display());
    println!("vérifie avec `ram-guardian status`");
    Ok(())
}

fn uninstall() -> io::Result<()> {
    let path = unit_path();
    if path.exists() {
        systemctl(&["disable", "--now", UNIT_NAME])?;
        fs::remove_file(&path)?;
        systemctl(&["daemon-reload"])?;
    }
    println!(
        "service retiré (config gardée dans {})",
        ram_guardian::config::config_dir().display()
    );
    Ok(())
}
