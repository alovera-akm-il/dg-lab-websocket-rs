//! What a Pawprint says and what it is told. The formats are the vendor's (`dglab-bluetooth-protocol/paw-prints`), and
//! docs/RESEARCH.md section 6.14 records how they were checked on a real device. Only the raw sensor report is used; the
//! Pawprint's own trigger modes are not (section 6.16).

use serde::Serialize;

/// The 16-bit parts of the Bluetooth UUIDs (`0000xxxx-0000-1000-8000-00805f9b34fb`).
pub const SERVICE: u16 = 0x180C;
/// Commands are written here, without a response.
pub const WRITE: u16 = 0x150A;
/// Reports arrive here as notifications.
pub const NOTIFY: u16 = 0x150B;
/// The name a Pawprint advertises: V1.1 and V1.0 (which the DG-LAB app updates to V1.1). They are all alike, so a saved Pawprint is
/// told apart by its Bluetooth address.
pub const NAMES: [&str; 2] = ["47L120300", "47L120100"];

/// A report is silent for this long before the link is checked. The Pawprint sends ten a second.
pub const SILENCE_MS: u64 = 1000;

/// One raw sensor report (`D0`), every 100 ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Sample {
    /// Counts 0 to 255 and wraps; a jump is a missed report.
    pub seq: u8,
    pub button: bool,
    /// Overall movement, with no direction. It stops at 127.
    pub acc: u8,
    /// The three angles, in the Pawprint's own units (signed bytes).
    pub x: i8,
    pub y: i8,
    pub z: i8,
    /// The voltage input's reading on a 0 to 255 scale (nothing plugged in reads about 80; this is not the scale the trigger modes use).
    pub volt: u8,
}

impl Sample {
    /// The reading as the page draws it: `[button, movement, x, y, z, voltage]`.
    pub fn row(&self) -> [i32; 6] {
        [self.button as i32, self.acc as i32, self.x as i32, self.y as i32, self.z as i32, self.volt as i32]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// `51`: after a command, and when the battery changes. The percentage is noisy by about 10 points.
    Status { colour: u8, battery: u8 },
    Raw(Sample),
    /// Anything else (the trigger events `5A` `5B` `5C`, `F1`...), which this program does not ask for.
    Other(Vec<u8>),
}

pub fn decode(data: &[u8]) -> Report {
    match data {
        [0x51, colour, _device_type, battery, ..] => Report::Status { colour: *colour, battery: (*battery).min(100) },
        [0xD0, _colour, seq, button, acc, x, y, z, volt, ..] => {
            Report::Raw(Sample { seq: *seq, button: *button != 0, acc: *acc, x: *x as i8, y: *y as i8, z: *z as i8, volt: *volt })
        }
        other => Report::Other(other.to_vec()),
    }
}

/// `50`, the indicator colour (1 to 6), then 15 bytes: the trigger mode and its 14 bytes of settings.
fn command_50(colour: u8, mode: u8, settings: &[u8]) -> [u8; 17] {
    let mut c = [0u8; 17];
    c[0] = 0x50;
    c[1] = colour;
    c[2] = mode;
    c[3..3 + settings.len()].copy_from_slice(settings);
    c
}

/// No trigger mode. The vendor wants a `50` straight after connecting or the Pawprint disconnects.
pub fn no_trigger() -> [u8; 17] {
    command_50(1, 0x00, &[])
}

/// Report every sensor every 100 ms (mode `D0`). It stops the trigger modes.
pub fn raw_sensor() -> [u8; 17] {
    command_50(1, 0xD0, &[0x01])
}

/// The colour the lights rest on (yellow): what `50` sets and what Identify and the keepalive put back.
pub const RESTING_COLOUR: u8 = 1;

/// Shoulder lights: a steady colour (0 off, 1 yellow, 2 red, 3 purple, 4 blue, 5 cyan, 6 green, 7 white).
pub fn lights(colour: u8) -> [u8; 2] {
    [0x70, colour.min(7)]
}

/// How many reports went missing between two sequence numbers (0 when they follow each other).
pub fn missed(prev: u8, next: u8) -> u8 {
    next.wrapping_sub(prev).wrapping_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_raw_report_as_seen_on_a_real_pawprint() {
        // d0 01 0b 00 03 fc 02 42 50 was read from one: sequence 11, button up, movement 3, X -4, Y 2, Z 66, voltage byte 80
        let r = decode(&[0xd0, 0x01, 0x0b, 0x00, 0x03, 0xfc, 0x02, 0x42, 0x50]);
        assert_eq!(r, Report::Raw(Sample { seq: 11, button: false, acc: 3, x: -4, y: 2, z: 66, volt: 80 }));
    }

    #[test]
    fn any_nonzero_button_byte_is_a_press() {
        let Report::Raw(s) = decode(&[0xd0, 1, 0, 0x07, 0, 0, 0, 0, 0]) else { panic!() };
        assert!(s.button);
    }

    #[test]
    fn decodes_the_status_message() {
        assert_eq!(decode(&[0x51, 0x01, 0x03, 0x3c]), Report::Status { colour: 1, battery: 60 });
        // a figure above 100 is clamped, not shown as it is
        assert_eq!(decode(&[0x51, 0x01, 0x03, 0xff]), Report::Status { colour: 1, battery: 100 });
    }

    #[test]
    fn a_short_or_unknown_message_is_other() {
        assert_eq!(decode(&[0xd0, 1, 2]), Report::Other(vec![0xd0, 1, 2]));
        assert_eq!(decode(&[0x5a, 1, 20, 96]), Report::Other(vec![0x5a, 1, 20, 96]));
        assert_eq!(decode(&[]), Report::Other(vec![]));
    }

    #[test]
    fn commands_are_the_vendors_bytes() {
        assert_eq!(hex(&no_trigger()), "5001000000000000000000000000000000");
        assert_eq!(hex(&raw_sensor()), "5001d00100000000000000000000000000");
        assert_eq!(lights(6), [0x70, 6]);
        assert_eq!(lights(99), [0x70, 7]);
    }

    #[test]
    fn counts_missed_reports_across_the_wrap() {
        assert_eq!(missed(10, 11), 0);
        assert_eq!(missed(10, 13), 2);
        assert_eq!(missed(255, 0), 0);
        assert_eq!(missed(254, 1), 2);
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }
}
