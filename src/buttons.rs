//! The buttons on a Bluetooth speaker or headphones. The Bluetooth service hands
//! each press to the system as a key on an input device named after the speaker,
//! "<name> (AVRCP)"; this watches for those devices and reads their keys.

use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
}

/// The input devices (as "event7") that carry a Bluetooth device's buttons, from
/// the system's list of input devices.
fn remotes(listing: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut ours = false;
    for line in listing.lines() {
        if let Some(name) = line.strip_prefix("N: Name=") {
            ours = name.trim().trim_matches('"').ends_with("(AVRCP)");
        } else if let Some(handlers) = line.strip_prefix("H: Handlers=") {
            if ours {
                found.extend(handlers.split_whitespace().find(|handler| handler.starts_with("event")).map(str::to_string));
            }
        }
    }
    found
}

/// The key a record from an input device says was pressed, if that is what it says.
/// A record is a time (16 bytes), then a kind, a code and a value.
fn pressed(record: &[u8; 24]) -> Option<u16> {
    let kind = u16::from_le_bytes([record[16], record[17]]);
    let code = u16::from_le_bytes([record[18], record[19]]);
    let value = i32::from_le_bytes([record[20], record[21], record[22], record[23]]);
    // Kind 1 is a key; value 1 is its press (0 the release, 2 a repeat).
    (kind == 1 && value == 1).then_some(code)
}

fn button(code: u16) -> Option<Button> {
    Some(match code {
        200 | 207 => Button::Play,
        201 | 119 | 166 => Button::Pause,
        164 => Button::PlayPause,
        163 => Button::Next,
        165 => Button::Previous,
        115 => Button::VolumeUp,
        114 => Button::VolumeDown,
        _ => return None,
    })
}

/// Watch for Bluetooth devices coming and going, and report each button pressed.
pub fn watch(report: impl Fn(Button) + Send + Sync + 'static) {
    let report = Arc::new(report);
    let open: Arc<Mutex<HashSet<String>>> = Arc::default();
    loop {
        let listing = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
        for event in remotes(&listing) {
            if !open.lock().unwrap().insert(event.clone()) {
                continue;
            }
            let (report, open) = (report.clone(), open.clone());
            thread::spawn(move || {
                match std::fs::File::open(format!("/dev/input/{event}")) {
                    Ok(mut device) => {
                        eprintln!("listening for Bluetooth buttons on {event}");
                        let mut record = [0u8; 24];
                        // Reading fails when the speaker disconnects and its device goes away.
                        while device.read_exact(&mut record).is_ok() {
                            let Some(code) = pressed(&record) else { continue };
                            match button(code) {
                                Some(button) => report(button),
                                None => eprintln!("Bluetooth button {code} has no use here"),
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("Bluetooth buttons on {event} can't be read: {error}");
                        // Not tried again straight away.
                        thread::sleep(Duration::from_secs(60));
                    }
                }
                open.lock().unwrap().remove(&event);
            });
        }
        thread::sleep(Duration::from_secs(3));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speaker_is_found_among_the_input_devices() {
        let listing = "N: Name=\"pwr_button\"\nH: Handlers=kbd event2 \n\nN: Name=\"D03 (AVRCP)\"\nP: Phys=x\nH: Handlers=kbd event7 \nB: KEY=1\n\nN: Name=\"Sound Blaster\"\nH: Handlers=kbd event1 \n";
        assert_eq!(remotes(listing), vec!["event7".to_string()]);
        assert!(remotes("").is_empty());
    }

    #[test]
    fn only_a_press_counts() {
        let record = |kind: u16, code: u16, value: i32| {
            let mut bytes = [0u8; 24];
            bytes[16..18].copy_from_slice(&kind.to_le_bytes());
            bytes[18..20].copy_from_slice(&code.to_le_bytes());
            bytes[20..24].copy_from_slice(&value.to_le_bytes());
            bytes
        };
        assert_eq!(pressed(&record(1, 163, 1)).and_then(button), Some(Button::Next));
        assert_eq!(pressed(&record(1, 165, 1)).and_then(button), Some(Button::Previous));
        // The release, a repeat, and the marker that ends each report.
        assert_eq!(pressed(&record(1, 163, 0)), None);
        assert_eq!(pressed(&record(1, 163, 2)), None);
        assert_eq!(pressed(&record(0, 0, 0)), None);
        assert_eq!(pressed(&record(1, 168, 1)).and_then(button), None);
    }
}
