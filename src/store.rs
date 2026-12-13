//! Saved playlists, sessions and override presets: one JSON file each, plus `workspace.json`
//! (docs/RESEARCH.md, section 6.10).
//!
//! `config.json` keeps an index of every saved item's name and file slug. The index is the fast path and sets the display
//! order; at start-up it is reconciled with the directories, so a file copied in by hand is picked up and a listed file
//! that has gone missing is dropped.

use std::{fs, path::PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tracing::warn;

use crate::{
    config::{ConfigDir, IndexEntry, write_json},
    hold::HoldSettings,
    model::{Mode, SavedEntry},
};

fn v1() -> u32 {
    1
}

pub trait Named {
    fn name(&self) -> &str;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedPlaylist {
    #[serde(default = "v1")]
    pub version: u32,
    pub name: String,
    pub mode: Mode,
    pub items: Vec<SavedEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedChannel {
    pub mode: Mode,
    pub items: Vec<SavedEntry>,
    /// The channel's base level when the session was saved. Absent in a session saved before levels were kept, and for a
    /// box that was not connected at the time; loading leaves the level alone in both cases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<u32>,
}

/// A box other than the first, in a saved session: matched to the box with the same key when the session is loaded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedBox {
    pub key: String,
    pub name: String,
    #[serde(rename = "A")]
    pub a: SavedChannel,
    #[serde(rename = "B")]
    pub b: SavedChannel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSession {
    #[serde(default = "v1")]
    pub version: u32,
    pub name: String,
    /// Seconds; 0 means until stopped.
    pub length: u32,
    /// The key of the box that `A` and `B` below belong to. Absent in a session saved before boxes could be removed, when
    /// they were always the first box's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_key: Option<String>,
    #[serde(rename = "A")]
    pub a: SavedChannel,
    #[serde(rename = "B")]
    pub b: SavedChannel,
    /// The other boxes. `A` and `B` above are the first box's, as older versions wrote them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boxes: Vec<SavedBox>,
    /// The Defer and Cooldown settings. Absent in a session saved before there were any; loading leaves them alone then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<HoldSettings>,
}

impl SavedSession {
    /// Whether the session holds any base level. One saved before levels were kept holds none, and loading it leaves the
    /// levels as they are.
    pub fn has_levels(&self) -> bool {
        let any = |a: &SavedChannel, b: &SavedChannel| a.base.is_some() || b.base.is_some();
        any(&self.a, &self.b) || self.boxes.iter().any(|x| any(&x.a, &x.b))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedOverride {
    #[serde(default = "v1")]
    pub version: u32,
    pub name: String,
    pub ch: String,
    pub delta: i32,
    pub dur: u32,
    pub wf: String,
    #[serde(default)]
    pub every: u32,
    #[serde(default)]
    pub times: u32,
}

impl Named for SavedPlaylist {
    fn name(&self) -> &str {
        &self.name
    }
}
impl Named for SavedSession {
    fn name(&self) -> &str {
        &self.name
    }
}
impl Named for SavedOverride {
    fn name(&self) -> &str {
        &self.name
    }
}

/// A lowercase, hyphenated file name stem for `name`.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "untitled".into() } else { out }
}

/// One directory of saved items, in index order.
pub struct Collection<T> {
    dir: PathBuf,
    entries: Vec<(IndexEntry, T)>,
}

impl<T: Named + Serialize + DeserializeOwned + Clone> Collection<T> {
    /// Loads the items listed in `index`, then any other valid `.json` file in the directory.
    /// Returns the collection and whether the index had to change.
    pub fn load(dir: PathBuf, index: &[IndexEntry]) -> (Self, bool) {
        let mut entries: Vec<(IndexEntry, T)> = Vec::new();
        let mut changed = false;

        for e in index {
            let path = dir.join(format!("{}.json", e.slug));
            match read_item::<T>(&path) {
                Some(item) if item.name().eq_ignore_ascii_case(&e.name) || !e.name.is_empty() => {
                    let entry = IndexEntry { name: item.name().to_string(), slug: e.slug.clone() };
                    if entry != *e {
                        changed = true;
                    }
                    entries.push((entry, item));
                }
                _ => {
                    warn!("saved file {} is listed in config.json but could not be read; dropping it from the index", path.display());
                    changed = true;
                }
            }
        }

        let mut extra: Vec<(String, T)> = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for f in rd.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
                if stem.starts_with('.') || entries.iter().any(|(e, _)| e.slug == stem) {
                    continue;
                }
                match read_item::<T>(&p) {
                    Some(item) => extra.push((stem, item)),
                    None => warn!("{} is not a valid saved file; leaving it alone", p.display()),
                }
            }
        }
        extra.sort_by_key(|(_, item)| item.name().to_lowercase());
        for (stem, item) in extra {
            if entries.iter().any(|(e, _)| e.name.eq_ignore_ascii_case(item.name())) {
                warn!("{stem}.json has the same name as another saved file ({}); skipping it", item.name());
                continue;
            }
            entries.push((IndexEntry { name: item.name().to_string(), slug: stem }, item));
            changed = true;
        }
        (Self { dir, entries }, changed)
    }

    pub fn index(&self) -> Vec<IndexEntry> {
        self.entries.iter().map(|(e, _)| e.clone()).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(_, t)| t)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn find(&self, name: &str) -> Option<&T> {
        self.entries.iter().find(|(e, _)| e.name.eq_ignore_ascii_case(name.trim())).map(|(_, t)| t)
    }

    /// Saves `item`, replacing an existing item of the same name (case-insensitively) and keeping its file.
    pub fn upsert(&mut self, item: T) -> Result<()> {
        if let Some(pos) = self.entries.iter().position(|(e, _)| e.name.eq_ignore_ascii_case(item.name())) {
            let slug = self.entries[pos].0.slug.clone();
            write_json(&self.dir.join(format!("{slug}.json")), &item, false)?;
            self.entries[pos] = (IndexEntry { name: item.name().to_string(), slug }, item);
        } else {
            let slug = self.free_slug(&slugify(item.name()));
            write_json(&self.dir.join(format!("{slug}.json")), &item, false)?;
            self.entries.push((IndexEntry { name: item.name().to_string(), slug }, item));
        }
        Ok(())
    }

    /// Deletes the item and its file. Returns whether there was one.
    pub fn remove(&mut self, name: &str) -> Result<bool> {
        let Some(pos) = self.entries.iter().position(|(e, _)| e.name.eq_ignore_ascii_case(name.trim())) else { return Ok(false) };
        let (entry, _) = self.entries.remove(pos);
        let path = self.dir.join(format!("{}.json", entry.slug));
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(true)
    }

    /// `base`, or `base-2`, `base-3` and so on, whichever no listed item or existing file uses.
    fn free_slug(&self, base: &str) -> String {
        let taken = |s: &str| self.entries.iter().any(|(e, _)| e.slug == s) || self.dir.join(format!("{s}.json")).exists();
        if !taken(base) {
            return base.to_string();
        }
        (2..).map(|n| format!("{base}-{n}")).find(|s| !taken(s)).unwrap()
    }
}

fn read_item<T: DeserializeOwned + Named>(path: &std::path::Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    let item: T = serde_json::from_str(&text).ok()?;
    if item.name().trim().is_empty() { None } else { Some(item) }
}

/// The three saved collections.
pub struct Library {
    pub playlists: Collection<SavedPlaylist>,
    pub sessions: Collection<SavedSession>,
    pub overrides: Collection<SavedOverride>,
}

impl Library {
    /// Loads everything, reconciling against `index`. Also says whether the index needs rewriting.
    pub fn load(dir: &ConfigDir, index: &crate::config::LibraryIndex) -> (Self, bool) {
        let (playlists, c1) = Collection::load(dir.file("playlists"), &index.playlists);
        let (sessions, c2) = Collection::load(dir.file("sessions"), &index.sessions);
        let (overrides, c3) = Collection::load(dir.file("overrides"), &index.overrides);
        (Self { playlists, sessions, overrides }, c1 || c2 || c3)
    }

    pub fn index(&self) -> crate::config::LibraryIndex {
        crate::config::LibraryIndex {
            playlists: self.playlists.index(),
            sessions: self.sessions.index(),
            overrides: self.overrides.index(),
        }
    }
}

// ---- workspace.json: where you left off ----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WsChannel {
    pub mode: Mode,
    pub items: Vec<SavedEntry>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WsSession {
    pub length: u32,
    pub name: Option<String>,
}

impl Default for WsSession {
    fn default() -> Self {
        Self { length: 1800, name: None }
    }
}

/// A box the program has known: its key and name, what it is, the IDs the app has given it, and its playlists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WsBox {
    pub key: String,
    pub name: String,
    /// `COYOTE_030` or `COYOTE_020`.
    pub kind: String,
    pub ids: Vec<String>,
    #[serde(rename = "A")]
    pub a: WsChannel,
    #[serde(rename = "B")]
    pub b: WsChannel,
}

/// Playlists and session settings as they were left. Never anything that is running, and never a level.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Workspace {
    pub version: u32,
    #[serde(rename = "A")]
    pub a: WsChannel,
    #[serde(rename = "B")]
    pub b: WsChannel,
    pub session: WsSession,
    /// The number the next new box takes (`box-N`). Kept so a box that was forgotten never has its key given to another.
    pub next_box: u32,
    /// Every box known, the first included (its playlists are also the top-level `A` and `B`, which older versions read).
    pub boxes: Vec<WsBox>,
}

