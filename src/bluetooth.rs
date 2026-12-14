//! Bluetooth speakers and headphones, through the Pi's own tools: `bluetoothctl`
//! finds, pairs and connects them, and the sound server is then pointed at the
//! one that connected. Apart from calling the last speaker again at startup,
//! nothing here runs unless the Bluetooth page asks for it.

use std::process::{Command, Stdio};
use std::cell::RefCell;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Seconds spent looking for devices each time the page asks.
const SCAN_SECS: u32 = 12;
/// Where the sound went before a Bluetooth device took it, so it can go back.
const RETURN_SINK: &str = "bt-return-sink";
/// The address of the speaker the sound was last sent to, kept until someone
/// disconnects it here, so it can be called again when the player starts.
const LAST_SPEAKER: &str = "bt-last";
/// Seconds between calls to the last speaker at startup; then it is left alone.
const CALLS: [u64; 5] = [0, 8, 15, 25, 40];
/// While Bluetooth is on and nothing is being asked for, how often the devices are
/// looked at again, so that a speaker that leaves or comes back by itself is noticed.
const IDLE_REFRESH: Duration = Duration::from_secs(12);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub mac: String,
    pub name: String,
    pub paired: bool,
    /// Whether the pairing's key has been kept, so that it outlasts a restart.
    pub bonded: bool,
    pub connected: bool,
    /// Whether it plays sound (a speaker, headphones, a receiver).
    pub audio: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// False where the tools are missing (a development machine).
    pub available: bool,
    pub on: bool,
    pub scanning: bool,
    /// What is happening, or what went wrong, in a sentence.
    pub note: String,
    pub devices: Vec<Device>,
}

pub enum Request {
    Refresh,
    Power(bool),
    Scan,
    /// Connect it, pairing first if need be; or disconnect it if it is connected.
    Tap(String),
    Forget(String),
}

/// The addresses and names in `bluetoothctl devices`: "Device AA:BB:CC:DD:EE:FF Name".
pub fn parse_devices(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("Device "))
        .filter_map(|rest| rest.split_once(' ').or(Some((rest, ""))))
        .filter(|(mac, _)| is_mac(mac))
        .map(|(mac, name)| (mac.to_string(), name.trim().to_string()))
        .collect()
}

fn is_mac(text: &str) -> bool {
    text.len() == 17 && text.split(':').count() == 6 && text.split(':').all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
}

/// One device from `bluetoothctl info`.
pub fn parse_info(mac: &str, listed_name: &str, text: &str) -> Device {
    let field = |key: &str| text.lines().filter_map(|line| line.trim().strip_prefix(key)).map(str::trim).next();
    let yes = |key: &str| field(key) == Some("yes");
    let name = field("Name:").or(field("Alias:")).unwrap_or(listed_name).to_string();
    let lower = text.to_ascii_lowercase();
    Device {
        mac: mac.to_string(),
        // A device that has not said its name is listed by its address, with dashes.
        name: if name.replace('-', ":").eq_ignore_ascii_case(mac) { String::new() } else { name },
        paired: yes("Paired:"),
        // Older tools do not say; a pairing they report is taken as kept.
        bonded: yes("Bonded:") || (yes("Paired:") && field("Bonded:").is_none()),
        // A device that is not paired can show a link for a moment and still play nothing.
        connected: yes("Connected:") && yes("Paired:"),
        // The "audio sink" service, or an icon that says it makes sound.
        audio: lower.contains("0000110b-") || field("Icon:").is_some_and(|icon| icon.starts_with("audio")),
    }
}

/// The devices worth listing: the paired ones, and nearby ones that play sound and have a name.
/// Connected first, then paired, then by name.
pub fn worth_listing(mut devices: Vec<Device>) -> Vec<Device> {
    devices.retain(|device| device.paired || (device.audio && !device.name.is_empty()));
    devices.sort_by(|a, b| (!a.connected, !a.paired, a.name.to_lowercase()).cmp(&(!b.connected, !b.paired, b.name.to_lowercase())));
    devices
}

