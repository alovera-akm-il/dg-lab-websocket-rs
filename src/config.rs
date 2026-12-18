//! `config.json` and the config directory (docs/RESEARCH.md, section 6.10).
//!
//! Everything lives in `~/.config/dg-lab-websocket/`: `config.json` (settings, UI preferences and the index of saved
//! files), `workspace.json`, and the `playlists/`, `sessions/` and `overrides/` directories.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{buttons::{self, ButtonAction}, hold::HoldSettings, model::HARDWARE_MAX};

pub const CONFIG_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideMode {
    /// Use the app's temporary intensity, which it reverts by itself.
    Temp,
    /// Step the level up and back down with `AddIntensity`.
    Step,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OvForm {
    pub ch: String,
    pub delta: i32,
    pub dur: u32,
    pub wf: String,
    pub repeat: bool,
    pub every: u32,
    pub times: u32,
}

impl Default for OvForm {
    fn default() -> Self {
        Self { ch: "AB".into(), delta: 15, dur: 5, wf: "SHADE".into(), repeat: false, every: 30, times: 0 }
    }
}

/// UI preferences, shared by every device that opens the page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Prefs {
    pub theme: String,
    pub lib_dur: u32,
    pub ov_form: OvForm,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { theme: "system".into(), lib_dur: 30, ov_form: OvForm::default() }
    }
}

/// How much the log files may take. They rotate by size and the total is never more than `max_total_mb`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogSettings {
    /// Every log file together, in megabytes (1 MB is 1,000,000 bytes, so this never goes over what it says).
    pub max_total_mb: u64,
    /// One log file, in megabytes. A new file is started when it is full.
    pub max_file_mb: u64,
}

impl Default for LogSettings {
    fn default() -> Self {
        Self { max_total_mb: 500, max_file_mb: 20 }
    }
}

impl LogSettings {
    pub fn max_total_bytes(&self) -> u64 {
        self.max_total_mb * 1_000_000
    }

    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_mb * 1_000_000
    }
}

/// A saved file's name and the slug its file is named after.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub name: String,
    pub slug: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryIndex {
    pub playlists: Vec<IndexEntry>,
    pub sessions: Vec<IndexEntry>,
    pub overrides: Vec<IndexEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub version: u32,
    pub port: u16,
    /// Addresses to listen on. `"wifi"` means the Wi-Fi interface's address.
    pub bind: Vec<String>,
    pub max_intensity: u32,
    pub idle_timeout_secs: u64,
    pub override_mode: OverrideMode,
    pub relay_url: Option<String>,
    pub public_host: Option<String>,
    /// Remote access over Tailscale: while on, the pairing code gives the address the console is served at over Tailscale instead
    /// of the Wi-Fi one. Off unless switched on in Settings.
    pub remote: bool,
    /// That address (`https://host.tailnet.ts.net:4000`), if the console is not to find it itself by asking `tailscale serve`.
    pub remote_url: Option<String>,
    pub prefs: Prefs,
    /// The Defer and Cooldown settings (see `hold.rs`).
    pub holds: HoldSettings,
    /// What each of the app's ten buttons does (see `buttons.rs`).
    #[serde(deserialize_with = "buttons::lenient")]
    pub buttons: Vec<Option<ButtonAction>>,
    pub log: LogSettings,
    pub library: LibraryIndex,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            port: 4000,
            bind: vec!["wifi".into(), "127.0.0.1".into()],
            max_intensity: HARDWARE_MAX,
            idle_timeout_secs: 0,
            override_mode: OverrideMode::Temp,
            relay_url: None,
            public_host: None,
            remote: false,
            remote_url: None,
            prefs: Prefs::default(),
            holds: HoldSettings::default(),
            buttons: buttons::none(),
            log: LogSettings::default(),
            library: LibraryIndex::default(),
        }
    }
}

impl Config {
    /// Brings out-of-range values back into range, so a hand-edited file cannot do harm.
    pub fn sanitize(&mut self) {
        self.max_intensity = self.max_intensity.clamp(1, HARDWARE_MAX);
        if !matches!(self.prefs.theme.as_str(), "system" | "light" | "dark") {
            self.prefs.theme = "system".into();
        }
        self.holds.sanitize();
        self.buttons = buttons::fit(std::mem::take(&mut self.buttons));
        if self.port == 0 {
            self.port = 4000;
        }
        if self.bind.is_empty() {
            self.bind = Config::default().bind;
        }
        // a file must be smaller than the total, so at least two files' worth of history is always kept
        self.log.max_total_mb = self.log.max_total_mb.clamp(2, 100_000);
        self.log.max_file_mb = self.log.max_file_mb.clamp(1, self.log.max_total_mb / 2);
        self.version = CONFIG_VERSION;
    }
}

/// The directory everything is saved in.
#[derive(Clone, Debug)]
pub struct ConfigDir {
    pub path: PathBuf,
}

