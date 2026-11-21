//! The Pawprints the person has paired, saved in `pawprints.json`. Every Pawprint advertises the same name, so each is kept by its
//! Bluetooth address, with a name the person gives it and whether it connects by itself.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::rules::Rule;
use crate::config::{ConfigDir, write_json};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedPaw {
    /// The Bluetooth address, upper case with colons.
    pub addr: String,
    pub name: String,
    /// Connect by itself when it switches on.
    #[serde(default = "yes")]
    pub auto: bool,
}

fn yes() -> bool {
    true
}

fn default_cap() -> i32 {
    25
}

fn default_loss() -> String {
    "stop".into()
}

impl Default for Saved {
    fn default() -> Self {
        Saved { pawprints: Vec::new(), rules: Vec::new(), next_rule: 1, cap: default_cap(), on_loss: default_loss(), next_no: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub pawprints: Vec<SavedPaw>,
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// The number the next rule takes. Never goes down.
    #[serde(default)]
    pub next_rule: u32,
    /// The most the Pawprints' rules may add to a channel, in total.
    #[serde(default = "default_cap")]
    pub cap: i32,
    /// What happens when a Pawprint with rules loses its link: `stop`, `keep` or `lower`.
    #[serde(default = "default_loss")]
    pub on_loss: String,
    /// The number the next default name takes ("Pawprint 3"). It never goes down, so a forgotten Pawprint's name is not reused.
    #[serde(default)]
    pub next_no: u32,
}

pub fn path(dir: &ConfigDir) -> std::path::PathBuf {
    dir.path.join("pawprints.json")
}

/// What the file holds. A missing file is an empty list; a file that cannot be read is kept as `.bad` and an empty list is used,
/// so it is never silently overwritten.
pub fn load(dir: &ConfigDir) -> Saved {
    load_from(&path(dir))
}

fn load_from(p: &Path) -> Saved {
    let Ok(text) = fs::read_to_string(p) else { return Saved::default() };
    match serde_json::from_str::<Saved>(&text) {
        Ok(mut s) => {
            for w in &mut s.pawprints {
                w.addr = normalise(&w.addr);
            }
            let highest = s.pawprints.iter().filter_map(|w| w.name.strip_prefix("Pawprint ").and_then(|n| n.trim().parse::<u32>().ok())).max().unwrap_or(0);
            s.next_no = s.next_no.max(highest + 1).max(1);
            s.next_rule = s.next_rule.max(s.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1).max(1);
            s.cap = s.cap.clamp(0, 100);
            if !matches!(s.on_loss.as_str(), "stop" | "keep" | "lower") {
                s.on_loss = "stop".into();
            }
            s
        }
        Err(e) => {
            warn!("{} cannot be read ({e}); keeping it as pawprints.json.bad and starting with no Pawprints", p.display());
            let _ = fs::rename(p, p.with_extension("json.bad"));
            Saved::default()
        }
    }
}

pub fn save(dir: &ConfigDir, s: &Saved) {
    if let Err(e) = write_json(&path(dir), s, false) {
        warn!("could not save the Pawprints: {e}");
    }
}

/// `18:24:13:02:60:87` however it was written (case, dashes).
pub fn normalise(addr: &str) -> String {
    addr.trim().to_uppercase().replace('-', ":")
}

impl Saved {
    pub fn find(&self, addr: &str) -> Option<usize> {
        let a = normalise(addr);
        self.pawprints.iter().position(|w| w.addr == a)
    }

    /// Adds a Pawprint with the next default name, or returns the one already saved under that address.
    pub fn add(&mut self, addr: &str) -> usize {
        if let Some(i) = self.find(addr) {
            return i;
        }
        let n = self.next_no.max(1);
        self.next_no = n + 1;
        self.pawprints.push(SavedPaw { addr: normalise(addr), name: format!("Pawprint {n}"), auto: true });
        self.pawprints.len() - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_numbered_and_never_reused() {
        let mut s = Saved::default();
        let a = s.add("18:24:13:02:60:87");
        let b = s.add("18:24:13:02:5F:C1");
        assert_eq!((s.pawprints[a].name.as_str(), s.pawprints[b].name.as_str()), ("Pawprint 1", "Pawprint 2"));
        s.pawprints.remove(a);
        let c = s.add("18:24:13:02:71:0A");
        assert_eq!(s.pawprints[c].name, "Pawprint 3");
    }

    #[test]
    fn the_same_address_is_the_same_pawprint() {
        let mut s = Saved::default();
        s.add("18:24:13:02:60:87");
        assert_eq!(s.add("18-24-13-02-60-87"), 0);
        assert_eq!(s.pawprints.len(), 1);
        assert_eq!(s.find("18:24:13:02:60:87".to_lowercase().as_str()), Some(0));
    }

    #[test]
    fn a_bad_file_is_kept_and_not_overwritten() {
        let d = std::env::temp_dir().join(format!("pp-store-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join("pawprints.json");
        fs::write(&p, "{ not json").unwrap();
        let s = load_from(&p);
        assert!(s.pawprints.is_empty());
        assert!(d.join("pawprints.json.bad").exists());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_loaded_list_carries_on_numbering_after_the_highest_name() {
        let d = std::env::temp_dir().join(format!("pp-store2-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join("pawprints.json");
        fs::write(&p, r#"{"pawprints":[{"addr":"aa-bb-cc-dd-ee-ff","name":"Pawprint 7"}]}"#).unwrap();
        let mut s = load_from(&p);
        assert_eq!(s.pawprints[0].addr, "AA:BB:CC:DD:EE:FF");
        assert!(s.pawprints[0].auto, "connect by itself is on unless the file says otherwise");
        let i = s.add("11:22:33:44:55:66");
        assert_eq!(s.pawprints[i].name, "Pawprint 8");
        fs::remove_dir_all(&d).ok();
    }
}