/// The name the sound server gives a Bluetooth device's output, if it has one yet.
pub fn sink_for(mac: &str, sinks: &str) -> Option<String> {
    let wanted = mac.replace(':', "_").to_ascii_uppercase();
    sinks
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .find(|name| name.starts_with("bluez_output.") && name.to_ascii_uppercase().contains(&wanted))
        .map(str::to_string)
}

/// Run a command and give what it printed, or why it failed, in one line.
fn run(mut command: Command) -> Result<String, String> {
    let output = command.stdin(Stdio::null()).output().map_err(|error| error.to_string())?;
    let printed = String::from_utf8_lossy(&output.stdout).to_string();
    if output.status.success() {
        return Ok(printed);
    }
    let said = String::from_utf8_lossy(&output.stderr).to_string() + &printed;
    Err(said.lines().map(str::trim).filter(|line| !line.is_empty()).last().unwrap_or("it did not work").to_string())
}

/// `bluetoothctl`, given a limit so a device that never answers cannot hold the page up.
fn ctl(seconds: u32, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("timeout");
    command.arg(seconds.to_string()).arg("bluetoothctl").args(args);
    let printed = run(command)?;
    match failure(&printed) {
        Some(why) => Err(why),
        None => Ok(printed),
    }
}

/// `bluetoothctl` reports success to the shell even when what it was asked to do
/// failed, so its words are read: the line that says so, without colour codes.
pub fn failure(printed: &str) -> Option<String> {
    printed
        .lines()
        .map(|line| line.trim())
        .find(|line| line.starts_with("Failed to ") || line.ends_with(" not available") || line.starts_with("No default controller"))
        .map(|line| line.chars().filter(|c| !c.is_control()).collect::<String>().replace("[0m", ""))
}

fn sudo(args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("sudo");
    command.arg("-n").args(args);
    run(command)
}

fn pactl(args: &[&str]) -> Result<String, String> {
    let mut command = crate::vu::tool("pactl");
    command.args(args);
    run(command)
}

fn service_running() -> bool {
    Command::new("systemctl").args(["is-active", "--quiet", "bluetooth"]).status().is_ok_and(|status| status.success())
}

fn powered() -> bool {
    service_running() && ctl(5, &["show"]).is_ok_and(|text| text.lines().any(|line| line.trim() == "Powered: yes"))
}

fn devices() -> Vec<Device> {
    let listed = ctl(5, &["devices"]).map(|text| parse_devices(&text)).unwrap_or_default();
    worth_listing(listed.iter().map(|(mac, name)| parse_info(mac, name, &ctl(5, &["info", mac]).unwrap_or_default())).collect())
}