impl ConfigDir {
    /// `--config-dir`, else `$XDG_CONFIG_HOME/dg-lab-websocket`, else `~/.config/dg-lab-websocket`.
    pub fn resolve(explicit: Option<PathBuf>) -> Result<Self> {
        if let Some(p) = explicit {
            return Ok(Self { path: p });
        }
        if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self { path: PathBuf::from(x).join("dg-lab-websocket") });
        }
        let home = std::env::var_os("HOME").context("HOME is not set; pass --config-dir")?;
        Ok(Self { path: PathBuf::from(home).join(".config").join("dg-lab-websocket") })
    }

    /// Creates the directory and its subdirectories, private to the user.
    pub fn ensure(&self) -> Result<()> {
        for sub in ["", "playlists", "sessions", "overrides"] {
            let p = self.path.join(sub);
            fs::create_dir_all(&p).with_context(|| format!("creating {}", p.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).ok();
            }
        }
        Ok(())
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn load_config(&self) -> Config {
        let path = self.file("config.json");
        let mut cfg = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Config>(&text) {
                Ok(c) => c,
                Err(e) => {
                    // never silently overwrite a file we could not read: move it aside and start from defaults
                    let aside = path.with_extension(format!("json.corrupt-{}", unix_secs()));
                    warn!("config.json could not be read ({e}); moving it to {} and using defaults", aside.display());
                    let _ = fs::rename(&path, &aside);
                    Config::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => {
                warn!("config.json could not be opened ({e}); using defaults");
                Config::default()
            }
        };
        cfg.sanitize();
        cfg
    }

    pub fn save_config(&self, cfg: &Config) -> Result<()> {
        write_json(&self.file("config.json"), cfg, true)
    }
}

pub fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Writes JSON atomically (temp file, then rename), mode 0600, optionally keeping the previous file as `.bak`.
pub fn write_json<T: Serialize>(path: &Path, value: &T, keep_backup: bool) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    let dir = path.parent().context("no parent directory")?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    {
        let mut f = open_private(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all().ok();
    }
    if keep_backup && path.exists() {
        let bak = path.with_extension(format!("{}.bak", path.extension().and_then(|e| e.to_str()).unwrap_or("json")));
        let _ = fs::copy(path, bak);
    }
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn open_private(path: &Path) -> Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    Ok(o.open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> ConfigDir {
        let p = std::env::temp_dir().join(format!("dgl-cfg-{name}-{}-{}", std::process::id(), rand::random::<u32>()));
        let d = ConfigDir { path: p };
        d.ensure().unwrap();
        d
    }

    #[test]
    fn defaults_match_the_decisions() {
        let c = Config::default();
        assert_eq!((c.port, c.max_intensity, c.override_mode), (4000, 200, OverrideMode::Temp));
        assert_eq!(c.bind, vec!["wifi", "127.0.0.1"]);
        assert!(!c.remote, "remote access is off until it is switched on");
        assert_eq!(c.prefs.theme, "system");
        assert_eq!((c.log.max_total_mb, c.log.max_file_mb), (500, 20));
        assert_eq!(c.log.max_total_bytes(), 500_000_000, "500 MB means 500,000,000 bytes or fewer, never more");
    }

    #[test]
    fn log_sizes_are_kept_sensible() {
        let d = tmp("logsize");
        fs::write(d.file("config.json"), r#"{ "log": { "maxTotalMb": 10, "maxFileMb": 50 } }"#).unwrap();
        let c = d.load_config();
        assert_eq!((c.log.max_total_mb, c.log.max_file_mb), (10, 5), "a file is at most half the total");
        fs::write(d.file("config.json"), r#"{ "log": { "maxTotalMb": 0, "maxFileMb": 0 } }"#).unwrap();
        let c = d.load_config();
        assert!(c.log.max_total_mb >= 2 && c.log.max_file_mb >= 1);
    }

    #[test]
    fn round_trips_and_keeps_a_backup() {
        let d = tmp("rt");
        let mut c = Config::default();
        c.max_intensity = 120;
        c.library.playlists.push(IndexEntry { name: "Warm-up".into(), slug: "warm-up".into() });
        d.save_config(&c).unwrap();
        c.max_intensity = 90;
        d.save_config(&c).unwrap();
        assert_eq!(d.load_config().max_intensity, 90);
        assert!(d.file("config.json.bak").exists(), "previous version is kept");
        assert_eq!(d.load_config().library.playlists[0].slug, "warm-up");
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let d = tmp("clamp");
        fs::write(d.file("config.json"), r#"{ "maxIntensity": 9999, "port": 0, "prefs": { "theme": "neon" }, "bind": [] }"#).unwrap();
        let c = d.load_config();
        assert_eq!((c.max_intensity, c.port, c.prefs.theme.as_str()), (200, 4000, "system"));
        assert!(!c.bind.is_empty());
    }

    #[test]
    fn a_corrupt_file_is_moved_aside_not_overwritten() {
        let d = tmp("corrupt");
        fs::write(d.file("config.json"), "{ not json").unwrap();
        let c = d.load_config();
        assert_eq!(c, { let mut x = Config::default(); x.sanitize(); x });
        let aside: Vec<_> = fs::read_dir(&d.path).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("corrupt")).collect();
        assert_eq!(aside.len(), 1, "the unreadable file is kept");
    }

    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("perm");
        d.save_config(&Config::default()).unwrap();
        assert_eq!(fs::metadata(d.file("config.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&d.path).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
