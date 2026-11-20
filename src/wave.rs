//! The built-in Coyote waveforms, shared with the web page (`web/data/waveforms.json`).
//!
//! A frame is 16 hex characters: four frequency bytes then four intensity bytes, covering 100 ms.

use std::sync::OnceLock;

use serde::Deserialize;

/// One frame covers this long.
pub const FRAME_MS: u64 = 100;

#[derive(Deserialize)]
struct Raw {
    id: String,
    name: String,
    frames: Vec<String>,
}

#[derive(Debug)]
pub struct Waveform {
    pub id: String,
    pub name: String,
    /// Upper-case hex frames, 16 characters each.
    pub frames: Vec<String>,
}

impl Waveform {
    /// The frame that plays `ms` into the waveform, looping.
    pub fn frame_at(&self, ms: u64) -> &str {
        &self.frames[((ms / FRAME_MS) as usize) % self.frames.len()]
    }
}

static WAVES: OnceLock<Vec<Waveform>> = OnceLock::new();

pub fn all() -> &'static [Waveform] {
    WAVES.get_or_init(|| {
        let raw: Vec<Raw> = serde_json::from_str(include_str!("../web/data/waveforms.json"))
            .expect("web/data/waveforms.json is valid");
        raw.into_iter().map(|r| Waveform { id: r.id, name: r.name, frames: r.frames }).collect()
    })
}

pub fn get(id: &str) -> Option<&'static Waveform> {
    all().iter().find(|w| w.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with any value out of range makes the box discard all four pairs for that channel
    /// (docs/RESEARCH.md, 4.3), so every built-in frame must be valid.
    #[test]
    fn every_frame_is_valid() {
        assert_eq!(all().len(), 24);
        for w in all() {
            assert!(!w.frames.is_empty(), "{} has no frames", w.id);
            for f in &w.frames {
                assert_eq!(f.len(), 16, "{}: {f}", w.id);
                let b: Vec<u8> = (0..8).map(|i| u8::from_str_radix(&f[i * 2..i * 2 + 2], 16).unwrap()).collect();
                assert!(b[..4].iter().all(|&x| (10..=240).contains(&x)), "{}: frequency out of range in {f}", w.id);
                assert!(b[4..].iter().all(|&x| x <= 100), "{}: intensity out of range in {f}", w.id);
            }
        }
    }

    #[test]
    fn frames_loop() {
        let w = get("EXTRUSTION").unwrap();
        assert_eq!(w.frame_at(0), w.frames[0]);
        assert_eq!(w.frame_at(100), w.frames[1]);
        assert_eq!(w.frame_at(200), w.frames[0]);
    }
}