/// Send the sound to this device, remembering where it went before.
fn take_sound(mac: &str) -> Result<(), String> {
    let until = Instant::now() + Duration::from_secs(10);
    let sink = loop {
        if let Some(sink) = pactl(&["list", "short", "sinks"]).ok().and_then(|sinks| sink_for(mac, &sinks)) {
            break sink;
        }
        if Instant::now() > until {
            return Err("it connected, but offers no sound output".into());
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let before = pactl(&["get-default-sink"]).unwrap_or_default().trim().to_string();
    if !before.is_empty() && !before.starts_with("bluez_output.") {
        let _ = crate::write_whole(&crate::local_setting_file(RETURN_SINK), &before);
    }
    pactl(&["set-default-sink", &sink])?;
    let _ = crate::write_whole(&crate::local_setting_file(LAST_SPEAKER), mac);
    Ok(())
}

/// The speaker to call at startup, if the sound was on one when the player last ran.
fn last_speaker() -> Option<String> {
    let text = std::fs::read_to_string(crate::local_setting_file(LAST_SPEAKER)).ok()?;
    Some(text.trim().to_string()).filter(|mac| is_mac(mac))
}

fn forget_last_speaker() {
    let _ = std::fs::remove_file(crate::local_setting_file(LAST_SPEAKER));
}

/// What to do about the last speaker when the player starts.
#[derive(Debug, PartialEq)]
pub enum Startup {
    /// Nothing: no speaker was in use, or it is no longer paired.
    Leave,
    /// It is already connected; make sure the sound goes to it.
    Aim(String),
    /// It is paired but not connected; call it.
    Call(String),
}

pub fn startup(last: Option<&str>, devices: &[Device]) -> Startup {
    let Some(device) = last.and_then(|mac| devices.iter().find(|device| device.mac.eq_ignore_ascii_case(mac))) else {
        return Startup::Leave;
    };
    match (device.paired, device.connected) {
        (false, _) => {
            eprintln!("bluetooth: the last speaker is no longer paired, so it is not called");
            Startup::Leave
        }
        (true, true) => Startup::Aim(device.mac.clone()),
        (true, false) => Startup::Call(device.mac.clone()),
    }
}

/// A speaker that was already playing before this was kept track of: note it,
/// so the next start knows to call it.
fn note_speaker_in_use(devices: &[Device]) {
    if last_speaker().is_some() {
        return;
    }
    let sink = pactl(&["get-default-sink"]).unwrap_or_default();
    if let Some(device) = devices.iter().find(|device| device.connected && sink_for(&device.mac, &format!("0\t{}", sink.trim())).is_some()) {
        let _ = crate::write_whole(&crate::local_setting_file(LAST_SPEAKER), &device.mac);
    }
}

/// What to publish after looking again while idle: nothing when all is as it was last
/// published; otherwise the new devices, with the note on the page left as it is.
/// It only reports: nothing is scanned for and the sound is not moved.
pub fn idle_change(shown: &State, on: bool, devices: Vec<Device>) -> Option<State> {
    let devices = if on { devices } else { Vec::new() };
    if shown.on == on && shown.devices == devices {
        return None;
    }
    Some(State { on, devices, scanning: false, ..shown.clone() })
}

/// Send the sound back to where it went before Bluetooth took it.
fn return_sound() {
    let file = crate::local_setting_file(RETURN_SINK);
    if let Ok(before) = std::fs::read_to_string(&file) {
        if pactl(&["set-default-sink", before.trim()]).is_ok() {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Carries out what the Bluetooth page asks, one thing at a time, and reports back after each.
pub fn worker(requests: Receiver<Request>, publish: impl Fn(State)) {
    if std::env::var_os("FACEPLATE_BT_DEMO").is_some() {
        return demo(requests, publish);
    }
    let available = cfg!(target_os = "linux") && Command::new("bluetoothctl").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok();
    // What the page was last told, for the idle look to compare with.
    let shown = RefCell::new(State::default());
    let publish = |state: State| {
        *shown.borrow_mut() = state.clone();
        publish(state);
    };
    let report = |note: &str, scanning: bool| {
        let on = available && powered();
        publish(State { available, on, scanning, note: note.to_string(), devices: if on { devices() } else { Vec::new() } });
    };
    let name_of = |mac: &str| devices().into_iter().find(|device| device.mac == mac).map(|device| device.name).filter(|name| !name.is_empty()).unwrap_or_else(|| "the device".into());
    report("", false);
    // After a restart the player calls the speaker it was using; a speaker only
    // calls back by itself when it is the one that was switched on.
    let mut waiting = None;
    // At boot this can start before the radio is up, so a speaker that is owed a call is waited for.
    if available && last_speaker().is_some() {
        let until = Instant::now() + Duration::from_secs(30);
        while waiting.is_none() && Instant::now() < until && !powered() {
            waiting = requests.recv_timeout(Duration::from_secs(1)).ok();
        }
    }
    if available && waiting.is_none() && powered() {
        let known = devices();
        note_speaker_in_use(&known);
        match startup(last_speaker().as_deref(), &known) {
            Startup::Leave => {}
            Startup::Aim(mac) => drop(take_sound(&mac)),
            Startup::Call(mac) => {
                let name = name_of(&mac);
                let began = Instant::now();
                for after in CALLS {
                    // Anything asked for on the page comes first.
                    while began.elapsed() < Duration::from_secs(after) && waiting.is_none() {
                        waiting = requests.recv_timeout(Duration::from_millis(500)).ok();
                    }
                    if waiting.is_some() {
                        break;
                    }
                    match ctl(20, &["connect", &mac]).and_then(|_| take_sound(&mac)) {
                        Ok(()) => {
                            eprintln!("bluetooth: reconnected to {name}");
                            report("", false);
                            break;
                        }
                        Err(error) => eprintln!("bluetooth: calling {name}: {error}"),
                    }
                }
            }
        }
    }
    loop {
        // While Bluetooth is on, a quiet spell ends with another look at the devices.
        // Off, or without the tools, there is nothing to watch: wait for the page.
        let watching = available && shown.borrow().on;
        let request = match waiting.take() {
            Some(request) => request,
            None if watching => match requests.recv_timeout(IDLE_REFRESH) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) => {
                    let on = powered();
                    let change = idle_change(&shown.borrow(), on, if on { devices() } else { Vec::new() });
                    if let Some(state) = change {
                        publish(state);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match requests.recv() {
                Ok(request) => request,
                Err(_) => break,
            },
        };
        if !available {
            publish(State { note: "Bluetooth is only available on the player itself".into(), ..State::default() });
            continue;
        }
        let outcome: Result<(), String> = match request {
            Request::Refresh => Ok(()),
            Request::Power(true) => {
                report("Turning Bluetooth on\u{2026}", false);
                sudo(&["systemctl", "enable", "--now", "bluetooth"]).and_then(|_| {
                    // The radio takes a moment to appear after the service starts.
                    let until = Instant::now() + Duration::from_secs(8);
                    loop {
                        match ctl(5, &["power", "on"]) {
                            Ok(_) => break Ok(()),
                            Err(error) if Instant::now() > until => break Err(error),
                            Err(_) => std::thread::sleep(Duration::from_millis(500)),
                        }
                    }
                })
            }
            Request::Power(false) => {
                report("Turning Bluetooth off\u{2026}", false);
                let _ = ctl(5, &["power", "off"]);
                forget_last_speaker();
                return_sound();
                sudo(&["systemctl", "disable", "--now", "bluetooth"]).map(drop)
            }
            Request::Scan => {
                report("Looking for speakers and headphones\u{2026}", true);
                let _ = ctl(SCAN_SECS + 5, &["--timeout", &SCAN_SECS.to_string(), "scan", "on"]);
                Ok(())
            }
            Request::Tap(mac) => {
                let name = name_of(&mac);
                let now = parse_info(&mac, "", &ctl(5, &["info", &mac]).unwrap_or_default());
                if now.connected {
                    report(&format!("Disconnecting {name}\u{2026}"), false);
                    forget_last_speaker();
                    return_sound();
                    ctl(15, &["disconnect", &mac]).map(drop)
                } else {
                    report(&format!("Connecting to {name}\u{2026}"), false);
                    // Without this the radio pairs but does not keep the key, and the
                    // pairing is gone after a restart.
                    let _ = ctl(5, &["pairable", "on"]);
                    // A pairing made without its key being kept is made again, properly.
                    if now.paired && !now.bonded {
                        let _ = ctl(15, &["remove", &mac]);
                        let _ = ctl(12, &["--timeout", "7", "scan", "on"]);
                    }
                    // Speakers pair without a code. One that refuses is not in pairing mode,
                    // or remembers an older pairing with this player that has to be cleared on it.
                    let paired = if now.paired && now.bonded { Ok(()) } else { ctl(30, &["--agent=NoInputNoOutput", "pair", &mac]).map(drop) };
                    match paired {
                        Err(error) => {
                            eprintln!("bluetooth: pairing with {name}: {error}");
                            let _ = ctl(10, &["disconnect", &mac]);
                            Err(format!("{name} wouldn\u{2019}t pair. Put it in pairing mode and tap it again."))
                        }
                        Ok(()) => {
                            let _ = ctl(5, &["trust", &mac]);
                            ctl(30, &["connect", &mac]).map_err(|_| format!("Paired, but couldn\u{2019}t connect to {name}. Is it switched on?")).and_then(|_| take_sound(&mac))
                        }
                    }
                }
            }
            Request::Forget(mac) => {
                // The sound only moves if it was going to the device being forgotten.
                let in_use = parse_info(&mac, "", &ctl(5, &["info", &mac]).unwrap_or_default()).connected;
                if last_speaker().is_some_and(|last| last.eq_ignore_ascii_case(&mac)) {
                    forget_last_speaker();
                }
                if in_use {
                    return_sound();
                }
                ctl(15, &["remove", &mac]).map(drop)
            }
        };
        match outcome {
            Ok(()) => report("", false),
            Err(error) => {
                eprintln!("bluetooth: {error}");
                report(&error, false);
            }
        }
    }
}

/// Development: a made-up set of devices, to see the page without a radio.
fn demo(requests: Receiver<Request>, publish: impl Fn(State)) {
    let device = |mac: &str, name: &str, paired, connected| Device { mac: mac.into(), name: name.into(), paired, bonded: paired, connected, audio: true };
    let mut state = State {
        available: true,
        on: true,
        scanning: false,
        note: String::new(),
        devices: vec![
            device("00:00:00:00:00:01", "Workshop Speaker", true, true),
            device("00:00:00:00:00:02", "Bench Headphones", true, false),
            device("00:00:00:00:00:03", "Party Box 310", false, false),
        ],
    };
    publish(state.clone());
    for request in requests {
        match request {
            Request::Power(on) => state.on = on,
            Request::Tap(mac) => {
                for device in &mut state.devices {
                    let mine = device.mac == mac;
                    device.connected = mine && !device.connected;
                    device.paired |= mine;
                }
            }
            Request::Forget(mac) => state.devices.retain(|device| device.mac != mac),
            Request::Refresh | Request::Scan => {}
        }
        publish(State { devices: if state.on { state.devices.clone() } else { Vec::new() }, ..state.clone() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_whose_key_was_not_kept_is_told_apart() {
        let kept = parse_info("11:22:33:AA:BB:CC", "", "\tName: Amp\n\tPaired: yes\n\tBonded: yes\n\tConnected: no\n");
        let lost = parse_info("11:22:33:AA:BB:CC", "", "\tName: Amp\n\tPaired: yes\n\tBonded: no\n\tConnected: yes\n");
        let unsaid = parse_info("11:22:33:AA:BB:CC", "", "\tName: Amp\n\tPaired: yes\n\tConnected: no\n");
        assert_eq!((kept.bonded, lost.bonded, unsaid.bonded), (true, false, true));
        assert!(lost.paired && lost.connected);
    }

    #[test]
    fn the_last_speaker_is_called_at_startup_only_when_it_is_paired_and_away() {
        let device = |mac: &str, paired, connected| Device { mac: mac.into(), name: "Speaker".into(), paired, bonded: paired, connected, audio: true };
        let mac = "11:22:33:AA:BB:CC";
        assert_eq!(startup(None, &[device(mac, true, false)]), Startup::Leave);
        assert_eq!(startup(Some(mac), &[]), Startup::Leave);
        assert_eq!(startup(Some(mac), &[device(mac, false, false)]), Startup::Leave);
        assert_eq!(startup(Some("11:22:33:aa:bb:cc"), &[device(mac, true, false)]), Startup::Call(mac.into()));
        assert_eq!(startup(Some(mac), &[device(mac, true, true)]), Startup::Aim(mac.into()));
        assert_eq!(startup(Some(mac), &[device("00:00:00:00:00:01", true, false)]), Startup::Leave);
    }

    const INFO: &str = "Device 11:22:33:AA:BB:CC (public)\n\tName: Shop Speaker\n\tAlias: Shop Speaker\n\tClass: 0x00240414\n\tIcon: audio-card\n\tPaired: yes\n\tBonded: yes\n\tTrusted: yes\n\tBlocked: no\n\tConnected: no\n\tLegacyPairing: no\n\tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)\n";

    #[test]
    fn hears_a_failure_the_tool_reports_as_success() {
        assert_eq!(failure("Attempting to pair with 11:22:33:AA:BB:CC\nFailed to pair: org.bluez.Error.AuthenticationFailed\n").as_deref(), Some("Failed to pair: org.bluez.Error.AuthenticationFailed"));
        assert_eq!(failure("Device 11:22:33:AA:BB:CC not available\n").as_deref(), Some("Device 11:22:33:AA:BB:CC not available"));
        assert_eq!(failure("Attempting to pair with 11:22:33:AA:BB:CC\nPairing successful\n"), None);
        // A link without a pairing is not a connection that plays.
        assert!(!parse_info("11:22:33:AA:BB:CC", "", "\tName: D\n\tPaired: no\n\tConnected: yes\n").connected);
    }

    #[test]
    fn an_idle_look_reports_only_a_change_and_keeps_the_note() {
        let device = |connected| Device { mac: "11:22:33:AA:BB:CC".into(), name: "Speaker".into(), paired: true, bonded: true, connected, audio: true };
        let shown = State { available: true, on: true, scanning: false, note: "Speaker wouldn\u{2019}t pair.".into(), devices: vec![device(true)] };
        // Nothing has changed: nothing is published, so the page is left alone.
        assert_eq!(idle_change(&shown, true, vec![device(true)]), None);
        // The speaker went away by itself: the row changes, the note stays.
        let gone = idle_change(&shown, true, vec![device(false)]).expect("a change");
        assert!(!gone.devices[0].connected && gone.on && gone.available && !gone.scanning);
        assert_eq!(gone.note, shown.note);
        // It came back.
        assert!(idle_change(&gone, true, vec![device(true)]).expect("a change").devices[0].connected);
        // Bluetooth was switched off elsewhere: no devices are listed, whatever was read.
        let off = idle_change(&shown, false, vec![device(true)]).expect("a change");
        assert!(!off.on && off.devices.is_empty());
        assert_eq!(idle_change(&off, false, Vec::new()), None);
    }

    #[test]
    fn reads_the_device_list() {
        let found = parse_devices("Device 11:22:33:AA:BB:CC Shop Speaker\nDevice 44:55:66:77:88:99 44-55-66-77-88-99\n[CHG] noise\nDevice nonsense here\n");
        assert_eq!(found, vec![("11:22:33:AA:BB:CC".to_string(), "Shop Speaker".to_string()), ("44:55:66:77:88:99".to_string(), "44-55-66-77-88-99".to_string())]);
    }

    #[test]
    fn reads_one_device() {
        let device = parse_info("11:22:33:AA:BB:CC", "", INFO);
        assert_eq!(device, Device { mac: "11:22:33:AA:BB:CC".into(), name: "Shop Speaker".into(), paired: true, bonded: true, connected: false, audio: true });
        let nameless = parse_info("44:55:66:77:88:99", "44-55-66-77-88-99", "Device 44:55:66:77:88:99 (random)\n\tAlias: 44-55-66-77-88-99\n\tPaired: no\n\tConnected: no\n");
        assert!(nameless.name.is_empty() && !nameless.audio && !nameless.paired);
    }

    #[test]
    fn lists_paired_and_named_audio_devices_connected_first() {
        let device = |name: &str, paired, connected, audio| Device { mac: name.into(), name: name.into(), paired, bonded: paired, connected, audio };
        let listed = worth_listing(vec![
            device("zebra", false, false, true),
            device("", false, false, true),
            device("watch", false, false, false),
            device("keyboard", true, false, false),
            device("speaker", true, true, true),
        ]);
        assert_eq!(listed.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["speaker", "keyboard", "zebra"]);
    }

    #[test]
    fn finds_the_sound_output_of_a_device() {
        let sinks = "592\talsa_output.usb-Creative.analog-stereo\tPipeWire\ts24le\tRUNNING\n601\tbluez_output.11_22_33_AA_BB_CC.1\tPipeWire\ts16le\tSUSPENDED\n";
        assert_eq!(sink_for("11:22:33:aa:bb:cc", sinks).as_deref(), Some("bluez_output.11_22_33_AA_BB_CC.1"));
        assert_eq!(sink_for("00:00:00:00:00:00", sinks), None);
    }
}
