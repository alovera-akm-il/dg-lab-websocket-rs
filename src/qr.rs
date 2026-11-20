//! The pairing QR code for the DG-LAB 4 app (docs/RESEARCH.md, section 3).

use qrcode::{EcLevel, QrCode, render::svg};

/// Percent-encodes everything except the unreserved characters, like JavaScript's `encodeURIComponent`.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// What the app scans: a link that tells it to connect to `ws_url` as a socket controller.
pub fn pairing_link(ws_url: &str) -> String {
    format!("https://dungeon-lab.cn/s/?v=1&action=socket&url={}", percent_encode(ws_url))
}

/// An SVG of the QR code for `data`: dark modules on a transparent ground, no quiet zone (the page adds its own).
pub fn svg(data: &str) -> Result<String, qrcode::types::QrError> {
    let code = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::M)?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(256, 256)
        .quiet_zone(false)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_matches_the_documented_format() {
        assert_eq!(
            pairing_link("ws://192.168.1.133:4000/v4?tid=9f3a21c4"),
            "https://dungeon-lab.cn/s/?v=1&action=socket&url=ws%3A%2F%2F192.168.1.133%3A4000%2Fv4%3Ftid%3D9f3a21c4"
        );
    }

    #[test]
    fn svg_renders() {
        let s = svg("hello").unwrap();
        assert!(s.starts_with("<?xml") || s.contains("<svg"));
    }
}
