// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! The configuration, a TOML file.

use std::{
    collections::BTreeMap,
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "listen")]
    pub listen: SocketAddr,
    /// Folders with books, by name.
    pub libraries: BTreeMap<String, PathBuf>,
    /// Who reads here. With none there's one admin, `default`.
    #[serde(default)]
    pub users: BTreeMap<String, UserConfig>,
    /// Seconds between looking for new books.
    #[serde(default = "scan_interval")]
    pub scan_interval: u64,
    /// The library admins can add books to from their devices. None when left out,
    /// and the server then never writes to any.
    pub uploads: Option<String>,
    /// Whether new devices can ask to pair.
    #[serde(default = "yes")]
    pub pairing: bool,
    /// Whether a proxy on the way adds the client's address to `X-Forwarded-For`.
    #[serde(default)]
    pub behind_proxy: bool,
    /// The Audible store to look books up in.
    #[serde(default = "region")]
    pub audible_region: String,
    /// The database and covers. By default systemd's state directory, or here.
    pub state_dir: Option<PathBuf>,
    /// Resized covers. By default systemd's cache directory, or the state's.
    pub cache_dir: Option<PathBuf>,
    /// Where `pbp` reaches the server. By default in systemd's
    /// runtime directory, or the state's.
    pub control_socket: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserConfig {
    pub admin: bool,
}

fn listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8490))
}

fn scan_interval() -> u64 {
    900
}

fn yes() -> bool {
    true
}

fn region() -> String {
    "us".to_owned()
}

fn from_systemd(variable: &str) -> Option<PathBuf> {
    env::var_os(variable)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub fn parse(text: &str) -> Result<Config> {
        let mut config: Config = toml::from_str(text)?;
        if config.libraries.is_empty() {
            bail!("it has no libraries");
        }
        for (name, path) in &config.libraries {
            if !path.is_absolute() {
                bail!("library {name} has to be an absolute path");
            }
            let inside =
                |(other, folder): &(&String, &PathBuf)| *other != name && path.starts_with(folder);
            if let Some((other, _)) = config.libraries.iter().find(inside) {
                bail!("library {name} is inside library {other}");
            }
        }
        if let Some(name) = &config.uploads
            && !config.libraries.contains_key(name)
        {
            bail!("uploads is for library {name:?}, which there isn't");
        }
        for name in config.users.keys() {
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
            if name.is_empty() || !name.chars().all(plain) {
                bail!("user {name:?} needs a name of letters, digits, `-`, `_` and `.`");
            }
        }
        if !(60..=86_400).contains(&config.scan_interval) {
            bail!("scan_interval has to be from 60 to 86400");
        }
        if crate::lookup::store(&config.audible_region).is_none() {
            bail!(
                "there's no Audible store for region {:?}",
                config.audible_region
            );
        }
        if config.users.is_empty() {
            config
                .users
                .insert("default".to_owned(), UserConfig { admin: true });
        }
        Ok(config)
    }

    pub fn state_dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .or_else(|| from_systemd("STATE_DIRECTORY"))
            .unwrap_or_else(|| ".".into())
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .or_else(|| from_systemd("CACHE_DIRECTORY"))
            .unwrap_or_else(|| self.state_dir().join("cache"))
    }

    pub fn control_socket(&self) -> PathBuf {
        let folder = || from_systemd("RUNTIME_DIRECTORY").unwrap_or_else(|| self.state_dir());
        self.control_socket
            .clone()
            .unwrap_or_else(|| folder().join("control.sock"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_is_enough() {
        let config = Config::parse("[libraries]\nbooks = '/srv/Books'").unwrap();
        assert!(config.users["default"].admin);
        assert_eq!(config.listen.port(), 8490);
    }

    #[test]
    fn mistakes_are_found() {
        for bad in [
            "",
            "[libraries]",
            "[libraries]\na = 'Books'",
            "[libraries]\na = '/b'\nb = '/b/c'",
            "scan_interval = 1\n[libraries]\na = '/b'",
            "audible_region = 'xx'\n[libraries]\na = '/b'",
            "[libraries]\na = '/b'\n[users.'a b']",
            "uploads = 'b'\n[libraries]\na = '/b'",
            "nope = 1\n[libraries]\na = '/b'",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }
}
