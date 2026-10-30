//! Configuration persistante : `~/.config/ram-guardian/config.toml` (F-11).

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::state::Thresholds;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Journalise et notifie, n'agit jamais.
    #[default]
    Observe,
    /// Agit : met en pause les conteneurs listés dans `[docker]` (puis, à partir de M2,
    /// les scopes lancés par `run`).
    Auto,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Observe => "observe",
            Mode::Auto => "auto",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mode: Mode,
    pub thresholds: Thresholds,
    pub docker: DockerConfig,
}

/// Conteneurs Docker à mettre en pause en `CRITICAL` (F-16). Vide par défaut : rien n'est touché.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    pub pause_on_critical: Vec<String>,
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("ram-guardian")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

impl Config {
    /// Charge la config ; un fichier absent donne les valeurs par défaut.
    pub fn load() -> io::Result<Self> {
        match fs::read_to_string(config_path()) {
            Ok(text) => {
                toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Écriture atomique : fichier temporaire puis `rename`.
    pub fn save(&self) -> io::Result<()> {
        let path = config_path();
        fs::create_dir_all(config_dir())?;
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults() {
        let cfg: Config =
            toml::from_str("mode = \"auto\"\n[thresholds]\ncalm_secs = 10\n").unwrap();
        assert_eq!(cfg.mode, Mode::Auto);
        assert_eq!(cfg.thresholds.calm_secs, 10);
        assert_eq!(
            cfg.thresholds.warning_some,
            Thresholds::default().warning_some
        );
    }

    #[test]
    fn docker_section_is_optional() {
        assert!(Config::default().docker.pause_on_critical.is_empty());
        let cfg: Config =
            toml::from_str("[docker]\npause_on_critical = [\"api-gateway\"]\n").unwrap();
        assert_eq!(cfg.docker.pause_on_critical, ["api-gateway"]);
        assert_eq!(cfg.mode, Mode::Observe);
    }

    #[test]
    fn roundtrip() {
        let cfg = Config {
            mode: Mode::Auto,
            docker: DockerConfig {
                pause_on_critical: vec!["api-gateway".into()],
            },
            ..Config::default()
        };
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }
}
