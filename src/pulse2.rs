//! Pulse frames for the Coyote 2.0, made from the 3.0 frames the library stores (docs/RESEARCH.md, section 6.15).
//!
//! A 3.0 frame covers 100 ms with four (frequency, intensity) pairs per channel; a 2.0 frame covers the same 100 ms with
//! one setting, three bytes: the 24-bit word the box takes over Bluetooth (X in bits 4-0, Y in bits 14-5, Z in bits
//! 19-15), lowest byte first. X pulses in X ms, then Y ms of silence; Z is the pulse width in 5 microsecond steps.

/// A frame with no output.
pub const SILENT: &str = "000000";

/// The pulse period in milliseconds for a transmitted 3.0 frequency byte, undoing the 3.0 protocol's compression.
fn period_ms(v: u8) -> u32 {
    match v {
        10..=100 => v as u32,
        101..=200 => (v as u32 - 100) * 5 + 100,
        201..=240 => (v as u32 - 200) * 10 + 600,
        _ => 10,
    }
}

fn encode(x: u32, y: u32, z: u32) -> String {
    let word = (x & 0x1F) | ((y & 0x3FF) << 5) | ((z & 0x1F) << 15);
    format!("{:02X}{:02X}{:02X}", word & 0xFF, (word >> 8) & 0xFF, (word >> 16) & 0xFF)
}

/// One 3.0 frame (16 hex characters) as a 2.0 frame. A frame that is malformed, silent, or marks the channel muted (an
/// intensity above 100, which the 3.0 reads as "discard") becomes [`SILENT`].
pub fn convert_frame(v3: &str) -> String {
    let Some(b) = parse(v3) else { return SILENT.to_string() };
    let (freq, inten) = (&b[..4], &b[4..]);
    if inten.iter().any(|&i| i > 100) {
        return SILENT.to_string();
    }
    let z = inten.iter().map(|&i| i as u32).sum::<u32>() / 4 / 5;
    if z == 0 {
        return SILENT.to_string();
    }
    let period = (freq.iter().map(|&f| period_ms(f)).sum::<u32>() + 2) / 4;
    // the vendor's recommended split of the period into pulses and rest: X = sqrt(period / 1000) * 15, at least 1
    let x = (((period as f64 / 1000.0).sqrt() * 15.0).floor() as u32).clamp(1, 31);
    encode(x, (period - x).min(1023), z)
}

pub fn convert(frames: &[String]) -> Vec<String> {
    frames.iter().map(|f| convert_frame(f)).collect()
}

fn parse(hex: &str) -> Option<[u8; 8]> {
    if hex.len() != 16 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 8];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (3.0 frame, 2.0 frame) pairs from the vendor's own table, DG_WAVES_V2_V3_simple.js: Breathing, then Tide.
    const VENDOR: &[(&str, &str)] = &[
        ("0A0A0A0A00000000", "210100"),
        ("0A0A0A0A14141414", "210102"),
        ("0A0A0A0A28282828", "210104"),
        ("0A0A0A0A3C3C3C3C", "210106"),
        ("0A0A0A0A50505050", "210108"),
        ("0A0A0A0A64646464", "21010A"),
        ("0A0A0A0A64646464", "21010A"),
        ("0A0A0A0A64646464", "21010A"),
        ("0A0A0A0A00000000", "000000"),
        ("0A0A0A0A00000000", "000000"),
        ("0A0A0A0A00000000", "000000"),
        ("0A0A0A0A00000000", "000000"),
        ("0A0A0A0A00000000", "210100"),
        ("0B0B0B0B10101010", "418101"),
        ("0D0D0D0D21212121", "810103"),
        ("0E0E0E0E32323232", "A10105"),
        ("1010101042424242", "E18106"),
        ("1212121253535353", "210208"),
        ("1313131364646464", "41020A"),
        ("151515155C5C5C5C", "810209"),
        ("1616161654545454", "A10208"),
        ("181818184C4C4C4C", "E18207"),
        ("1A1A1A1A44444444", "218306"),
        ("1A1A1A1A00000000", "210300"),
        ("1B1B1B1B10101010", "418301"),
        ("1D1D1D1D21212121", "810303"),
    ];

    /// (X, Y, Z) of a 2.0 frame.
    fn decode(hex: &str) -> (u32, u32, u32) {
        let b: Vec<u32> = (0..3).map(|i| u32::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap()).collect();
        let w = b[0] | b[1] << 8 | b[2] << 16;
        (w & 0x1F, (w >> 5) & 0x3FF, (w >> 15) & 0x1F)
    }

    #[test]
    fn the_frame_layout_is_the_vendors() {
        assert_eq!(encode(1, 9, 0), "210100");
        assert_eq!(encode(1, 9, 4), "210102");
        assert_eq!(decode("41020A"), (1, 18, 20));
    }

    #[test]
    fn intensity_and_period_match_the_vendors_frames() {
        for (v3, v2) in VENDOR {
            let ours = decode(&convert_frame(v3));
            let theirs = decode(v2);
            // pulse width is exact; X is a free choice in the vendor data, so compare the period X + Y instead
            assert_eq!(ours.2, theirs.2, "width of {v3}");
            if theirs.2 > 0 {
                assert_eq!(ours.0 + ours.1, theirs.0 + theirs.1, "period of {v3}");
            }
        }
    }

    #[test]
    fn silence_stays_silent() {
        assert_eq!(convert_frame("0A0A0A0A00000000"), SILENT);
        assert_eq!(convert_frame("0A0A0A0A0A0A0A65"), SILENT, "a muted step discards the frame");
        assert_eq!(convert_frame("short"), SILENT);
        assert_eq!(convert_frame("é0A0A0A0A00000000"), SILENT, "no panic on non-ASCII");
    }

    #[test]
    fn a_whole_waveform_converts_to_valid_frames() {
        for w in crate::wave::all() {
            let out = convert(&w.frames);
            assert_eq!(out.len(), w.frames.len());
            for f in &out {
                assert_eq!(f.len(), 6, "{} gave {f}", w.id);
                let (x, y, z) = decode(f);
                assert!(x <= 31 && y <= 1023 && z <= 20, "{} gave {f}", w.id);
            }
        }
    }

    #[test]
    fn periods_undo_the_compression() {
        assert_eq!([period_ms(10), period_ms(100), period_ms(101), period_ms(200), period_ms(201), period_ms(240)], [10, 100, 105, 600, 610, 1000]);
    }
}