pub fn load_workspace(dir: &ConfigDir) -> Workspace {
    let path = dir.file("workspace.json");
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            warn!("workspace.json could not be read ({e}); starting with empty playlists");
            Workspace::default()
        }),
        Err(_) => Workspace::default(),
    }
}

pub fn save_workspace(dir: &ConfigDir, ws: &Workspace) -> Result<()> {
    let mut ws = ws.clone();
    ws.version = 1;
    write_json(&dir.file("workspace.json"), &ws, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LibraryIndex;

    fn dir(name: &str) -> ConfigDir {
        let d = ConfigDir { path: std::env::temp_dir().join(format!("dgl-store-{name}-{}-{}", std::process::id(), rand::random::<u32>())) };
        d.ensure().unwrap();
        d
    }

    fn pl(name: &str) -> SavedPlaylist {
        SavedPlaylist { version: 1, name: name.into(), mode: Mode::Loop, items: vec![SavedEntry { wf: "TIDE".into(), dur: 30, level: 4 }] }
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("Warm-up"), "warm-up");
        assert_eq!(slugify("  Evening  routine!! "), "evening-routine");
        assert_eq!(slugify("***"), "untitled");
    }

    #[test]
    fn saving_writes_one_file_and_survives_a_reload() {
        let d = dir("save");
        let (mut c, _) = Collection::<SavedPlaylist>::load(d.file("playlists"), &[]);
        c.upsert(pl("Warm-up")).unwrap();
        assert!(d.file("playlists/warm-up.json").exists());
        let index = c.index();
        let (c2, changed) = Collection::<SavedPlaylist>::load(d.file("playlists"), &index);
        assert!(!changed);
        assert_eq!(c2.find("warm-UP").unwrap().items[0].level, 4);
    }

    #[test]
    fn names_that_slug_the_same_get_a_suffix_and_replacing_keeps_the_file() {
        let d = dir("slug");
        let (mut c, _) = Collection::<SavedPlaylist>::load(d.file("playlists"), &[]);
        c.upsert(pl("A b")).unwrap();
        c.upsert(pl("A-b")).unwrap();
        assert_eq!(c.index().iter().map(|e| e.slug.as_str()).collect::<Vec<_>>(), vec!["a-b", "a-b-2"]);
        let mut changed = pl("a B");
        changed.items[0].dur = 99;
        c.upsert(changed).unwrap();
        assert_eq!(c.len(), 2, "same name (case-insensitively) replaces");
        assert_eq!(c.find("A b").unwrap().items[0].dur, 99);
        assert_eq!(c.index()[0].slug, "a-b");
    }

    #[test]
    fn delete_removes_only_that_file() {
        let d = dir("del");
        let (mut c, _) = Collection::<SavedPlaylist>::load(d.file("playlists"), &[]);
        c.upsert(pl("One")).unwrap();
        c.upsert(pl("Two")).unwrap();
        assert!(c.remove("one").unwrap());
        assert!(!d.file("playlists/one.json").exists());
        assert!(d.file("playlists/two.json").exists());
        assert!(!c.remove("one").unwrap());
    }

    #[test]
    fn a_file_dropped_in_by_hand_is_picked_up_and_a_missing_one_dropped() {
        let d = dir("reconcile");
        let (mut c, _) = Collection::<SavedPlaylist>::load(d.file("playlists"), &[]);
        c.upsert(pl("Listed")).unwrap();
        c.upsert(pl("Gone")).unwrap();
        let index = c.index();
        fs::remove_file(d.file("playlists/gone.json")).unwrap();
        fs::write(d.file("playlists/handmade.json"), serde_json::to_string(&pl("Hand made")).unwrap()).unwrap();
        fs::write(d.file("playlists/broken.json"), "{ nope").unwrap();

        let (c2, changed) = Collection::<SavedPlaylist>::load(d.file("playlists"), &index);
        assert!(changed);
        let names: Vec<_> = c2.iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, vec!["Listed", "Hand made"], "index order first, then new files");
        assert!(d.file("playlists/broken.json").exists(), "an unreadable file is left exactly as it is");
        assert_eq!(fs::read_to_string(d.file("playlists/broken.json")).unwrap(), "{ nope");
    }

    #[test]
    fn the_index_follows_the_library() {
        let d = dir("index");
        let (lib, changed) = Library::load(&d, &LibraryIndex::default());
        assert!(!changed && lib.index() == LibraryIndex::default());
    }

    #[test]
    fn workspace_round_trips() {
        let d = dir("ws");
        let mut ws = Workspace::default();
        ws.a.items.push(SavedEntry { wf: "TIDE".into(), dur: 60, level: -3 });
        ws.a.name = Some("Warm-up".into());
        ws.session.length = 600;
        save_workspace(&d, &ws).unwrap();
        let back = load_workspace(&d);
        assert_eq!((back.a.items.len(), back.a.items[0].level, back.session.length), (1, -3, 600));
    }
}
