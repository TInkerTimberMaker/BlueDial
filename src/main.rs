//! Faceplate: a native touch front end for headless Plexamp.
//!
//! Environment:
//!   PLEXAMP_URL           Plexamp's local API (default http://127.0.0.1:32500)
//!   PLEXAMP_SETTINGS_DIR  Plexamp settings folder (default ~/.local/share/Plexamp/Settings)
//!   PLEXAMP_SETTINGS_SSH  development: read those settings from user@host over SSH
//!   FACEPLATE_SPLASH        development: show the starting picture even with the switches below
//!   FACEPLATE_PAGE          development: page to open on (0 now playing, 1 home, 2 settings, 3 queue, 4 library, 5 search, 6 tuner)
//!   FACEPLATE_SNAPSHOT      development: save a PNG of the window to this path after
//!                         FACEPLATE_SNAPSHOT_AFTER seconds (default 5), then exit
//!   FACEPLATE_TAPS          development: inject taps "x,y@ms" and swipes "x,y>x2,y2@ms", separated by ";"

mod account;
mod attractor;
mod bluetooth;
mod buttons;
mod endless;
mod jukebox;
mod library;
mod plexamp;
mod tuner;
mod tuner_sound;
mod vu;

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use plexamp::{Client, Config, Home, Item, Lyrics, Snapshot};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel, Weak};

slint::include_modules!();

type Pixels = SharedPixelBuffer<Rgba8Pixel>;
/// Track id and line start times (ms) of the lyrics on screen, shared so the
/// player worker can mark the current line as the position advances.
type LyricTimes = Arc<Mutex<(String, Vec<i64>)>>;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// After a seek or volume change, ignore polled values briefly so the slider
/// does not jump back to the old position before Plexamp catches up.
const SETTLE_TIME: Duration = Duration::from_millis(900);
const COVER_SIZE: u32 = 720;
const TILE_SIZE: u32 = 256;
/// How long a refused lyrics request is remembered before asking again.
/// How many tracks around the current one the Queue screen lists.
const QUEUE_WINDOW: u32 = 60;
/// Minutes without a touch before the screensaver appears (FACEPLATE_IDLE_SECS overrides; 0 turns it off).
const IDLE_AFTER_SECS: u64 = 10 * 60;
/// The mosaic is 7 by 4. A flip takes about a second and, during a burst, one starts every 400 ms.
const MOSAIC_TILES: usize = 28;
const FLIP_EVERY: Duration = Duration::from_millis(400);
const FLIP_REST: Duration = Duration::from_secs(4);
/// Covers flip in bursts of about a quarter of the field, with a still spell between.
const BURST_TILES: (usize, usize) = (7, 8);
const BURST_PAUSE_SECS: (usize, usize) = (30, 45);
/// The attractor is drawn at half the screen's size and scaled up, ten times a second.
const ATTRACTOR_SIZE: (usize, usize) = (512, 300);
const ATTRACTOR_FRAME: Duration = Duration::from_millis(100);
/// Settings that are this app's own rather than Plexamp's: (key, label, choices).
/// A choice is (saved value, label, description); the first is the default.
/// Each is remembered in its own small file under ~/.config/faceplate.
type LocalSetting = (&'static str, &'static str, &'static [(&'static str, &'static str, &'static str)]);
const THEME_KEY: &str = "theme";
const SAVER_KEY: &str = "screensaver";
const ENDLESS_KEY: &str = "endless";
const SAVER_ON_KEY: &str = "saver-on";
const SAVER_MINUTES_KEY: &str = "saver-minutes";
/// The waits the Screensaver page steps through, in minutes.
const SAVER_MINUTES: &[u64] = &[1, 2, 5, 10, 15, 30, 60];
const VU_VIEW: &str = "vu-view";
const CARDS_KEY: &str = "cards";
/// The cards that can sit beside Now Playing: (number in the UI, name, short name, what it is).
const CARDS: &[(i32, &str, &str, &str)] = &[
    (1, "Up next and Related", "Up next", "A small player beside the queue and related songs"),
    (2, "Jukebox", "Jukebox", "The code guests scan to add songs and vote"),
    (3, "Meters", "Meters", "Needles and LED lamps that follow the sound"),
    (4, "Equalizer", "Equalizer", "Ten faders that shape the sound"),
    (5, "Stats", "Stats", "Play counts and the numbers behind the song"),
];
const LOCAL_SETTINGS: &[LocalSetting] = &[
    (
        THEME_KEY,
        "Theme",
        &[
            ("signal", "Signal & Sleeve", "Dark plum with warm cream type"),
            ("walnut", "Walnut Hi-Fi", "A cream faceplate in a walnut case"),
            ("wave", "New Wave \u{2019}82", "Indigo and pink, hard shadows, capitals"),
            ("console", "Studio Console", "Olive rack gear with ivory keys"),
            ("dial", "Blue Dial", "Brushed silver, dark glass and a blue-lit scale"),
            ("night-ferry", "Night Ferry", "A harbour at night: navy, cream type and an amber lamp"),
            ("reading-room", "Reading Room", "A cloth-bound book: green boards, a cream page and a rust ribbon"),
            ("blue-dial-real", "Blue Dial Real", "Blue Dial as hardware: walnut, brushed aluminium and turned-metal keys"),
        ],
    ),
    (
        SAVER_KEY,
        "Screensaver",
        &[
            ("covers", "Album covers", "A wall of covers that turn over"),
            ("attractor", "Attractor", "A pattern that moves with the music's loudness"),
            ("flying-tapesters", "Flying Tapesters", "Winged tape decks and reels drift across the screen"),
        ],
    ),
    (
        ENDLESS_KEY,
        "Endless queue",
        &[
            ("on", "On", "When the queue runs out, related songs are added to keep the music going"),
            ("off", "Off", "The music stops at the end of the queue"),
        ],
    ),
];
const PLEXAMP_KEY: &str = "plexamp";
const BLUETOOTH_KEY: &str = "bluetooth";
/// Things Settings can do to the machine: (key, name, what it is for, shown while it runs, command).
/// The touch screen runs as an ordinary user, so these go through sudo, which the Pi allows without a password.
const SYSTEM_ACTIONS: &[(&str, &str, &str, &str, &[&str])] = &[
    (
        "restart-plexamp",
        "Restart Plexamp",
        "If the music won\u{2019}t play or the player is offline",
        "Restarting Plexamp\u{2026}",
        &["sudo", "-n", "systemctl", "restart", "plexamp"],
    ),
    (
        "restart-system",
        "Restart System",
        "Restarts the whole player; takes about a minute",
        "Restarting\u{2026}",
        &["sudo", "-n", "systemctl", "reboot"],
    ),
];
/// How fast the now-playing card drifts, in pixels per second.
const CARD_SPEED: f32 = 14.0;
/// Covers kept for the screensaver mosaic, and the size they are fetched at.
const MOSAIC_COVERS: usize = 48;
const MOSAIC_TILE: u32 = 160;
const MOSAIC_REFRESH: Duration = Duration::from_secs(6 * 60 * 60);
const LYRICS_BACKOFF: Duration = Duration::from_secs(15 * 60);

enum Command {
    PlayPause,
    Next,
    Previous,
    Seek(i32),
    Volume(i32),
    PlayTarget { target: String, start: Option<String>, shuffle: bool },
    Repeat(i32),
    SkipTo { rating_key: String, item_id: String },
    Pause,
    /// Replace the queue with songs like this one.
    Radio { track: String, artist: String, offset_ms: i64 },
}

enum LibraryRequest {
    LoadHome,
    LoadSettings,
    SetSetting { key: String, value: String },
    OpenPicker(String),
    LoadLyrics(String),
    LoadQueue { queue_id: String, current: String },
    /// `browse` is true for the artist page, false for the panel over Now Playing.
    LoadArtist { artist: String, browse: bool },
    LoadAlbum(String),
    /// Tracks that go with the one playing, for the list beside the small player.
    LoadRelated { artist: String, track: String },
    /// The numbers for the stats card; `track` is empty when nothing is playing.
    LoadStats { track: String },
    Enqueue { queue_id: String, track: String, next: bool },
    Rate { track: String, rating: i32 },
    Shuffle { queue_id: String, on: bool, track: String, position_ms: i64 },
}

/// The Plexamp settings surfaced on the Settings screen, in display order.
/// (key, label, is a simple on/off toggle)
const SETTINGS: &[(&str, &str, bool)] = &[
    ("audioDeviceUuid", "Audio output", false),
    ("loudnessLeveling", "Loudness leveling", true),
    ("sweetFades", "Sweet fades", true),
    ("audioLimiter", "Limiter", true),
    ("audioPreamp", "Preamp", false),
    ("sampleRateMatching", "Sample rate matching", false),
    ("sampleRateConversionQuality", "Resampling quality", false),
    ("qualityStreamingWiFi", "Streaming quality", false),
    ("equalizer", "Equalizer", true),
    ("autoPlayEnabled", "Autoplay when the queue ends", true),
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(folder) = std::env::var("FACEPLATE_ATTRACTOR_DUMP") {
        dump_attractors(&folder);
        return Ok(());
    }
    // This app's settings (guests' votes among them) are for its own user only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = local_setting_file("");
        // Settings from when this was called Plexamp Touch come along.
        if let (Some(above), false) = (folder.parent(), folder.exists()) {
            let before = above.join("plexamp-touch");
            if before.is_dir() {
                let _ = std::fs::rename(before, &folder);
            }
        }
        if std::fs::create_dir_all(&folder).is_ok() {
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
        }
    }
    let config = Config::from_env();
    let ui = AppWindow::new()?;
    let (commands, inbox) = mpsc::channel::<Command>();
    let (library, library_inbox) = mpsc::channel::<LibraryRequest>();

    ui.on_play_pause({
        let commands = commands.clone();
        move || drop(commands.send(Command::PlayPause))
    });
    ui.on_next({
        let commands = commands.clone();
        move || drop(commands.send(Command::Next))
    });
    ui.on_previous({
        let commands = commands.clone();
        move || drop(commands.send(Command::Previous))
    });
    ui.on_seek({
        let commands = commands.clone();
        move |ms| drop(commands.send(Command::Seek(ms)))
    });
    ui.on_set_volume({
        let commands = commands.clone();
        move |volume| drop(commands.send(Command::Volume(volume)))
    });
    ui.on_play_target({
        let commands = commands.clone();
        move |target| {
            drop(commands.send(Command::PlayTarget { target: target.to_string(), start: None, shuffle: false }))
        }
    });
    // A station grown from one song; the ones saved are offered again on Home.
    show_saved_stations(&ui);
    ui.on_start_radio({
        let (commands, weak) = (commands.clone(), ui.as_weak());
        move |track, artist| {
            let Some(ui) = weak.upgrade() else { return };
            // The song that is playing carries on from where it is.
            let offset_ms = if ui.get_rating_key() == track { ui.get_position_ms() as i64 } else { 0 };
            drop(commands.send(Command::Radio { track: track.to_string(), artist: artist.to_string(), offset_ms }))
        }
    });
    ui.on_save_station({
        let weak = ui.as_weak();
        move |key, artist_key, title, artist| {
            let mut stations = saved_stations();
            if !stations.iter().any(|station| station[0] == key.as_str()) {
                stations.push([key.to_string(), artist_key.to_string(), title.to_string(), artist.to_string()]);
                save_local_choice(STATIONS_KEY, &stations_text(&stations));
            }
            if let Some(ui) = weak.upgrade() {
                show_saved_stations(&ui);
            }
        }
    });
    ui.on_remove_station({
        let weak = ui.as_weak();
        move |key| {
            let mut stations = saved_stations();
            stations.retain(|station| station[0] != key.as_str());
            save_local_choice(STATIONS_KEY, &stations_text(&stations));
            if let Some(ui) = weak.upgrade() {
                show_saved_stations(&ui);
            }
        }
    });
    ui.on_play_album({
        let commands = commands.clone();
        move |target, track, shuffle| {
            let start = Some(track.to_string()).filter(|track| !track.is_empty());
            drop(commands.send(Command::PlayTarget { target: target.to_string(), start, shuffle }))
        }
    });
    ui.on_set_shuffle({
        let library = library.clone();
        move |queue_id, on, track, position_ms| {
            drop(library.send(LibraryRequest::Shuffle {
                queue_id: queue_id.to_string(),
                on,
                track: track.to_string(),
                position_ms: position_ms as i64,
            }))
        }
    });
    ui.on_set_repeat({
        let commands = commands.clone();
        move |mode| drop(commands.send(Command::Repeat(mode)))
    });
    ui.on_skip_to({
        let commands = commands.clone();
        move |rating_key, item_id| {
            drop(commands.send(Command::SkipTo { rating_key: rating_key.to_string(), item_id: item_id.to_string() }))
        }
    });
    ui.on_load_queue({
        let library = library.clone();
        move |queue_id, current| {
            drop(library.send(LibraryRequest::LoadQueue { queue_id: queue_id.to_string(), current: current.to_string() }))
        }
    });
    ui.on_load_artist({
        let library = library.clone();
        move |artist, browse| drop(library.send(LibraryRequest::LoadArtist { artist: artist.to_string(), browse }))
    });
    ui.on_load_stats({
        let library = library.clone();
        move |track| drop(library.send(LibraryRequest::LoadStats { track: track.to_string() }))
    });
    ui.on_load_related({
        let library = library.clone();
        move |artist, track| {
            drop(library.send(LibraryRequest::LoadRelated { artist: artist.to_string(), track: track.to_string() }))
        }
    });
    ui.on_load_album({
        let library = library.clone();
        move |album| drop(library.send(LibraryRequest::LoadAlbum(album.to_string())))
    });
    ui.on_enqueue({
        let library = library.clone();
        move |queue_id, track, next| {
            drop(library.send(LibraryRequest::Enqueue { queue_id: queue_id.to_string(), track: track.to_string(), next }))
        }
    });
    ui.on_rate({
        let library = library.clone();
        move |track, rating| drop(library.send(LibraryRequest::Rate { track: track.to_string(), rating }))
    });
    ui.on_load_home({
        let library = library.clone();
        move || drop(library.send(LibraryRequest::LoadHome))
    });
    show_local_settings(&ui);
    ui.on_load_settings({
        let library = library.clone();
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                show_local_settings(&ui);
            }
            drop(library.send(LibraryRequest::LoadSettings))
        }
    });
    // The equalizer card: Plexamp holds the ten band levels; the faders read and write them.
    let (equalizer, equalizer_requests) = mpsc::channel::<EqRequest>();
    {
        let (config, weak) = (config.clone(), ui.as_weak());
        thread::spawn(move || equalizer_worker(config, equalizer_requests, weak));
    }
    ui.set_eq_values(ModelRc::new(VecModel::from(vec![0.0f32; EQ_BANDS])));
    ui.set_eq_curve(ModelRc::new(VecModel::from(vec![0.0f32; EQ_CURVE_POINTS])));
    drop(equalizer.send(EqRequest::Load));
    ui.on_eq_load({
        let equalizer = equalizer.clone();
        move || drop(equalizer.send(EqRequest::Load))
    });
    // The starting picture, except where a development switch wants a page straight away.
    ui.set_splash_wanted(
        std::env::var_os("FACEPLATE_SPLASH").is_some()
            || (std::env::var_os("FACEPLATE_SNAPSHOT").is_none() && std::env::var_os("FACEPLATE_PAGE").is_none() && std::env::var_os("FACEPLATE_TAPS").is_none()),
    );
    ui.set_eq_presets(ModelRc::new(VecModel::from(EQ_PRESETS.iter().map(|(name, _)| slint::SharedString::from(*name)).collect::<Vec<_>>())));
    ui.on_eq_changed({
        let (equalizer, weak) = (equalizer.clone(), ui.as_weak());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let levels: Vec<f32> = ui.get_eq_values().iter().collect();
            ui.set_eq_curve(ModelRc::new(VecModel::from(eq_response(&levels))));
            ui.set_eq_preset(eq_preset(&levels));
            drop(equalizer.send(EqRequest::Levels(levels)))
        }
    });
    ui.on_eq_choose({
        let (equalizer, weak) = (equalizer.clone(), ui.as_weak());
        move |which| {
            let Some(ui) = weak.upgrade() else { return };
            let Some((_, preset)) = EQ_PRESETS.get(which as usize) else { return };
            let levels = ui.get_eq_values();
            for (band, level) in preset.iter().enumerate() {
                levels.set_row_data(band, *level);
            }
            ui.set_eq_curve(ModelRc::new(VecModel::from(eq_response(preset))));
            ui.set_eq_preset(which);
            drop(equalizer.send(EqRequest::Levels(preset.to_vec())))
        }
    });
    ui.on_eq_toggle({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_eq_on(!ui.get_eq_on());
            drop(equalizer.send(EqRequest::On(ui.get_eq_on())))
        }
    });
    // The Plex account: signing the player in and out.
    let (account, account_requests) = mpsc::channel::<account::Request>();
    {
        let (weak, config) = (ui.as_weak(), config.clone());
        thread::spawn(move || {
            let first = std::sync::atomic::AtomicBool::new(true);
            account::worker(config, account_requests, move |state| {
                let first = first.swap(false, Ordering::Relaxed);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_account_available(state.available);
                    ui.set_account_in(state.signed_in);
                    ui.set_account_busy(state.busy);
                    ui.set_account_user(state.user.as_str().into());
                    ui.set_account_player(state.player.as_str().into());
                    ui.set_account_note(state.note.into());
                    ui.set_account_summary(if !state.signed_in { "Signed out".into() } else if state.user.is_empty() { "Signed in".into() } else { state.user.as_str().into() });
                    ui.set_account_link(state.link_code.into());
                    // The name on show is the one in force: the player's own, or the
                    // one it will be given. Left alone while it is being typed.
                    if ui.get_account_name().is_empty() && !ui.get_account_renaming() {
                        ui.set_account_name(if state.player.is_empty() { account::FIRST_NAME.into() } else { state.player.into() });
                    }
                    // A player that is signed out can do nothing else, so the way in is shown at once.
                    if first && state.available && !state.signed_in {
                        ui.set_page(2);
                        ui.set_account_open(true);
                    }
                    show_local_settings(&ui);
                    if state.restart {
                        // Everything that talks to Plex starts afresh with the new sign-in.
                        thread::spawn(|| {
                            thread::sleep(Duration::from_secs(3));
                            let _ = std::process::Command::new("sudo").args(["-n", "systemctl", "restart", "faceplate"]).status();
                        });
                    }
                });
            })
        });
    }
    if let Some((pixels, width, height)) = jukebox::qr("https://plex.tv/link") {
        ui.set_account_qr(Image::from_rgba8(Pixels::clone_from_slice(&pixels, width, height)));
    }
    ui.on_account_refresh({
        let account = account.clone();
        move || drop(account.send(account::Request::Refresh))
    });
    ui.on_account_sign_out({
        let account = account.clone();
        move || drop(account.send(account::Request::SignOut))
    });
    ui.on_account_leave({
        let account = account.clone();
        move || drop(account.send(account::Request::Leave))
    });
    ui.on_account_edit({
        let (weak, account) = (ui.as_weak(), account.clone());
        move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let mut words = ui.get_account_name().to_string();
            match key.as_str() {
                "erase" => drop(words.pop()),
                "clear" => words.clear(),
                letter if words.chars().count() < 32 => words.push_str(letter),
                _ => {}
            }
            ui.set_account_name(words.as_str().into());
            drop(account.send(account::Request::Name(words)))
        }
    });
    // Bluetooth speakers: the page asks, a worker does it and reports back.
    let (bluetooth, bluetooth_requests) = mpsc::channel::<bluetooth::Request>();
    {
        let weak = ui.as_weak();
        thread::spawn(move || {
            bluetooth::worker(bluetooth_requests, move |state| {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    let connected = state.devices.iter().find(|device| device.connected).map(|device| device.name.clone());
                    ui.set_bt_summary(connected.unwrap_or_else(|| if state.on { "On".into() } else { "Off".into() }).into());
                    ui.set_bt_available(state.available);
                    ui.set_bt_on(state.on);
                    ui.set_bt_scanning(state.scanning);
                    ui.set_bt_note(state.note.into());
                    let rows: Vec<BtRow> = state
                        .devices
                        .into_iter()
                        .map(|device| BtRow {
                            detail: if device.connected { "Connected \u{2013} tap to disconnect" } else if device.paired { "Paired \u{2013} tap to connect" } else { "Tap to pair and connect" }.into(),
                            name: if device.name.is_empty() { device.mac.clone() } else { device.name }.into(),
                            mac: device.mac.into(),
                            paired: device.paired,
                            connected: device.connected,
                        })
                        .collect();
                    ui.set_bt_devices(ModelRc::new(VecModel::from(rows)));
                    show_local_settings(&ui);
                });
            })
        });
    }
    ui.on_bt_refresh({
        let bluetooth = bluetooth.clone();
        move || drop(bluetooth.send(bluetooth::Request::Refresh))
    });
    ui.on_bt_power({
        let bluetooth = bluetooth.clone();
        move |on| drop(bluetooth.send(bluetooth::Request::Power(on)))
    });
    ui.on_bt_scan({
        let bluetooth = bluetooth.clone();
        move || drop(bluetooth.send(bluetooth::Request::Scan))
    });
    ui.on_bt_tap({
        let bluetooth = bluetooth.clone();
        move |mac| drop(bluetooth.send(bluetooth::Request::Tap(mac.to_string())))
    });
    ui.on_bt_forget(move |mac| drop(bluetooth.send(bluetooth::Request::Forget(mac.to_string()))));
    tuner_setup(&ui, config.clone(), commands.clone());
    ui.on_system_action({
        let weak = ui.as_weak();
        move |action| {
            let Some(ui) = weak.upgrade() else { return };
            let Some((_, name, _, doing, command)) = SYSTEM_ACTIONS.iter().copied().find(|entry| entry.0 == action.as_str()) else { return };
            ui.set_system_busy(true);
            ui.set_system_note(doing.into());
            let weak = weak.clone();
            std::thread::spawn(move || {
                let outcome = run_system_action(command);
                if let Err(error) = &outcome {
                    eprintln!("{name} failed: {error}");
                }
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_system_busy(false);
                    match outcome {
                        Ok(()) => {
                            ui.set_system_note("".into());
                            ui.set_confirm(0);
                        }
                        Err(error) => ui.set_system_note(format!("That didn\u{2019}t work: {error}").into()),
                    }
                });
            });
        }
    });
    ui.on_set_setting({
        let library = library.clone();
        let weak = ui.as_weak();
        move |key, value| {
            if local_setting(&key).is_some() {
                save_local_choice(&key, &value);
                if let Some(ui) = weak.upgrade() {
                    apply_local_settings(&ui);
                    show_local_settings(&ui);
                }
                return;
            }
            drop(library.send(LibraryRequest::SetSetting { key: key.to_string(), value: value.to_string() }))
        }
    });
    apply_local_settings(&ui);
    ui.set_spectrum(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.set_spectrum_peaks(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.on_open_picker({
        let library = library.clone();
        let weak = ui.as_weak();
        move |key| {
            if let Some((name, label, choices)) = local_setting(&key) {
                let Some(ui) = weak.upgrade() else { return };
                let current = local_choice(name);
                let options: Vec<Choice> = choices
                    .iter()
                    .enumerate()
                    .map(|(index, (value, label, detail))| Choice {
                        selected: index == current,
                        value: (*value).into(),
                        label: (*label).into(),
                        detail: (*detail).into(),
                    })
                    .collect();
                ui.set_picker_options(ModelRc::new(VecModel::from(options)));
                ui.set_picker_title(label.into());
                ui.set_picker_key(name.into());
                ui.set_picker_open(true);
                return;
            }
            drop(library.send(LibraryRequest::OpenPicker(key.to_string())))
        }
    });
    ui.on_load_lyrics({
        let library = library.clone();
        move |track| drop(library.send(LibraryRequest::LoadLyrics(track.to_string())))
    });

    let (browse, browse_inbox) = mpsc::channel::<library::Request>();
    ui.on_load_library({
        let browse = browse.clone();
        move || drop(browse.send(library::Request::Root))
    });
    ui.on_open_category({
        let browse = browse.clone();
        move |id| drop(browse.send(library::Request::Category(id.to_string())))
    });
    ui.on_open_tag({
        let browse = browse.clone();
        let weak = ui.as_weak();
        move |target| {
            let scroll = weak.upgrade().map_or(0.0, |ui| ui.get_lib_tags_scroll());
            drop(browse.send(library::Request::Tag { target: target.to_string(), scroll }))
        }
    });
    // The on-screen keyboard edits the words being searched for; each change searches again.
    ui.on_kb_edit({
        let (browse, weak) = (browse.clone(), ui.as_weak());
        move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let mut words = ui.get_search_text().to_string();
            match key.as_str() {
                "erase" => drop(words.pop()),
                "clear" => words.clear(),
                letter if words.chars().count() < 60 => words.push_str(letter),
                _ => {}
            }
            if !words.trim().is_empty() && words != ui.get_search_text().as_str() {
                ui.set_search_status("Searching…".into());
            }
            ui.set_search_text(words.as_str().into());
            drop(browse.send(library::Request::Search(words)))
        }
    });
    ui.on_folder_back({
        let browse = browse.clone();
        move || drop(browse.send(library::Request::FolderBack))
    });
    ui.on_lib_window({
        let browse = browse.clone();
        move |first, count| {
            drop(browse.send(library::Request::Window { first: first.max(0) as usize, count: count.max(0) as usize }))
        }
    });
    {
        let (config, weak) = (config.clone(), ui.as_weak());
        thread::spawn(move || library::worker(config, browse_inbox, weak));
    }

    // The jukebox: guests' phones add songs and vote through a small web page.
    let guests = Arc::new(jukebox::Shared::default());
    // On until it is switched off.
    guests.on.store(std::fs::read_to_string(local_setting_file(JUKEBOX_KEY)).map_or(true, |saved| saved.trim() != "off"), Ordering::Relaxed);
    show_jukebox(&ui, &guests);
    ui.on_set_jukebox({
        let (guests, weak) = (guests.clone(), ui.as_weak());
        move |on| {
            guests.on.store(on, Ordering::Relaxed);
            let file = local_setting_file(JUKEBOX_KEY);
            let written = file.parent().map(std::fs::create_dir_all).transpose().and_then(|_| std::fs::write(&file, if on { "on" } else { "off" }));
            if let Err(error) = written {
                eprintln!("jukebox choice not saved: {error}");
            }
            if let Some(ui) = weak.upgrade() {
                show_jukebox(&ui, &guests);
            }
        }
    });
    // Which of its three faces the meters card last showed.
    // Until one is chosen: the large needles over the left and right lamp strips.
    ui.set_vu_view(std::fs::read_to_string(local_setting_file(VU_VIEW)).ok().and_then(|saved| saved.trim().parse().ok()).filter(|view| (0..3).contains(view)).unwrap_or(1));
    ui.on_vu_view_changed(|view| save_local_choice(VU_VIEW, &view.to_string()));
    show_cards(&ui, &saved_cards());
    ui.on_card_toggle({
        let weak = ui.as_weak();
        move |card| {
            let mut cards = saved_cards();
            if let Some(entry) = cards.iter_mut().find(|(id, _)| *id == card) {
                entry.1 = !entry.1;
            }
            save_local_choice(CARDS_KEY, &cards_text(&cards));
            if let Some(ui) = weak.upgrade() {
                show_cards(&ui, &cards);
            }
        }
    });
    ui.on_card_move({
        let weak = ui.as_weak();
        move |card, way| {
            let mut cards = saved_cards();
            move_card(&mut cards, card, way);
            save_local_choice(CARDS_KEY, &cards_text(&cards));
            if let Some(ui) = weak.upgrade() {
                show_cards(&ui, &cards);
            }
        }
    });
    ui.on_reset_jukebox({
        let (guests, weak) = (guests.clone(), ui.as_weak());
        move || {
            // The server forgets the votes before it answers the next phone.
            guests.reset.store(true, Ordering::Relaxed);
            guests.added.store(0, Ordering::Relaxed);
            guests.votes.store(0, Ordering::Relaxed);
            // Emptied here too, in case the player restarts before a phone next asks.
            let _ = std::fs::write(local_setting_file(JUKEBOX_VOTES), "{}");
            if let Some(ui) = weak.upgrade() {
                ui.set_jukebox_stats("Jukebox reset".into());
            }
        }
    });
    {
        let (config, guests, weak) = (config.clone(), guests.clone(), ui.as_weak());
        thread::spawn(move || {
            let counted = guests.clone();
            jukebox::serve(config, guests, local_setting_file(JUKEBOX_VOTES), move || {
                let words = jukebox_stats(&counted);
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_jukebox_stats(words.into()));
            })
        });
    }

    let lyric_times: LyricTimes = Arc::default();
    let music: attractor::Shared = Arc::default();
    let attractor_on = Arc::new(AtomicBool::new(false));
    {
        let (config, weak, music, on) = (config.clone(), ui.as_weak(), music.clone(), attractor_on.clone());
        thread::spawn(move || attractor_worker(config, weak, music, on));
    }
    {
        let (config, weak, music) = (config.clone(), ui.as_weak(), music.clone());
        thread::spawn(move || meter_worker(config, weak, music));
    }
    {
        let config = config.clone();
        thread::spawn(move || endless::worker(config, || local_choice(ENDLESS_KEY) == 0));
    }
    {
        let (config, weak, times) = (config.clone(), ui.as_weak(), lyric_times.clone());
        let music = music.clone();
        thread::spawn(move || player_worker(config, inbox, weak, times, music));
    }
    {
        let (config, weak, times) = (config.clone(), ui.as_weak(), lyric_times.clone());
        thread::spawn(move || library_worker(config, library_inbox, weak, times));
    }
    {
        let (config, weak) = (config.clone(), ui.as_weak());
        thread::spawn(move || mosaic_worker(config, weak));
    }
    let _ = library.send(LibraryRequest::LoadHome);
    let _ = library.send(LibraryRequest::LoadSettings);

    if let Some(page) = std::env::var("FACEPLATE_PAGE").ok().and_then(|p| p.parse().ok()) {
        ui.set_page(page);
        if page == 4 {
            let _ = browse.send(library::Request::Root);
        }
    }
    development_hooks(&ui);

    // Screensaver: after a quiet spell, swap the interface for a dim card that
    // moves around, so the panel never shows one bright still image for hours.
    let idle_override: Option<u64> = std::env::var("FACEPLATE_IDLE_SECS").ok().and_then(|s| s.parse().ok());
    let idle_after = Arc::new(AtomicU64::new(idle_override.unwrap_or_else(saver_wait_secs)));
    ui.set_saver_on(saver_on());
    ui.set_saver_minutes(saver_minutes() as i32);
    let saver_changed = {
        let weak = ui.as_weak();
        let idle_after = idle_after.clone();
        move || {
            if idle_override.is_none() {
                idle_after.store(saver_wait_secs(), Ordering::Relaxed);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_saver_on(saver_on());
                ui.set_saver_minutes(saver_minutes() as i32);
                show_local_settings(&ui);
            }
        }
    };
    ui.on_saver_toggle({
        let saver_changed = saver_changed.clone();
        move || {
            save_local_choice(SAVER_ON_KEY, if saver_on() { "off" } else { "on" });
            saver_changed();
        }
    });
    ui.on_saver_step(move |way| {
        save_local_choice(SAVER_MINUTES_KEY, &step_minutes(saver_minutes(), way).to_string());
        saver_changed();
    });
    let last_touch = Arc::new(Mutex::new(Instant::now()));
    watch_touches(last_touch.clone());
    ui.on_woke({
        let last_touch = last_touch.clone();
        let attractor_on = attractor_on.clone();
        move || {
            attractor_on.store(false, Ordering::Relaxed);
            *last_touch.lock().unwrap() = Instant::now();
        }
    });
    let saver = std::rc::Rc::new(std::cell::RefCell::new(Saver::new()));
    ui.on_slept({
        let (weak, saver) = (ui.as_weak(), saver.clone());
        move || {
            if let Some(ui) = weak.upgrade() {
                saver.borrow_mut().begin(&ui);
                attractor_on.store(ui.get_saver_style() == 1, Ordering::Relaxed);
            }
        }
    });
    let idle_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        idle_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else { return };
            let idle_after = idle_after.load(Ordering::Relaxed);
            if idle_after > 0 && !ui.get_idle() && last_touch.lock().unwrap().elapsed().as_secs() >= idle_after {
                ui.set_idle(true);
            }
        });
    }
    let flip_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        flip_timer.start(slint::TimerMode::Repeated, FLIP_EVERY, move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_idle() && ui.get_saver_style() == 0 {
                saver.borrow_mut().flip(&ui);
            }
        });
    }

    ui.run()?;
    Ok(())
}

/// The moving parts of the screensaver that need random numbers: which cover
/// each mosaic tile shows, which one flips next, and the card's heading.
struct Saver {
    random: u64,
    /// Cover index on each tile, so a flip never brings in a cover already on screen.
    showing: Vec<usize>,
    flipped: Vec<Instant>,
    /// Flips still to come in this burst, and when the next burst may start.
    burst_left: usize,
    next_burst: Instant,
}

impl Saver {
    fn new() -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Saver { random: seed | 1, showing: Vec::new(), flipped: Vec::new(), burst_left: 0, next_burst: Instant::now() }
    }

    /// A random whole number below `limit` (xorshift; nothing here needs better).
    fn below(&mut self, limit: usize) -> usize {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random % limit.max(1) as u64) as usize
    }

    /// Called as the screensaver appears: a new field of covers and a new heading for the card.
    fn begin(&mut self, ui: &AppWindow) {
        let covers = ui.get_mosaic().row_count().max(1);
        let offset = self.below(covers);
        self.showing = (0..MOSAIC_TILES).map(|tile| (tile + offset) % covers).collect();
        self.flipped = vec![Instant::now(); MOSAIC_TILES];
        self.burst_left = 0;
        self.next_burst = Instant::now() + Duration::from_secs(8);
        ui.set_mosaic_offset(offset as i32);

        // Any heading that isn't close to straight across or straight up and down.
        let angle = (20 + self.below(50)) as f32 * std::f32::consts::PI / 180.0;
        ui.set_card_speed_x(CARD_SPEED * angle.cos());
        ui.set_card_speed_y(CARD_SPEED * angle.sin());
        // The starting point in each sweep also decides left/right and up/down.
        ui.set_card_phase_x(self.below(800) as f32);
        ui.set_card_phase_y(self.below(736) as f32);
    }

    /// Turn one resting tile over to a cover that isn't on screen.
    fn flip(&mut self, ui: &AppWindow) {
        let covers = ui.get_mosaic().row_count();
        if covers < 9 || self.showing.len() != MOSAIC_TILES {
            return;
        }
        if self.burst_left == 0 {
            if Instant::now() < self.next_burst {
                return;
            }
            self.burst_left = BURST_TILES.0 + self.below(BURST_TILES.1 - BURST_TILES.0 + 1);
        }
        self.burst_left -= 1;
        if self.burst_left == 0 {
            let pause = BURST_PAUSE_SECS.0 + self.below(BURST_PAUSE_SECS.1 - BURST_PAUSE_SECS.0 + 1);
            self.next_burst = Instant::now() + Duration::from_secs(pause as u64);
        }
        let resting: Vec<usize> = (0..MOSAIC_TILES).filter(|&tile| self.flipped[tile].elapsed() > FLIP_REST).collect();
        if resting.is_empty() {
            return;
        }
        let tile = resting[self.below(resting.len())];
        let spare: Vec<usize> = (0..covers).filter(|cover| !self.showing.contains(cover)).collect();
        let cover = if spare.is_empty() { self.below(covers) } else { spare[self.below(spare.len())] };
        self.showing[tile] = cover;
        self.flipped[tile] = Instant::now();
        ui.set_flip_tile(tile as i32);
        ui.set_flip_cover(cover as i32);
        ui.set_flip_turn(ui.get_flip_turn().wrapping_add(1));
    }
}

/// Draws the attractor screensaver while it is showing, and sleeps otherwise.
fn attractor_worker(config: Config, ui: Weak<AppWindow>, music: attractor::Shared, on: Arc<AtomicBool>) {
    let mut client = Client::new(config);
    let (width, height) = ATTRACTOR_SIZE;
    let mut field = attractor::Field::new(width, height);
    let mut track = String::new();
    let mut levels = attractor::Levels::default();
    loop {
        if !on.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(300));
            continue;
        }
        let started = Instant::now();
        let now = music.lock().unwrap().clone();
        if now.track != track {
            track = now.track.clone();
            levels = match client.loudness(&track) {
                Ok(values) => {
                    eprintln!("loudness curve for track {track}: {} readings", values.len());
                    attractor::Levels::new(values)
                }
                Err(error) => {
                    if !track.is_empty() {
                        eprintln!("no loudness curve for track {track}: {error}");
                    }
                    attractor::Levels::default()
                }
            };
        }
        // Paused or stopped: a small, dim, slow figure.
        let heard = if now.playing {
            levels.at(now.position_ms + now.at.elapsed().as_millis() as i64, now.duration_ms)
        } else {
            Some((0.08, 0.0))
        };
        let pixels = field.frame(attractor::shape_for(&track), heard, now.palette, ATTRACTOR_FRAME.as_secs_f32());
        let picture = Pixels::clone_from_slice(&pixels, width as u32, height as u32);
        if ui.upgrade_in_event_loop(move |ui| ui.set_attractor(Image::from_rgba8(picture))).is_err() {
            return;
        }
        thread::sleep(ATTRACTOR_FRAME.saturating_sub(started.elapsed()));
    }
}

/// How often the level meters' needles are moved, and how quickly a needle
/// settles on a new reading (a VU meter takes about a third of a second).
const METER_FRAME: Duration = Duration::from_millis(40);
const METER_SETTLE_SECS: f32 = 0.085;

/// Moves the needles of the level meters while they are on screen.
///
/// The player does not report the level of the sound it is making, so the
/// needles follow the loudness curve the server keeps for each track, read at
/// the playing position. That curve is a single channel: both needles show it.
///
/// When the sound goes out through the system's sound server its real level
/// can be measured (see `vu`), and then each needle shows its own channel.
const TUNER_PRESETS_KEY: &str = "tuner-presets";
const TUNER_LAST_KEY: &str = "tuner-last";
const TUNER_QUEUE_KEY: &str = "tuner-queue";
const TUNER_IDLE: &str = "Touch the dial or a preset to tune in";

struct TunerState {
    /// Stations found to have nothing to play.
    empty: std::collections::HashSet<String>,
    tuned: Option<&'static tuner::Station>,
    /// Six station ids; an empty one is a free key.
    presets: Vec<String>,
    december: bool,
    /// How much hiss the dial's resting place lets through: none when dialled right in.
    rest_hiss: f32,
    /// When the tuned station's programme runs out and a fresh one is due.
    ends: Option<Instant>,
    /// When a station was last found empty; they are given another chance after a while.
    emptied: Option<Instant>,
}

/// How long a station found empty stays off the dial before it is tried again.
const EMPTY_KEPT: Duration = Duration::from_secs(600);

/// Everything a turn of the dial needs to reach.
#[derive(Clone)]
struct TunerParts {
    state: Arc<Mutex<TunerState>>,
    /// The number of the latest tune asked for.
    latest: Arc<AtomicU64>,
    tunes: mpsc::Sender<tuner::Tune>,
    hiss: tuner_sound::Static,
    duck: tuner_sound::Duck,
    commands: mpsc::Sender<Command>,
}

/// Whether Holiday is on the air. FACEPLATE_MONTH stands in for the calendar in development.
fn is_december() -> bool {
    let month = std::env::var("FACEPLATE_MONTH").ok().unwrap_or_else(|| {
        std::process::Command::new("date").arg("+%m").output().map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string()).unwrap_or_default()
    });
    month.trim() == "12"
}

fn parse_presets(saved: &str) -> Vec<String> {
    let mut presets: Vec<String> = saved.lines().map(|line| line.trim().to_string()).take(6).collect();
    presets.resize(6, String::new());
    presets
}

/// What each preset key shows: 0 free, 1 holding a station, 2 holding the station the dial is on.
fn preset_marks(presets: &[String], tuned: Option<&str>) -> Vec<i32> {
    presets.iter().map(|preset| if preset.is_empty() { 0 } else if Some(preset.as_str()) == tuned { 2 } else { 1 }).collect()
}

fn show_presets(ui: &AppWindow, state: &TunerState) {
    ui.set_tuner_presets(ModelRc::new(VecModel::from(preset_marks(&state.presets, state.tuned.map(|station| station.id)))));
}

/// Whether what is playing is the station the tuner last started.
fn tuner_playing(ui: &AppWindow) -> bool {
    let queue = ui.get_tuner_queue();
    !queue.is_empty() && queue == ui.get_queue_id()
}

/// The dial is passing a frequency: light the lamps and mix the hiss, but start nothing.
fn tuner_preview(ui: &AppWindow, parts: &TunerParts, dial: f32) {
    let state = parts.state.lock().unwrap();
    let stations = tuner::on_air(state.december, &state.empty);
    // The bottom stop belongs to Holiday alone, so 88.1 cannot claim it.
    let near = if dial <= tuner::LOW_STOP + 0.05 {
        stations.iter().find(|station| station.seasonal).map(|station| (*station, 0.0))
    } else {
        tuner::nearest(dial, 0, &stations)
    };
    let (signal, hiss) = near.map_or((0, 1.0), |(_, offset)| (tuner::signal(offset), tuner_sound::detune(offset)));
    ui.set_tuner_signal(signal);
    parts.hiss.volume(ui.get_volume() as f32 / 100.0);
    parts.hiss.set(hiss);
    parts.hiss.moved();
    let ours = tuner_playing(ui) && near.map(|(station, _)| station.id) == state.tuned.map(|station| station.id);
    parts.duck.set(if ours { 1.0 - hiss } else { 0.0 });
}

/// The dial has come to rest. A station within `pull` MHz draws the pointer onto itself;
/// one a little further off plays through hiss; further still there is only hiss.
fn tuner_commit(ui: &AppWindow, parts: &TunerParts, dial: f32, direction: i32, pull: f32) {
    let mut state = parts.state.lock().unwrap();
    state.december = is_december();
    if state.emptied.is_some_and(|when| when.elapsed() > EMPTY_KEPT) {
        state.empty.clear();
        state.emptied = None;
    }
    let stations = tuner::on_air(state.december, &state.empty);
    let at_stop = dial <= tuner::LOW_STOP + 0.05;
    let near = if at_stop {
        stations.iter().find(|station| station.seasonal).map(|station| (*station, 0.0))
    } else {
        tuner::nearest(dial, direction, &stations)
    };
    // The dial rests on tenths.
    let rest = match near {
        Some((station, offset)) if offset <= pull.max(0.05) + 0.001 => station.mhz(),
        _ => ((dial * 10.0).round() / 10.0).clamp(tuner::LOW_STOP, 108.0),
    };
    let heard = near.map(|(station, _)| (station, (rest - station.mhz()).abs())).filter(|(_, offset)| *offset < 0.3 - 0.001);
    parts.hiss.volume(ui.get_volume() as f32 / 100.0);
    // A tap or a preset sends the pointer across the dial; what it passes over is heard.
    let crosses = pull > 1.0 && (rest - ui.get_tuner_dial()).abs() > 0.15;
    ui.set_tuner_dial(rest);
    let Some((station, offset)) = heard else {
        // Nothing here: a gap between stations, the off-season stop at the bottom, or an empty dial.
        parts.latest.fetch_add(1, Ordering::SeqCst);
        state.tuned = None;
        state.ends = None;
        show_presets(ui, &state);
        ui.set_tuner_loading(false);
        ui.set_tuner_signal(0);
        if stations.is_empty() {
            ui.set_tuner_idle("No stations available".into());
            parts.hiss.set(0.0);
        } else {
            ui.set_tuner_idle("Between stations".into());
            parts.hiss.set(0.3);
            if ui.get_playing() {
                let _ = parts.commands.send(Command::Pause);
            }
            ui.set_tuner_queue("".into());
            save_local_choice(TUNER_QUEUE_KEY, "");
        }
        parts.duck.set(1.0);
        return;
    };
    let hiss = tuner_sound::detune(offset);
    state.rest_hiss = hiss;
    ui.set_tuner_name(station.name.into());
    ui.set_tuner_signal(tuner::signal(offset));
    if tuner_playing(ui) && state.tuned.map(|tuned| tuned.id) == Some(station.id) {
        // Still on the station it was on: it never stopped.
        parts.hiss.set(hiss);
        parts.duck.set(1.0 - hiss);
        return;
    }
    state.tuned = Some(station);
    state.ends = None;
    show_presets(ui, &state);
    ui.set_tuner_queue("".into());
    ui.set_tuner_loading(true);
    ui.set_tuner_idle(TUNER_IDLE.into());
    parts.hiss.set(hiss.max(0.22));
    if crosses {
        parts.hiss.crossing(520);
    }
    parts.duck.set(0.0);
    let generation = parts.latest.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = parts.tunes.send(tuner::Tune { station, generation });
    save_local_choice(TUNER_LAST_KEY, station.id);
}

/// A button on the Bluetooth speaker was pressed.
fn speaker_button(ui: &AppWindow, parts: &TunerParts, button: buttons::Button) {
    use buttons::Button;
    let send = |command: Command| drop(parts.commands.send(command));
    let volume = |by: i32| {
        let volume = (ui.get_volume() + by).clamp(0, 100);
        ui.set_volume(volume);
        send(Command::Volume(volume));
    };
    match button {
        Button::VolumeUp => return volume(4),
        Button::VolumeDown => return volume(-4),
        _ => {}
    }
    // The tuner is in use while its tab is showing or one of its stations is on.
    if ui.get_page() == 6 || tuner_playing(ui) || ui.get_tuner_loading() {
        let direction = match button {
            Button::Next => 1,
            Button::Previous => -1,
            // A broadcast has no pause.
            _ => return,
        };
        let stations = {
            let state = parts.state.lock().unwrap();
            tuner::on_air(is_december(), &state.empty)
        };
        if let Some(station) = tuner::step(ui.get_tuner_dial(), direction, &stations) {
            tuner_commit(ui, parts, station.mhz(), direction, 99.0);
        }
        return;
    }
    match button {
        Button::Next => send(Command::Next),
        Button::Previous => send(Command::Previous),
        Button::PlayPause => send(Command::PlayPause),
        Button::Play if !ui.get_playing() => send(Command::PlayPause),
        Button::Pause if ui.get_playing() => send(Command::Pause),
        _ => {}
    }
}

/// If the station that is on has come to the end of its programme, start its next one.
fn tuner_renew(ui: &AppWindow, parts: &TunerParts) {
    let mut state = parts.state.lock().unwrap();
    let (Some(station), Some(ends)) = (state.tuned, state.ends) else { return };
    // Only while the station is actually playing: a player left paused stays paused.
    if Instant::now() < ends || !tuner_playing(ui) || !ui.get_playing() || ui.get_tuner_loading() {
        return;
    }
    state.ends = None;
    ui.set_tuner_loading(true);
    let generation = parts.latest.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = parts.tunes.send(tuner::Tune { station, generation });
}

/// A tune has finished, well or badly.
fn tuner_done(ui: &AppWindow, parts: &TunerParts, generation: u64, result: Result<(String, i64), tuner::Failure>) {
    if generation != parts.latest.load(Ordering::SeqCst) {
        // The dial moved on while this station was starting. If it moved to an empty
        // stretch, the station that has just come on is silenced; another station replaces it itself.
        if result.is_ok() && parts.state.lock().unwrap().tuned.is_none() {
            let _ = parts.commands.send(Command::Pause);
        }
        return;
    }
    let said = match result {
        Ok((queue, left_ms)) => {
            save_local_choice(TUNER_QUEUE_KEY, &queue);
            ui.set_tuner_queue(queue.into());
            let mut state = parts.state.lock().unwrap();
            state.ends = Some(Instant::now() + Duration::from_millis(left_ms.max(0) as u64));
            let hiss = state.rest_hiss;
            parts.hiss.set(hiss);
            parts.duck.set(1.0 - hiss);
            return;
        }
        Err(tuner::Failure::Stale) => return,
        Err(tuner::Failure::Empty) => {
            let mut state = parts.state.lock().unwrap();
            if let Some(station) = state.tuned.take() {
                state.empty.insert(station.id.to_string());
                state.emptied = Some(Instant::now());
            }
            show_presets(ui, &state);
            "Nothing in the library for this station".to_string()
        }
        Err(tuner::Failure::Other(error)) => {
            eprintln!("tuning failed: {error}");
            let mut state = parts.state.lock().unwrap();
            state.tuned = None;
            show_presets(ui, &state);
            "Couldn\u{2019}t tune in. Try again.".to_string()
        }
    };
    // Whatever was playing before carries on.
    ui.set_tuner_loading(false);
    ui.set_tuner_signal(0);
    ui.set_tuner_idle(said.into());
    parts.hiss.set(0.0);
    parts.duck.set(1.0);
}

fn tuner_setup(ui: &AppWindow, config: Config, commands: mpsc::Sender<Command>) {
    let presets = parse_presets(&std::fs::read_to_string(local_setting_file(TUNER_PRESETS_KEY)).unwrap_or_default());
    let december = is_december();
    let last = std::fs::read_to_string(local_setting_file(TUNER_LAST_KEY)).ok().and_then(|id| tuner::find(id.trim()));
    let resting = last.filter(|station| december || !station.seasonal).or_else(|| tuner::STATIONS.iter().find(|station| !station.seasonal));
    if let Some(station) = resting {
        ui.set_tuner_dial(station.mhz());
        ui.set_tuner_name(station.name.into());
    }
    ui.set_tuner_idle(TUNER_IDLE.into());
    // A station still playing from before a restart is still tuned in.
    ui.set_tuner_queue(std::fs::read_to_string(local_setting_file(TUNER_QUEUE_KEY)).unwrap_or_default().trim().into());

    let (tunes, inbox) = mpsc::channel::<tuner::Tune>();
    let parts = TunerParts {
        state: Arc::new(Mutex::new(TunerState {
            empty: Default::default(),
            tuned: resting,
            presets,
            december,
            rest_hiss: 0.0,
            // A station still on from before a restart has its programme's end worked out again.
            ends: resting
                .and_then(|station| tuner::programme_left(&local_setting_file("tuner"), station))
                .map(|left| Instant::now() + Duration::from_millis(left.max(0) as u64)),
            emptied: None,
        })),
        latest: Arc::new(AtomicU64::new(0)),
        tunes,
        hiss: tuner_sound::Static::start(),
        duck: tuner_sound::Duck::start(),
        commands,
    };
    parts.duck.set(1.0);
    show_presets(ui, &parts.state.lock().unwrap());
    {
        let (weak, parts) = (ui.as_weak(), parts.clone());
        let folder = local_setting_file("tuner");
        let latest = parts.latest.clone();
        thread::spawn(move || {
            tuner::worker(config, &folder, inbox, latest, move |generation, result| {
                let parts = parts.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| tuner_done(&ui, &parts, generation, result));
            })
        });
    }
    // A station left on runs out of programme after half a day or so; a fresh one follows on.
    {
        let (weak, parts) = (ui.as_weak(), parts.clone());
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(5));
            let parts = parts.clone();
            if weak.upgrade_in_event_loop(move |ui| tuner_renew(&ui, &parts)).is_err() {
                return;
            }
        });
    }
    // Something else has started playing over the station, or a tune never took:
    // the static and the turned-down music are put right.
    ui.on_tuner_taken({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_tuner_queue().is_empty() && !tuner_playing(&ui) && !ui.get_tuner_loading() {
                parts.hiss.set(0.0);
                parts.duck.set(1.0);
                parts.state.lock().unwrap().ends = None;
            }
        }
    });
    // The buttons on a Bluetooth speaker. While the tuner is in use, skipping is tuning.
    {
        let (weak, parts) = (ui.as_weak(), parts.clone());
        thread::spawn(move || {
            buttons::watch(move |button| {
                let parts = parts.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| speaker_button(&ui, &parts, button));
            })
        });
    }
    ui.on_tuner_preview({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move |dial| {
            if let Some(ui) = weak.upgrade() {
                tuner_preview(&ui, &parts, dial);
            }
        }
    });
    ui.on_tuner_commit({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move |dial, direction, pull| {
            if let Some(ui) = weak.upgrade() {
                tuner_commit(&ui, &parts, dial, direction, pull);
            }
        }
    });
    ui.on_tuner_leave({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move || {
            // The hiss of an empty stretch of dial stays behind on the tuner.
            if weak.upgrade().is_some_and(|ui| !ui.get_tuner_loading() && !tuner_playing(&ui)) {
                parts.hiss.set(0.0);
            }
        }
    });
    ui.on_tuner_preset_tap({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move |slot| {
            let Some(ui) = weak.upgrade() else { return };
            let saved = parts.state.lock().unwrap().presets.get(slot as usize).cloned().unwrap_or_default();
            if saved.is_empty() {
                ui.set_tuner_note(format!("Hold P{} to store this station", slot + 1).into());
                return;
            }
            // Off the air: found empty, or Holiday outside December.
            let known = {
                let state = parts.state.lock().unwrap();
                !tuner::on_air(is_december(), &state.empty).iter().any(|station| station.id == saved)
            };
            match tuner::find(&saved).filter(|_| !known) {
                Some(station) => tuner_commit(&ui, &parts, station.mhz(), 0, 99.0),
                None => ui.set_tuner_note(format!("P{}\u{2019}s station isn\u{2019}t available", slot + 1).into()),
            }
        }
    });
    ui.on_tuner_preset_hold({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move |slot| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = parts.state.lock().unwrap();
            let (Some(station), true) = (state.tuned, tuner_playing(&ui) || ui.get_tuner_loading()) else {
                ui.set_tuner_note("Tune in to a station first".into());
                return;
            };
            if let Some(key) = state.presets.get_mut(slot as usize) {
                *key = station.id.to_string();
            }
            save_local_choice(TUNER_PRESETS_KEY, &state.presets.join("\n"));
            show_presets(&ui, &state);
            ui.set_tuner_note(format!("P{} stored \u{00B7} {}", slot + 1, station.frequency()).into());
        }
    });
}

const STATIONS_KEY: &str = "stations";

/// The saved stations, one to a line: the song's id, its artist's id, its title and its artist, tab-separated.
fn parse_stations(saved: &str) -> Vec<[String; 4]> {
    saved
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            (parts.len() == 4 && !parts[0].is_empty()).then(|| [parts[0].to_string(), parts[1].to_string(), parts[2].to_string(), parts[3].to_string()])
        })
        .collect()
}

fn stations_text(stations: &[[String; 4]]) -> String {
    // A tab or line break inside a name would break the file's shape.
    stations.iter().map(|station| station.iter().map(|part| part.replace(['\t', '\n'], " ")).collect::<Vec<_>>().join("\t")).collect::<Vec<_>>().join("\n")
}

fn saved_stations() -> Vec<[String; 4]> {
    parse_stations(&std::fs::read_to_string(local_setting_file(STATIONS_KEY)).unwrap_or_default())
}

fn show_saved_stations(ui: &AppWindow) {
    let rows: Vec<SavedStation> = saved_stations()
        .into_iter()
        .map(|[key, artist_key, title, artist]| SavedStation { key: key.into(), artist_key: artist_key.into(), title: title.into(), artist: artist.into() })
        .collect();
    ui.set_saved_stations(ModelRc::new(VecModel::from(rows)));
}

/// A whole number with commas between the thousands.
fn grouped(number: i64) -> String {
    let digits = number.abs().to_string();
    let mut out = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if number < 0 { format!("-{out}") } else { out }
}

/// How far this machine's clock is from UTC, in seconds, as `date` reports it ("-0500").
fn clock_offset() -> i64 {
    let printed = std::process::Command::new("date").arg("+%z").output().map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string()).unwrap_or_default();
    parse_offset(&printed)
}

fn parse_offset(printed: &str) -> i64 {
    let digits = printed.trim_start_matches(['+', '-']);
    if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return 0;
    }
    let seconds = digits[..2].parse::<i64>().unwrap_or(0) * 3_600 + digits[2..].parse::<i64>().unwrap_or(0) * 60;
    if printed.starts_with('-') { -seconds } else { seconds }
}

/// The start of today by the local clock, in seconds since 1970.
fn midnight(now: i64, offset: i64) -> i64 {
    now - (now + offset).rem_euclid(86_400)
}

/// How long ago a moment was, in the largest unit that fits.
fn ago(then: i64, now: i64) -> String {
    let seconds = (now - then).max(0);
    let count = |number: i64, unit: &str| format!("{number} {unit}{} ago", if number == 1 { "" } else { "s" });
    match seconds {
        0..=89 => "Just now".into(),
        90..=5_399 => count((seconds + 30) / 60, "minute"),
        5_400..=84_599 => count((seconds + 1_800) / 3_600, "hour"),
        84_600..=5_183_999 => count((seconds + 43_200) / 86_400, "day"),
        5_184_000..=63_071_999 => count((seconds + 1_314_900) / 2_629_800, "month"),
        _ => count((seconds + 15_778_800) / 31_557_600, "year"),
    }
}

/// What the server knows about one track, as the rows of the stats card.
fn track_stat_rows(track: &serde_json::Value, now: i64) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut row = |label: &str, value: String| rows.push((label.to_string(), value));
    let plays = track["viewCount"].as_i64().unwrap_or(0);
    row("Plays", if plays == 0 { "First time through".into() } else { grouped(plays) });
    if let Some(when) = track["lastViewedAt"].as_i64() {
        row("Last played", ago(when, now));
    }
    if let Some(skips) = track["skipCount"].as_i64().filter(|skips| *skips > 0) {
        row("Skipped", if skips == 1 { "Once".into() } else { format!("{} times", grouped(skips)) });
    }
    if let Some(when) = track["addedAt"].as_i64() {
        row("Added", ago(when, now));
    }
    let number = |value: &serde_json::Value| value.as_f64().or_else(|| value.as_str().and_then(|text| text.parse().ok()));
    let stream = track["Media"][0]["Part"][0]["Stream"].as_array().and_then(|streams| streams.iter().find(|stream| stream["streamType"].as_i64() == Some(2)));
    if let Some(stream) = stream {
        let mut format: Vec<String> = Vec::new();
        if let Some(codec) = stream["codec"].as_str() {
            format.push(codec.to_uppercase());
        }
        match (stream["bitDepth"].as_i64(), stream["samplingRate"].as_f64()) {
            (Some(bits), Some(rate)) => format.push(format!("{bits}-bit / {} kHz", rate / 1000.0)),
            (None, Some(rate)) => format.push(format!("{} kHz", rate / 1000.0)),
            _ => {}
        }
        if let Some(rate) = stream["bitrate"].as_i64() {
            format.push(format!("{} kbps", grouped(rate)));
        }
        if !format.is_empty() {
            row("Format", format.join(" \u{00B7} "));
        }
        if let Some(loudness) = number(&stream["loudness"]) {
            row("Loudness", format!("{loudness:.1} LUFS"));
        }
        if let Some(range) = number(&stream["lra"]) {
            row("Loudness range", format!("{range:.1} LU"));
        }
        if let Some(gain) = number(&stream["gain"]) {
            row("Leveling gain", format!("{gain:+.1} dB"));
        }
    }
    rows
}

/// Plexamp's equalizer has ten bands, an octave apart from 31 Hz to 16 kHz.
const EQ_BANDS: usize = 10;
/// How far a fader travels either side of level, in decibels.
const EQ_RANGE: f32 = 12.0;

/// Columns in the response display, spread evenly by pitch from 20 Hz to 20 kHz.
const EQ_CURVE_POINTS: usize = 81;

/// The overall response the ten faders add up to, in decibels at each column of
/// the display. Each band is taken as a bell an octave and a bit wide, which is how
/// such equalizers are usually built; Plexamp does not say what its own filters are.
fn eq_response(levels: &[f32]) -> Vec<f32> {
    const RATE: f64 = 48_000.0;
    const Q: f64 = 1.4;
    (0..EQ_CURVE_POINTS)
        .map(|point| {
            let hertz = 20.0 * 1000f64.powf(point as f64 / (EQ_CURVE_POINTS - 1) as f64);
            let at = std::f64::consts::TAU * hertz / RATE;
            let total: f64 = levels
                .iter()
                .enumerate()
                .filter(|(_, level)| **level != 0.0)
                .map(|(band, level)| {
                    let centre = std::f64::consts::TAU * 31.25 * 2f64.powi(band as i32) / RATE;
                    let (a, alpha, cosine) = (10f64.powf(*level as f64 / 40.0), centre.sin() / (2.0 * Q), centre.cos());
                    // How much a filter with these three coefficients passes at this pitch, squared.
                    let power = |c0: f64, c1: f64, c2: f64| c0 * c0 + c1 * c1 + c2 * c2 + 2.0 * (c0 * c1 + c1 * c2) * at.cos() + 2.0 * c0 * c2 * (2.0 * at).cos();
                    10.0 * (power(1.0 + alpha * a, -2.0 * cosine, 1.0 - alpha * a) / power(1.0 + alpha / a, -2.0 * cosine, 1.0 - alpha / a)).log10()
                })
                .sum();
            total as f32
        })
        .collect()
}

/// Ready-made equalizer settings: a name and the ten levels in decibels, bass
/// first. Nothing past 7.5 dB, which leaves the faders some travel either way.
const EQ_PRESETS: &[(&str, [f32; EQ_BANDS])] = &[
    ("Flat", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Signature", [2.5, 7.0, 4.0, 1.5, -1.5, -3.0, 0.5, 5.5, 6.0, 2.5]),
    ("Rock", [6.0, 5.0, 3.5, 1.0, -1.5, -2.0, 1.0, 4.0, 6.0, 7.0]),
    ("Pop", [-1.5, 1.0, 4.0, 6.0, 5.0, 2.0, 0.0, 1.5, 3.0, 3.5]),
    ("Jazz", [4.5, 3.5, 1.5, 2.5, -1.5, -1.5, 0.0, 2.0, 3.5, 4.5]),
    ("Classical", [4.5, 3.5, 2.0, 0.0, 0.0, 0.0, -1.0, 1.5, 3.5, 5.0]),
    ("Acoustic", [4.5, 4.5, 3.0, 1.5, 1.5, 1.5, 3.0, 4.5, 3.5, 2.0]),
    ("Electronic", [7.0, 6.0, 2.0, 0.0, -3.0, 1.5, 0.0, 2.0, 6.0, 7.0]),
    ("Vocal", [-4.5, -3.0, -1.5, 1.5, 4.5, 6.0, 6.0, 4.5, 1.5, 0.0]),
    ("Spoken Word", [-6.0, -4.5, -1.5, 1.5, 4.5, 6.0, 5.0, 3.0, 0.0, -3.0]),
    ("Bass Boost", [7.5, 6.5, 5.0, 2.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble Boost", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.5, 5.0, 6.5, 7.5]),
    ("Loudness", [7.5, 5.5, 3.0, 0.0, -1.5, -1.5, 0.0, 3.0, 5.5, 7.0]),
];
/// The setting a new player starts with: the project's own.
const EQ_FIRST: usize = 1;
/// Kept once the starting setting has been dealt with, so it is only ever offered once.
const EQ_STARTED: &str = "eq-started";
/// How loud a new player starts, out of 100. Plexamp's own start is full volume.
const FIRST_VOLUME: i32 = 45;

/// What a player seen for the first time should have its faders set to: the
/// starting setting, but only where nobody has touched them yet.
fn eq_to_start(levels: &[f32], started: bool) -> Option<[f32; EQ_BANDS]> {
    (!started && levels.iter().all(|level| *level == 0.0)).then_some(EQ_PRESETS[EQ_FIRST].1)
}

/// Which ready-made setting the faders match, or -1 when they have been set by hand.
fn eq_preset(levels: &[f32]) -> i32 {
    EQ_PRESETS
        .iter()
        .position(|(_, preset)| levels.len() == EQ_BANDS && preset.iter().zip(levels).all(|(a, b)| (a - b).abs() < 0.06))
        .map_or(-1, |found| found as i32)
}

enum EqRequest {
    Load,
    Levels(Vec<f32>),
    On(bool),
}

/// The ten levels as Plexamp takes them: decibels to one decimal place, within the faders' travel.
fn eq_text(levels: &[f32]) -> String {
    // Rounded first, and zero added, so a hair below level is "0.0" and not "-0.0".
    levels.iter().map(|level| format!("{:.1}", (level.clamp(-EQ_RANGE, EQ_RANGE) * 10.0).round() / 10.0 + 0.0)).collect::<Vec<_>>().join(",")
}

/// The levels Plexamp reports, as ten fader positions.
fn eq_levels(settings: &serde_json::Value) -> Vec<f32> {
    let mut levels: Vec<f32> = settings["equalizerValues"]
        .as_array()
        .map(|values| values.iter().map(|value| (value.as_f64().unwrap_or(0.0) as f32).clamp(-EQ_RANGE, EQ_RANGE)).collect())
        .unwrap_or_default();
    levels.resize(EQ_BANDS, 0.0);
    levels
}

/// Reads the equalizer from Plexamp and writes the faders back to it. A dragged
/// fader reports many positions a second; only the latest is sent, a few times a second.
fn equalizer_worker(config: Config, requests: Receiver<EqRequest>, ui: Weak<AppWindow>) {
    let mut client = Client::new(config);
    loop {
        // Until a new player has been given its starting settings, keep looking for
        // it: before the sign-in Plexamp is not there to answer.
        let mut request = if local_setting_file(EQ_STARTED).exists() {
            match requests.recv() {
                Ok(request) => request,
                Err(_) => break,
            }
        } else {
            match requests.recv_timeout(Duration::from_secs(15)) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) if client.settings().is_ok() => EqRequest::Load,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        // Of a run of fader positions, only the last matters.
        while matches!(request, EqRequest::Levels(_)) {
            match requests.try_recv() {
                Ok(next) if matches!(next, EqRequest::Levels(_)) => request = next,
                Ok(next) => {
                    apply_equalizer(&mut client, request, &ui);
                    request = next;
                }
                Err(_) => break,
            }
        }
        apply_equalizer(&mut client, request, &ui);
        thread::sleep(Duration::from_millis(120));
    }
}

fn apply_equalizer(client: &mut Client, request: EqRequest, ui: &Weak<AppWindow>) {
    let outcome = match request {
        EqRequest::Levels(levels) => client.set_setting("equalizerValues", &eq_text(&levels)),
        EqRequest::On(on) => client.set_setting("equalizer", if on { "true" } else { "false" }),
        EqRequest::Load => client.settings().map(|settings| {
            let (mut levels, mut on) = (eq_levels(&settings), settings["equalizer"].as_bool().unwrap_or(false));
            // A player seen for the first time gets the starting setting on its faders,
            // the equalizer switched on and a moderate volume, unless the faders have
            // been moved already.
            let started = local_setting_file(EQ_STARTED);
            if let Some(first) = eq_to_start(&levels, started.exists()) {
                if client.set_setting("equalizerValues", &eq_text(&first)).is_ok() {
                    levels = first.to_vec();
                    on = on || client.set_setting("equalizer", "true").is_ok();
                    let _ = client.playback("setParameters", &[("volume", FIRST_VOLUME.to_string())]);
                }
            }
            let _ = write_whole(&started, "1");
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_eq_curve(ModelRc::new(VecModel::from(eq_response(&levels))));
                ui.set_eq_preset(eq_preset(&levels));
                ui.set_eq_values(ModelRc::new(VecModel::from(levels)));
                ui.set_eq_on(on);
                ui.set_eq_ready(true);
            });
        }),
    };
    if let Err(error) = outcome {
        eprintln!("equalizer: {error}");
    }
}

/// The lamp behind the photographed meter faces. It swells and sinks over
/// seven to ten seconds, usually with one brief flutter, and between swells
/// changes to another of three lamp pictures, so no two cycles look the same.
struct Backlight {
    random: u32,
    /// Which pair of pictures (0 balanced, 1 cyan-weighted, 2 red-weighted) is lit.
    profile: i32,
    /// The picture being faded in between cycles, and how far along that is (seconds).
    next: i32,
    bridging: Option<f32>,
    /// This cycle: seconds in, its length, and the flutter's (centre, strength) if it has one.
    at: f32,
    length: f32,
    flutter: Option<(f32, f32)>,
}

const BACKLIGHT_BRIDGE_SECS: f32 = 0.3;

impl Backlight {
    fn new(seed: u32) -> Self {
        let mut lamp = Backlight { random: seed, profile: 0, next: 0, bridging: None, at: 0.0, length: 8.0, flutter: None };
        lamp.plan();
        lamp
    }

    /// A number from 0 up to (not including) 1.
    fn roll(&mut self) -> f32 {
        self.random = self.random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.random >> 8) as f32 / (1u32 << 24) as f32
    }

    fn plan(&mut self) {
        self.at = 0.0;
        self.length = 7.0 + 3.0 * self.roll();
        let (chance, place, strength) = (self.roll(), self.roll(), self.roll());
        self.flutter = (chance < 0.7).then(|| ((0.35 + 0.3 * place) * self.length, 0.8 + 0.2 * strength));
    }

    fn step(&mut self, seconds: f32) {
        if let Some(along) = &mut self.bridging {
            *along += seconds;
            if *along >= BACKLIGHT_BRIDGE_SECS {
                self.profile = self.next;
                self.bridging = None;
                self.plan();
            }
            return;
        }
        self.at += seconds;
        if self.at >= self.length {
            // One of the other two pictures, faded in while the lamp is at its lowest.
            self.next = (self.profile + 1 + (self.roll() * 2.0) as i32) % 3;
            self.bridging = Some(0.0);
        }
    }

    /// How strongly the brighter picture shows over the dimmer one, 0 to 1.
    fn glow(&self) -> f32 {
        if self.bridging.is_some() {
            return 0.0;
        }
        let turn = std::f32::consts::TAU * self.at / self.length;
        let mut glow = 0.5 - 0.45 * turn.cos() - 0.05 * (3.0 * turn).cos();
        if let Some((centre, strength)) = self.flutter {
            // A dip, a small rebound and a lesser dip, each a raised-cosine bump.
            let bump = |middle: f32, half: f32| {
                let away = (self.at - middle).abs();
                if away < half { (1.0 + (std::f32::consts::PI * away / half).cos()) / 2.0 } else { 0.0 }
            };
            glow += strength * (-0.86 * bump(centre, 0.14) + 0.09 * bump(centre + 0.2, 0.12) - 0.26 * bump(centre + 1.0 / 3.0, 0.10));
        }
        glow.clamp(0.0, 1.0)
    }

    /// (picture, glow, picture fading in, how far in it is)
    fn shown(&self) -> (i32, f32, i32, f32) {
        let along = self.bridging.map_or(0.0, |along| (along / BACKLIGHT_BRIDGE_SECS).clamp(0.0, 1.0));
        // Eased, so the change of picture has no visible start or stop.
        (self.profile, self.glow(), self.next, along * along * (3.0 - 2.0 * along))
    }
}

fn meter_worker(config: Config, ui: Weak<AppWindow>, music: attractor::Shared) {
    let mut client = Client::new(config);
    let showing = Arc::new(AtomicBool::new(false));
    let live: vu::Shared = Arc::default();
    {
        let (live, showing) = (live.clone(), showing.clone());
        thread::spawn(move || vu::worker(live, showing));
    }
    let mut track = String::new();
    let mut levels = attractor::Levels::default();
    // (needle, the wander of its own that sets it apart from the other)
    let mut needles = [(0.0f32, 0.0f32); 2];
    // (the highest each needle has lately reached, frames left before it starts to fall)
    let mut needle_peaks = [(0.0f32, 0u8); 2];
    let mut bars = [0.0f32; vu::BARS];
    // (the highest each bar has lately reached, frames left before it starts to fall)
    let mut peaks = [(0.0f32, 0u8); vu::BARS];
    let mut dice: u32 = 0x2270_2245;
    let started = Instant::now();
    let mut lamp = Backlight::new(0x51ED_270B);
    let mut frame: u32 = 0;
    loop {
        let on = showing.load(Ordering::Relaxed);
        frame = frame.wrapping_add(1);
        // The lamp behind the meter faces wavers a little; every other frame is often enough.
        if on {
            lamp.step(METER_FRAME.as_secs_f32());
        }
        let lit = (on && frame % 2 == 0).then(|| lamp.shown());
        let now = music.lock().unwrap().clone();
        if on && now.track != track {
            track = now.track.clone();
            levels = client.loudness(&track).map(attractor::Levels::new).unwrap_or_default();
        }
        let heard = levels.at(now.position_ms + now.at.elapsed().as_millis() as i64, now.duration_ms);
        let reading = match heard {
            _ if !now.playing => 0.0,
            Some((level, punch)) => 0.08 + 0.56 * level + 0.40 * punch,
            // A track the server has not measured: the needle idles rather than lying flat.
            None => {
                let t = started.elapsed().as_secs_f32();
                0.36 + 0.05 * (t * 1.3).sin() + 0.03 * (t * 3.7).sin()
            }
        };
        // The curve is one channel. So the pair does not move as one, each
        // needle wanders a little either side of it, more when the music is loud.
        let moving = now.playing && reading > 0.0;
        // The sound itself, when it has been heard in the last second.
        let real = Some(*live.lock().unwrap()).filter(|level| on && level.heard.is_some_and(|when| when.elapsed() < Duration::from_secs(1)));
        for (side, (needle, wander)) in needles.iter_mut().enumerate() {
            dice = dice.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let roll = (dice >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
            *wander += (roll - *wander) * 0.12;
            let own = match real {
                Some(level) => vu::needle(if side == 0 { level.left } else { level.right }),
                None if moving => reading + *wander * (0.05 + 0.12 * reading),
                None => reading,
            };
            *needle += (own.clamp(0.0, 1.0) - *needle) * (1.0 - (-METER_FRAME.as_secs_f32() / METER_SETTLE_SECS).exp());
            // The row of lamps under a needle keeps its highest lamp lit for a moment, then lets it fall.
            let (peak, hold) = &mut needle_peaks[side];
            if *needle >= *peak {
                (*peak, *hold) = (*needle, 18);
            } else if *hold > 0 {
                *hold -= 1;
            } else {
                *peak = (*peak - 0.02).max(0.0);
            }
        }
        // The frequency bars jump up and sink back, as such displays do.
        for (bar, shown) in bars.iter_mut().enumerate() {
            let target = real.map_or(0.0, |level| level.bars[bar]);
            *shown += (target - *shown) * if target > *shown { 0.7 } else { 0.22 };
            // The peak hangs for half a second, then drops at a steady rate.
            let (peak, hold) = &mut peaks[bar];
            if *shown >= *peak {
                (*peak, *hold) = (*shown, 12);
            } else if *hold > 0 {
                *hold -= 1;
            } else {
                *peak = (*peak - 0.025).max(0.0);
            }
        }
        let tops = peaks.map(|(peak, _)| peak);
        let (showing, left, right, heard) = (showing.clone(), needles[0].0, needles[1].0, real.is_some());
        let (left_peak, right_peak) = (needle_peaks[0].0, needle_peaks[1].0);
        let sent = ui.upgrade_in_event_loop(move |ui| {
            // Only the large cover has the bars.
            if (ui.get_art_full() || ui.get_vu_open()) && (heard || ui.get_spectrum_live()) {
                let (model, held) = (ui.get_spectrum(), ui.get_spectrum_peaks());
                for (bar, shown) in bars.iter().enumerate() {
                    model.set_row_data(bar, *shown);
                    held.set_row_data(bar, tops[bar]);
                }
            }
            ui.set_spectrum_live(heard);
            // The large cover shows the meters in every theme.
            let visible = (ui.get_page() == 6 || ui.get_page() == 0 && (ui.global::<Theme>().get_meters() || ui.get_art_full() || ui.get_vu_open())) && !ui.get_idle();
            showing.store(visible, Ordering::Relaxed);
            if visible {
                ui.set_vu_left(left);
                ui.set_vu_right(right);
                ui.set_vu_left_peak(left_peak);
                ui.set_vu_right_peak(right_peak);
                if let Some((profile, glow, next, bridge)) = lit {
                    let lamp = ui.global::<Lamp>();
                    lamp.set_profile(profile);
                    lamp.set_glow(glow);
                    lamp.set_next(next);
                    lamp.set_bridge(bridge);
                }
            }
        });
        if sent.is_err() {
            return;
        }
        // Off screen, only look now and then to see whether the meters are back.
        thread::sleep(if on { METER_FRAME } else { Duration::from_millis(300) });
    }
}

/// The count shown beside the jukebox's title.
fn jukebox_stats(guests: &jukebox::Shared) -> String {
    let (added, votes) = (guests.added.load(Ordering::Relaxed), guests.votes.load(Ordering::Relaxed));
    format!("{added} song{} added  ·  {votes} vote{}", if added == 1 { "" } else { "s" }, if votes == 1 { "" } else { "s" })
}

/// Where the jukebox's on/off choice is kept, beside this app's other settings.
const JUKEBOX_KEY: &str = "jukebox";
/// Where guests' votes are kept between restarts.
const JUKEBOX_VOTES: &str = "jukebox-votes";

/// Show whether the jukebox is on, and the address and code guests use.
fn show_jukebox(ui: &AppWindow, guests: &jukebox::Shared) {
    let on = guests.on.load(Ordering::Relaxed);
    let address = jukebox::address().unwrap_or_default();
    ui.set_jukebox_on(on);
    match jukebox::qr(&address).filter(|_| on && !address.is_empty()) {
        Some((pixels, width, height)) => {
            ui.set_jukebox_code(Image::from_rgba8(Pixels::clone_from_slice(&pixels, width, height)));
            ui.set_jukebox_has_code(true);
        }
        None => ui.set_jukebox_has_code(false),
    }
    ui.set_jukebox_url(address.into());
}

fn local_setting(key: &str) -> Option<LocalSetting> {
    LOCAL_SETTINGS.iter().copied().find(|(name, _, _)| *name == key)
}

fn local_setting_file(key: &str) -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home).join(".config/faceplate").join(key)
}

/// Which choice is in force for one of this app's own settings: its place in the list.
fn local_choice(key: &str) -> usize {
    let saved = std::fs::read_to_string(local_setting_file(key)).unwrap_or_default();
    local_setting(key)
        .and_then(|(_, _, choices)| choices.iter().position(|(value, _, _)| *value == saved.trim()))
        // Until one is chosen: the first on the list, except that the screensaver starts as
        // Flying Tapesters and the theme as Blue Dial Real.
        .unwrap_or(match key {
            SAVER_KEY => 2,
            THEME_KEY => 7,
            _ => 0,
        })
}

/// Write a whole file so that a power cut leaves either the old one or the new
/// one, never half of it: written beside itself, then moved into place.
fn write_whole(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut beside = file.as_os_str().to_owned();
    beside.push(".new");
    std::fs::write(&beside, text)?;
    std::fs::rename(&beside, file)
}

fn save_local_choice(key: &str, value: &str) {
    if let Err(error) = write_whole(&local_setting_file(key), value) {
        eprintln!("{key} choice not saved: {error}");
    }
}

/// The cards beside Now Playing, in the order chosen, each on or off. Read from a
/// line such as "2:on,1:off,3:on"; anything missing or unreadable falls back to
/// the usual order with every card on.
fn parse_cards(saved: &str) -> Vec<(i32, bool)> {
    let mut cards: Vec<(i32, bool)> = Vec::new();
    for part in saved.trim().split(',') {
        let Some((id, state)) = part.split_once(':') else { continue };
        let Ok(id) = id.trim().parse::<i32>() else { continue };
        if CARDS.iter().any(|card| card.0 == id) && !cards.iter().any(|card| card.0 == id) {
            cards.push((id, state.trim() != "off"));
        }
    }
    for (id, ..) in CARDS {
        if !cards.iter().any(|card| card.0 == *id) {
            cards.push((*id, true));
        }
    }
    cards
}

fn cards_text(cards: &[(i32, bool)]) -> String {
    cards.iter().map(|(id, on)| format!("{id}:{}", if *on { "on" } else { "off" })).collect::<Vec<_>>().join(",")
}

fn saved_cards() -> Vec<(i32, bool)> {
    parse_cards(&std::fs::read_to_string(local_setting_file(CARDS_KEY)).unwrap_or_default())
}

/// Move a card one place earlier (-1) or later (1) in the list; at either end it stays put.
fn move_card(cards: &mut [(i32, bool)], card: i32, way: i32) {
    let Some(from) = cards.iter().position(|(id, _)| *id == card) else { return };
    let to = from as i32 + way.signum();
    if (0..cards.len() as i32).contains(&to) {
        cards.swap(from, to as usize);
    }
}

/// The cards that are on, by short name, for the Settings row.
fn cards_summary(cards: &[(i32, bool)]) -> String {
    let names: Vec<&str> = cards
        .iter()
        .filter(|(_, on)| *on)
        .filter_map(|(id, _)| CARDS.iter().find(|card| card.0 == *id).map(|card| card.2))
        .collect();
    if names.is_empty() { "Now Playing only".into() } else { names.join(", ") }
}

fn show_cards(ui: &AppWindow, cards: &[(i32, bool)]) {
    let rows: Vec<CardRow> = cards
        .iter()
        .filter_map(|(id, on)| CARDS.iter().find(|card| card.0 == *id).map(|card| CardRow { id: *id, label: card.1.into(), detail: card.3.into(), on: *on }))
        .collect();
    ui.set_cards(ModelRc::new(VecModel::from(rows)));
    // Now Playing leads the loop; the cards that are on follow in their order.
    let order: Vec<i32> = std::iter::once(0).chain(cards.iter().filter(|(_, on)| *on).map(|(id, _)| *id)).collect();
    ui.set_card_order(ModelRc::new(VecModel::from(order)));
}

/// Put this app's own settings into effect.
/// Whether the screensaver starts by itself.
fn saver_on() -> bool {
    std::fs::read_to_string(local_setting_file(SAVER_ON_KEY)).map(|saved| saved.trim() != "off").unwrap_or(true)
}

/// Minutes without a touch before the screensaver starts.
fn saver_minutes() -> u64 {
    std::fs::read_to_string(local_setting_file(SAVER_MINUTES_KEY))
        .ok()
        .and_then(|saved| saved.trim().parse().ok())
        .filter(|minutes| (1..=24 * 60).contains(minutes))
        .unwrap_or(IDLE_AFTER_SECS / 60)
}

/// The wait in seconds; 0 when the screensaver is switched off.
fn saver_wait_secs() -> u64 {
    if saver_on() { saver_minutes() * 60 } else { 0 }
}

/// The next longer (way 1) or shorter (way -1) wait on the list.
fn step_minutes(now: u64, way: i32) -> u64 {
    let next = if way > 0 {
        SAVER_MINUTES.iter().copied().find(|minutes| *minutes > now)
    } else {
        SAVER_MINUTES.iter().copied().rev().find(|minutes| *minutes < now)
    };
    next.unwrap_or(now)
}

/// The first page of Settings. None of it comes from Plexamp, so it is there
/// (restart rows included) even when Plexamp is not answering.
fn show_local_settings(ui: &AppWindow) {
    let row = |key: &str, label: &str, detail: &str, value: String| SettingRow {
        key: key.into(),
        label: label.into(),
        detail: detail.into(),
        is_toggle: false,
        on: false,
        value_label: value.into(),
    };
    let mut rows = vec![row(PLEXAMP_KEY, "Plexamp settings", "You probably won\u{2019}t need to change these", String::new())];
    for (key, label, choices) in LOCAL_SETTINGS {
        let mut value = choices[local_choice(key)].1.to_string();
        if *key == SAVER_KEY {
            value = if saver_on() { format!("{value}, after {} min", saver_minutes()) } else { "Off".into() };
        }
        rows.push(row(key, label, "", value));
    }
    rows.push(row(CARDS_KEY, "Cards", "", cards_summary(&saved_cards())));
    rows.push(row(BLUETOOTH_KEY, "Bluetooth", "", ui.get_bt_summary().to_string()));
    rows.push(row("account", "Plex account", "", ui.get_account_summary().to_string()));
    // These live on cards; the rows keep them in reach when their cards are switched off.
    rows.push(row("open-equalizer", "Equalizer", "", String::new()));
    rows.push(row("open-jukebox", "Jukebox", "Let guests add songs from their phones", String::new()));
    for (key, label, detail, _, _) in SYSTEM_ACTIONS {
        rows.push(row(key, label, detail, String::new()));
    }
    ui.set_settings(ModelRc::new(VecModel::from(rows)));
}

/// Run one of the system actions and say why if it did not work.
fn run_system_action(command: &[&str]) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("this only works on the player itself".into());
    }
    let output = std::process::Command::new(command[0]).args(&command[1..]).output().map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(said.lines().last().unwrap_or("the command failed").trim().to_string())
}

fn apply_local_settings(ui: &AppWindow) {
    ui.global::<Theme>().set_id(local_choice(THEME_KEY) as i32);
    ui.set_saver_style(local_choice(SAVER_KEY) as i32);
}

/// Keeps a set of album covers ready for the screensaver, so it never waits on
/// the network when it appears. A fresh random set is fetched a few times a day.
fn mosaic_worker(config: Config, ui: Weak<AppWindow>) {
    let mut client = Client::new(config);
    loop {
        let covers: Vec<Pixels> = match client.random_covers(MOSAIC_COVERS) {
            Ok(thumbs) => thumbs.iter().filter_map(|thumb| client.artwork(thumb, MOSAIC_TILE).ok()).map(decode).collect(),
            Err(error) => {
                eprintln!("screensaver covers not loaded: {error}");
                Vec::new()
            }
        };
        // Too few to fill the screen: keep what is showing and try again soon.
        if covers.len() < 9 {
            thread::sleep(Duration::from_secs(5 * 60));
            continue;
        }
        let shown = ui.upgrade_in_event_loop(move |ui| {
            let images: Vec<Image> = covers.into_iter().map(Image::from_rgba8).collect();
            ui.set_mosaic(ModelRc::new(VecModel::from(images)));
        });
        if shown.is_err() {
            return;
        }
        thread::sleep(MOSAIC_REFRESH);
    }
}

/// Notes the time of every touch, by listening to the kernel's input devices
/// alongside the UI toolkit (which offers no "any input happened" hook).
/// Devices are rescanned so a touch panel that is unplugged and replugged is picked up again.
#[cfg(target_os = "linux")]
fn watch_touches(last_touch: Arc<Mutex<Instant>>) {
    use std::collections::HashSet;
    use std::io::Read;
    thread::spawn(move || {
        let watched: Arc<Mutex<HashSet<std::path::PathBuf>>> = Arc::default();
        loop {
            for entry in std::fs::read_dir("/dev/input").into_iter().flatten().flatten() {
                let path = entry.path();
                let is_event = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event"));
                if !is_event || !watched.lock().unwrap().insert(path.clone()) {
                    continue;
                }
                let (watched, last_touch) = (watched.clone(), last_touch.clone());
                thread::spawn(move || {
                    if let Ok(mut device) = std::fs::File::open(&path) {
                        let mut buffer = [0u8; 256];
                        while matches!(device.read(&mut buffer), Ok(n) if n > 0) {
                            *last_touch.lock().unwrap() = Instant::now();
                        }
                    }
                    watched.lock().unwrap().remove(&path);
                });
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn watch_touches(_last_touch: Arc<Mutex<Instant>>) {}

/// Development: write a picture of every attractor shape to a folder, to judge them by eye.
fn dump_attractors(folder: &str) {
    for (index, shape) in attractor::SHAPES.iter().enumerate() {
        let (width, height) = ATTRACTOR_SIZE;
        let mut field = attractor::Field::new(width, height);
        for (step, level) in [(60, 0.2f32), (40, 0.9)].into_iter().enumerate() {
            let mut pixels = Vec::new();
            for _ in 0..level.0 {
                pixels = field.frame(*shape, Some((level.1, 0.0)), attractor::DEFAULT_PALETTE, 0.1);
            }
            let name = format!("{folder}/shape{index}-{}.png", if step == 0 { "quiet" } else { "loud" });
            let saved = image::save_buffer(&name, &pixels, width as u32, height as u32, image::ColorType::Rgba8);
            eprintln!("{name}: {saved:?}");
        }
    }
}

/// Scripted taps and window snapshots, used to check the UI without a person.
fn development_hooks(ui: &AppWindow) {
    if let Ok(script) = std::env::var("FACEPLATE_TAPS") {
        for step in script.split(';').filter(|s| !s.trim().is_empty()) {
            let point = |text: &str| {
                let (x, y) = text.split_once(',')?;
                Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))
            };
            let parsed = step.split_once('@').and_then(|(path, at)| {
                let (from, to) = path.split_once('>').unwrap_or((path, path));
                Some((point(from)?, point(to)?, at.trim().parse::<u64>().ok()?))
            });
            let Some((from, to, at)) = parsed else {
                eprintln!("ignoring tap step {step:?}");
                continue;
            };
            // A swipe is a press, eight moves 16ms apart, then a release.
            let moves: u64 = if from == to { 0 } else { 8 };
            for i in 0..=moves + 1 {
                let weak = ui.as_weak();
                slint::Timer::single_shot(Duration::from_millis(at + i * 16), move || {
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let Some(ui) = weak.upgrade() else { return };
                    let t = if moves == 0 { 0.0 } else { (i.min(moves) as f32) / moves as f32 };
                    let position =
                        slint::LogicalPosition::new(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
                    let window = ui.window();
                    window.dispatch_event(WindowEvent::PointerMoved { position });
                    if i == 0 {
                        window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
                        eprintln!("touch down at {},{}", from.0, from.1);
                    } else if i == moves + 1 {
                        window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
                        window.dispatch_event(WindowEvent::PointerExited);
                    }
                });
            }
        }
    }

    if let Ok(path) = std::env::var("FACEPLATE_SNAPSHOT") {
        let weak = ui.as_weak();
        let delay = std::env::var("FACEPLATE_SNAPSHOT_AFTER").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
        slint::Timer::single_shot(Duration::from_secs(delay), move || {
            if let Some(ui) = weak.upgrade() {
                match ui.window().take_snapshot() {
                    Ok(pixels) => {
                        let saved = image::save_buffer(
                            &path,
                            pixels.as_bytes(),
                            pixels.width(),
                            pixels.height(),
                            image::ColorType::Rgba8,
                        );
                        match saved {
                            Ok(()) => eprintln!("snapshot saved to {path} ({}x{})", pixels.width(), pixels.height()),
                            Err(error) => eprintln!("snapshot not saved: {error}"),
                        }
                    }
                    Err(error) => eprintln!("snapshot failed: {error}"),
                }
            }
            let _ = slint::quit_event_loop();
        });
    }
}

fn decode(artwork: (Vec<u8>, u32, u32)) -> Pixels {
    let (pixels, width, height) = artwork;
    Pixels::clone_from_slice(&pixels, width, height)
}

/// Polls Plexamp and sends it commands, so the UI thread never blocks.
fn player_worker(
    config: Config,
    inbox: Receiver<Command>,
    ui: Weak<AppWindow>,
    lyric_times: LyricTimes,
    music: attractor::Shared,
) {
    let mut client = Client::new(config);
    let mut last = Snapshot::default();
    let mut shown_cover: Option<String> = None;
    let mut settle_until = Instant::now();

    loop {
        match inbox.recv_timeout(POLL_INTERVAL) {
            Ok(command) => {
                let result = match command {
                    Command::PlayPause => client.playback(if last.playing() { "pause" } else { "play" }, &[]),
                    Command::Pause => client.playback("pause", &[]),
                    Command::Next => client.playback("skipNext", &[]),
                    Command::Previous => client.playback("skipPrevious", &[]),
                    Command::Seek(ms) => {
                        settle_until = Instant::now() + SETTLE_TIME;
                        client.playback("seekTo", &[("offset", ms.max(0).to_string())])
                    }
                    Command::Volume(volume) => {
                        settle_until = Instant::now() + SETTLE_TIME;
                        client.playback("setParameters", &[("volume", volume.clamp(0, 100).to_string())])
                    }
                    Command::PlayTarget { target, start, shuffle } => {
                        client.play_target(&target, start.as_deref(), shuffle)
                    }
                    Command::Repeat(mode) => {
                        client.playback("setParameters", &[("repeat", mode.clamp(0, 2).to_string())])
                    }
                    Command::SkipTo { rating_key, item_id } => client.skip_to(&rating_key, &item_id),
                    Command::Radio { track, artist, offset_ms } => client.play_radio(&track, &artist, offset_ms),
                };
                if let Err(error) = result {
                    eprintln!("command failed: {error}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }

        let snapshot = match client.timeline() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let message = format!("Can't reach Plexamp at {}", client.player_url());
                eprintln!("{message}: {error}");
                last = Snapshot::default();
                shown_cover = None;
                let pushed = ui.upgrade_in_event_loop(move |ui| {
                    ui.set_connected(false);
                    ui.set_has_track(false);
                    ui.set_playing(false);
                    ui.set_has_art(false);
                    ui.set_artist("".into());
                    ui.set_album("".into());
                    ui.set_status_text(message.into());
                });
                if pushed.is_err() {
                    return;
                }
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // Fetch the cover when the track's artwork changes.
        let cover_key = if snapshot.has_track() { snapshot.thumb.clone() } else { None };
        let mut cover: Option<Option<Pixels>> = None;
        if cover_key != shown_cover {
            cover = Some(match &cover_key {
                Some(thumb) => match client.artwork(thumb, COVER_SIZE) {
                    Ok(artwork) => Some(decode(artwork)),
                    Err(error) => {
                        eprintln!("cover not loaded: {error}");
                        None
                    }
                },
                None => None,
            });
            shown_cover = cover_key;
        }

        // Which lyric line is current, when timed lyrics for this track are on screen.
        let rating_key = if snapshot.has_track() { snapshot.rating_key.clone().unwrap_or_default() } else { String::new() };
        let active_line = {
            let times = lyric_times.lock().unwrap();
            if !rating_key.is_empty() && times.0 == rating_key {
                times.1.iter().rposition(|start| *start <= snapshot.position_ms).map(|i| i as i32).unwrap_or(-1)
            } else {
                -1
            }
        };

        // What the attractor screensaver follows.
        {
            let mut music = music.lock().unwrap();
            music.track = rating_key.clone();
            music.position_ms = snapshot.position_ms;
            music.duration_ms = snapshot.duration_ms;
            music.playing = snapshot.playing();
            music.at = Instant::now();
            if let Some(cover) = &cover {
                music.palette = cover.as_ref().map_or(attractor::DEFAULT_PALETTE, |pixels| attractor::palette(pixels.as_bytes()));
            }
        }

        // Changes whenever the Queue screen would need to be read again.
        let (queue_id, queue_item) = if snapshot.has_track() {
            (snapshot.queue_id.clone().unwrap_or_default(), snapshot.queue_item_id.clone().unwrap_or_default())
        } else {
            Default::default()
        };
        let queue_stamp = format!("{queue_id}/{}/{queue_item}", snapshot.queue_version.as_deref().unwrap_or(""));

        let settled = Instant::now() >= settle_until;
        let state = snapshot.clone();
        let pushed = ui.upgrade_in_event_loop(move |ui| {
            ui.set_connected(true);
            ui.set_has_track(state.has_track());
            ui.set_playing(state.playing());
            ui.set_track_title(state.title.as_str().into());
            ui.set_artist(if state.has_track() { state.artist.as_str().into() } else { "".into() });
            ui.set_album(if state.has_track() { state.album.as_str().into() } else { "".into() });
            ui.set_duration_ms(state.duration_ms as i32);
            ui.set_rating_key(rating_key.into());
            ui.set_artist_key(if state.has_track() { state.artist_key.as_deref().unwrap_or("").into() } else { "".into() });
            ui.set_album_id(if state.has_track() { state.album_key.as_deref().unwrap_or("").into() } else { "".into() });
            ui.set_lyric_active(active_line);
            ui.set_repeat(state.repeat);
            ui.set_queue_id(queue_id.into());
            ui.set_queue_item(queue_item.into());
            ui.set_queue_stamp(queue_stamp.into());
            if settled {
                ui.set_position_ms(state.position_ms as i32);
                ui.set_volume(state.volume);
            }
            if let Some(cover) = cover {
                match cover {
                    Some(pixels) => {
                        ui.set_art(Image::from_rgba8(pixels));
                        ui.set_has_art(true);
                    }
                    None => ui.set_has_art(false),
                }
            }
        });
        if pushed.is_err() {
            return;
        }
        last = snapshot;
    }
}

fn tiles(items: &[Item]) -> ModelRc<Tile> {
    let tiles: Vec<Tile> = items
        .iter()
        .map(|item| Tile {
            title: item.title.as_str().into(),
            subtitle: item.subtitle.as_str().into(),
            image: Image::default(),
            has_image: false,
            target: item.target.as_str().into(),
        })
        .collect();
    ModelRc::new(VecModel::from(tiles))
}

/// Hardware outputs first, since those are what people pick between.
fn order_choices(key: &str, mut choices: Vec<plexamp::Choice>) -> Vec<plexamp::Choice> {
    if key == "audioDeviceUuid" {
        choices.sort_by_key(|choice| !choice.value.starts_with("hw:"));
    }
    choices
}

/// Read Plexamp's settings and show them as rows.
fn show_settings(
    client: &Client,
    choices: &mut HashMap<String, Vec<plexamp::Choice>>,
    ui: &Weak<AppWindow>,
) {
    let values = match client.settings() {
        Ok(values) => values,
        Err(error) => {
            eprintln!("settings not loaded: {error}");
            let _ = ui.upgrade_in_event_loop(|ui| {
                ui.set_plexamp_settings(ModelRc::default());
                ui.set_settings_status("Couldn't read Plexamp's settings".into());
            });
            return;
        }
    };
    // (key, label, is toggle, on, value label)
    let mut rows: Vec<(String, String, bool, bool, String)> = Vec::new();
    for (key, label, is_toggle) in SETTINGS {
        let value = &values[*key];
        if value.is_null() {
            continue;
        }
        let mut value_label = String::new();
        if !is_toggle {
            let current = plexamp::setting_text(value);
            if !choices.contains_key(*key) {
                if let Ok(found) = client.setting_choices(key) {
                    choices.insert(key.to_string(), found);
                }
            }
            value_label = choices
                .get(*key)
                .and_then(|list| list.iter().find(|choice| choice.value == current))
                .map(|choice| choice.label.clone())
                .unwrap_or_else(|| if current.is_empty() { "Default".into() } else { current });
        }
        rows.push((key.to_string(), label.to_string(), *is_toggle, value.as_bool().unwrap_or(false), value_label));
    }
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let rows: Vec<SettingRow> = rows
            .into_iter()
            .map(|(key, label, is_toggle, on, value_label)| SettingRow {
                key: key.into(),
                label: label.into(),
                detail: "".into(),
                is_toggle,
                on,
                value_label: value_label.into(),
            })
            .collect();
        ui.set_plexamp_settings(ModelRc::new(VecModel::from(rows)));
        ui.set_settings_status("".into());
    });
}

/// Show the values Plexamp currently offers for one setting.
fn show_picker(
    client: &Client,
    key: &str,
    choices: &mut HashMap<String, Vec<plexamp::Choice>>,
    ui: &Weak<AppWindow>,
) {
    // Always ask again: the list of audio outputs changes when a device is plugged in.
    let (offered, values) = match (client.setting_choices(key), client.settings()) {
        (Ok(offered), Ok(values)) => (order_choices(key, offered), values),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("choices for {key} not loaded: {error}");
            return;
        }
    };
    choices.insert(key.to_string(), offered.clone());
    let current = plexamp::setting_text(&values[key]);
    let title = SETTINGS
        .iter()
        .find(|(name, _, _)| *name == key)
        .map(|(_, label, _)| label.to_string())
        .unwrap_or_else(|| key.to_string());
    let key = key.to_string();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let options: Vec<Choice> = offered
            .into_iter()
            .map(|choice| Choice {
                selected: choice.value == current,
                value: choice.value.into(),
                label: choice.label.into(),
                detail: choice.detail.into(),
            })
            .collect();
        ui.set_picker_options(ModelRc::new(VecModel::from(options)));
        ui.set_picker_title(title.into());
        ui.set_picker_key(key.into());
        ui.set_picker_open(true);
    });
}

/// Show lyrics for a track, asking the server at most once per track.
fn show_lyrics(
    client: &mut Client,
    track: &str,
    cache: &mut HashMap<String, (Instant, Lyrics)>,
    lyric_times: &LyricTimes,
    ui: &Weak<AppWindow>,
) {
    if track.is_empty() {
        return;
    }
    // A refusal is only retried after a long pause; anything else is kept for the session.
    let cached = cache.get(track).filter(|(at, lyrics)| *lyrics != Lyrics::Unavailable || at.elapsed() < LYRICS_BACKOFF);
    let lyrics = match cached {
        Some((_, lyrics)) => lyrics.clone(),
        None => {
            let _ = ui.upgrade_in_event_loop(|ui| {
                ui.set_lyrics(ModelRc::default());
                ui.set_lyrics_status("Loading lyrics…".into());
            });
            let lyrics = if std::env::var("FACEPLATE_LYRICS_DEMO").is_ok() {
                // Development: placeholder lines, no request to the server.
                Lyrics::Lines(
                    (0..40)
                        .map(|i| plexamp::LyricLine {
                            start_ms: Some(i * 4000),
                            text: if i % 5 == 4 { String::new() } else { format!("Placeholder lyric line number {}", i + 1) },
                        })
                        .collect(),
                )
            } else {
                match client.lyrics(track) {
                    Ok(lyrics) => lyrics,
                    Err(error) => {
                        eprintln!("lyrics not loaded: {error}");
                        Lyrics::Unavailable
                    }
                }
            };
            let summary = match &lyrics {
                Lyrics::None => "none listed".to_string(),
                Lyrics::Unavailable => "listed but not available".to_string(),
                Lyrics::Lines(lines) => format!("{} lines", lines.len()),
            };
            eprintln!("lyrics for track {track}: {summary}");
            cache.insert(track.to_string(), (Instant::now(), lyrics.clone()));
            lyrics
        }
    };

    let (lines, status) = match lyrics {
        Lyrics::Lines(lines) => (lines, ""),
        Lyrics::None => (Vec::new(), "No lyrics for this track"),
        Lyrics::Unavailable => (Vec::new(), "Lyrics aren't available right now"),
    };
    // Only fully timed lyrics get a moving highlight.
    let starts: Vec<i64> = lines.iter().filter_map(|line| line.start_ms).collect();
    *lyric_times.lock().unwrap() =
        (track.to_string(), if starts.len() == lines.len() { starts } else { Vec::new() });

    let track = track.to_string();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        if ui.get_rating_key() != track.as_str() {
            return; // the track changed while we were loading
        }
        let rows: Vec<LyricLine> = lines
            .into_iter()
            .map(|line| LyricLine {
                text: if line.text.is_empty() { " ".into() } else { line.text.into() },
                start_ms: line.start_ms.unwrap_or(-1) as i32,
            })
            .collect();
        ui.set_lyrics(ModelRc::new(VecModel::from(rows)));
        ui.set_lyrics_status(status.into());
    });
}

fn clock(ms: i64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

fn track_row(track: plexamp::Track) -> TrackRow {
    TrackRow {
        title: track.title.into(),
        artist: track.artist.into(),
        album: track.album.into(),
        length: clock(track.duration_ms).into(),
        rating_key: track.rating_key.into(),
        album_key: track.album_key.into(),
        artist_key: track.artist_key.into(),
        item_id: track.item_id.into(),
        rating: track.rating,
        number: if track.index > 0 { track.index.to_string().into() } else { "".into() },
    }
}

fn track_rows(tracks: Vec<plexamp::Track>) -> ModelRc<TrackRow> {
    ModelRc::new(VecModel::from(tracks.into_iter().map(track_row).collect::<Vec<_>>()))
}

/// Show an album's tracks on the album page.
fn show_album(client: &mut Client, art_cache: &mut HashMap<String, Pixels>, target: &str, ui: &Weak<AppWindow>) {
    let wanted = target.to_string();
    let album = match client.album(target) {
        Ok(album) => album,
        Err(error) => {
            eprintln!("album not loaded: {error}");
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if ui.get_album_key() == wanted.as_str() {
                    ui.set_album_status("Couldn't load this album".into());
                }
            });
            return;
        }
    };
    let cover = album.thumb.as_ref().and_then(|thumb| match art_cache.get(thumb) {
        Some(pixels) => Some(pixels.clone()),
        None => {
            let pixels = decode(client.artwork(thumb, TILE_SIZE).ok()?);
            art_cache.insert(thumb.clone(), pixels.clone());
            Some(pixels)
        }
    });
    let _ = ui.upgrade_in_event_loop(move |ui| {
        if ui.get_album_key() != wanted.as_str() {
            return; // another album was opened while this one loaded
        }
        let subtitle = match album.year {
            0 => album.artist.clone(),
            year => format!("{}  ·  {year}", album.artist),
        };
        ui.set_album_title(album.title.into());
        ui.set_album_subtitle(subtitle.into());
        ui.set_album_status(if album.tracks.is_empty() { "No tracks found".into() } else { "".into() });
        ui.set_album_tracks(track_rows(album.tracks));
        if let Some(pixels) = cover {
            ui.set_album_art(Image::from_rgba8(pixels));
            ui.set_has_album_art(true);
        }
    });
}

/// Read the play queue and show the tracks around the current one.
fn show_queue(client: &mut Client, queue_id: &str, current: &str, ui: &Weak<AppWindow>) {
    let queue = if queue_id.is_empty() {
        Ok(plexamp::Queue::default())
    } else {
        client.queue(queue_id, QUEUE_WINDOW)
    };
    let (queue, status) = match queue {
        Ok(queue) if queue.tracks.is_empty() => (queue, "Nothing in the queue"),
        Ok(queue) => (queue, ""),
        Err(error) => {
            eprintln!("queue not loaded: {error}");
            (plexamp::Queue::default(), "Couldn't load the queue")
        }
    };
    let (shuffled, can_shuffle, items) = (queue.shuffled, queue.can_shuffle, queue.tracks);
    let current_index = items.iter().position(|item| item.item_id == current).map(|i| i as i32).unwrap_or(-1);
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.set_shuffle(shuffled);
        ui.set_can_shuffle(can_shuffle);
        ui.set_queue(track_rows(items));
        ui.set_queue_current(current_index);
        ui.set_queue_status(status.into());
    });
}

/// Fetch covers for a row of album tiles and fill them in as they arrive.
fn load_tile_art(
    client: &mut Client,
    art_cache: &mut HashMap<String, Pixels>,
    albums: &[Item],
    ui: &Weak<AppWindow>,
    model: fn(&AppWindow) -> ModelRc<Tile>,
) {
    for (row, album) in albums.iter().enumerate() {
        let Some(thumb) = &album.thumb else { continue };
        let pixels = match art_cache.get(thumb) {
            Some(pixels) => pixels.clone(),
            None => match client.artwork(thumb, TILE_SIZE) {
                Ok(artwork) => {
                    let pixels = decode(artwork);
                    art_cache.insert(thumb.clone(), pixels.clone());
                    pixels
                }
                Err(error) => {
                    eprintln!("album art not loaded: {error}");
                    continue;
                }
            },
        };
        let target = album.target.clone();
        let _ = ui.upgrade_in_event_loop(move |ui| {
            let tiles = model(&ui);
            if let Some(mut tile) = tiles.row_data(row) {
                if tile.target == target.as_str() {
                    tile.image = Image::from_rgba8(pixels);
                    tile.has_image = true;
                    tiles.set_row_data(row, tile);
                }
            }
        });
    }
}

/// How many decoded covers the Home and album pages keep to hand.
const ART_KEPT: usize = 300;

/// Loads the Home and Settings screens on request.
fn library_worker(config: Config, inbox: Receiver<LibraryRequest>, ui: Weak<AppWindow>, lyric_times: LyricTimes) {
    let mut client = Client::new(config);
    let mut shown = Home::default();
    let mut art_cache: HashMap<String, Pixels> = HashMap::new();
    let mut choices: HashMap<String, Vec<plexamp::Choice>> = HashMap::new();
    let mut lyrics_cache: HashMap<String, (Instant, Lyrics)> = HashMap::new();

    while let Ok(request) = inbox.recv() {
        // Covers are a quarter of a megabyte each; after a long browse they are let go.
        if art_cache.len() > ART_KEPT {
            art_cache.clear();
        }
        match request {
            LibraryRequest::LoadHome => {}
            LibraryRequest::LoadSettings => {
                show_settings(&client, &mut choices, &ui);
                continue;
            }
            LibraryRequest::SetSetting { key, value } => {
                if let Err(error) = client.set_setting(&key, &value) {
                    eprintln!("setting {key} not changed: {error}");
                }
                show_settings(&client, &mut choices, &ui);
                continue;
            }
            LibraryRequest::OpenPicker(key) => {
                show_picker(&client, &key, &mut choices, &ui);
                continue;
            }
            LibraryRequest::LoadQueue { queue_id, current } => {
                show_queue(&mut client, &queue_id, &current, &ui);
                continue;
            }
            LibraryRequest::LoadStats { track } => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let song = if track.is_empty() {
                    Vec::new()
                } else {
                    client.track_details(&track).map(|details| track_stat_rows(&details, now)).unwrap_or_else(|error| {
                        eprintln!("track stats not loaded: {error}");
                        Vec::new()
                    })
                };
                let library = client.library_stats(midnight(now, clock_offset()), now - 7 * 86_400).map_err(|error| eprintln!("library stats not loaded: {error}")).unwrap_or_default();
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    let rows = |pairs: Vec<(String, String)>| ModelRc::new(VecModel::from(pairs.into_iter().map(|(label, value)| StatRow { label: label.into(), value: value.into() }).collect::<Vec<_>>()));
                    // Another track may have come on since this was asked.
                    if ui.get_rating_key() == track.as_str() {
                        ui.set_stats_track(rows(song));
                    }
                    ui.set_stats_library(rows(vec![
                        ("Artists".into(), grouped(library.artists as i64)),
                        ("Albums".into(), grouped(library.albums as i64)),
                        ("Tracks".into(), grouped(library.tracks as i64)),
                        ("Tracks ever played".into(), grouped(library.played as i64)),
                        ("Plays today".into(), grouped(library.plays_today as i64)),
                        ("Plays in the last 7 days".into(), grouped(library.recent_plays as i64)),
                    ]));
                    let counted = |list: Vec<(String, i64)>| list.into_iter().map(|(name, plays)| (name, grouped(plays))).collect();
                    ui.set_stats_top(rows(counted(library.top_tracks)));
                    ui.set_stats_top_artists(rows(counted(library.top_artists)));
                    ui.set_stats_top_albums(rows(counted(library.top_albums)));
                    ui.set_stats_ready(true);
                });
                continue;
            }
            LibraryRequest::LoadRelated { artist, track } => {
                let found = if artist.is_empty() { Ok(Vec::new()) } else { client.related(&artist, &track) };
                let (rows, status) = match found {
                    Ok(tracks) if tracks.is_empty() => (Vec::new(), "Nothing related in your library"),
                    Ok(tracks) => (tracks, ""),
                    Err(error) => {
                        eprintln!("related tracks not loaded: {error}");
                        (Vec::new(), "Couldn't load related tracks")
                    }
                };
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    // Another track has come on since this was asked.
                    if ui.get_rating_key() == track.as_str() {
                        ui.set_related(track_rows(rows));
                        ui.set_related_status(status.into());
                        ui.set_related_for(track.into());
                    }
                });
                continue;
            }
            LibraryRequest::LoadArtist { artist, browse } => {
                if artist.is_empty() {
                    continue;
                }
                let model: fn(&AppWindow) -> ModelRc<Tile> =
                    if browse { |ui| ui.get_browse_albums() } else { |ui| ui.get_artist_albums() };
                match client.artist_albums(&artist) {
                    Ok(albums) => {
                        let fresh = albums.clone();
                        let _ = ui.upgrade_in_event_loop(move |ui| {
                            let status = if fresh.is_empty() { "No albums found" } else { "" };
                            if browse {
                                ui.set_browse_status(status.into());
                                ui.set_browse_albums(tiles(&fresh));
                            } else {
                                ui.set_artist_status(status.into());
                                ui.set_artist_albums(tiles(&fresh));
                            }
                        });
                        load_tile_art(&mut client, &mut art_cache, &albums, &ui, model);
                    }
                    Err(error) => {
                        eprintln!("artist albums not loaded: {error}");
                        let _ = ui.upgrade_in_event_loop(move |ui| {
                            let status = "Couldn't load this artist's albums";
                            if browse {
                                ui.set_browse_albums(ModelRc::default());
                                ui.set_browse_status(status.into());
                            } else {
                                ui.set_artist_albums(ModelRc::default());
                                ui.set_artist_status(status.into());
                            }
                        });
                    }
                }
                continue;
            }
            LibraryRequest::LoadAlbum(target) => {
                show_album(&mut client, &mut art_cache, &target, &ui);
                continue;
            }
            LibraryRequest::Enqueue { queue_id, track, next } => {
                // With nothing playing there is no queue to add to, so just play the track.
                let result = if queue_id.is_empty() {
                    client.play_target(&format!("/library/metadata/{track}"), None, false)
                } else {
                    client.enqueue(&queue_id, &track, next)
                };
                if let Err(error) = result {
                    eprintln!("track {track} not added to the queue: {error}");
                }
                continue;
            }
            LibraryRequest::Shuffle { queue_id, on, track, position_ms } => {
                if let Err(error) = client.set_shuffle(&queue_id, on, &track, position_ms) {
                    eprintln!("shuffle not changed: {error}");
                }
                continue;
            }
            LibraryRequest::Rate { track, rating } => {
                if let Err(error) = client.rate(&track, rating) {
                    eprintln!("track {track} not rated: {error}");
                }
                continue;
            }
            LibraryRequest::LoadLyrics(track) => {
                show_lyrics(&mut client, &track, &mut lyrics_cache, &lyric_times, &ui);
                continue;
            }
        }

        let home = match client.home() {
            Ok(home) => home,
            Err(error) => {
                eprintln!("home not loaded: {error}");
                let message = format!("Couldn't load your library: {error}");
                let _ = ui.upgrade_in_event_loop(move |ui| ui.set_home_status(message.into()));
                continue;
            }
        };
        if home == shown {
            let _ = ui.upgrade_in_event_loop(|ui| ui.set_home_status("".into()));
            continue;
        }

        let fresh = home.clone();
        let pushed = ui.upgrade_in_event_loop(move |ui| {
            ui.set_stations(tiles(&fresh.stations));
            ui.set_albums(tiles(&fresh.albums));
            ui.set_playlists(tiles(&fresh.playlists));
            ui.set_home_status("".into());
        });
        if pushed.is_err() {
            return;
        }

        load_tile_art(&mut client, &mut art_cache, &home.albums, &ui, |ui| ui.get_albums());
        shown = home;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlight_starts_each_cycle_dim_and_changes_picture_between_cycles() {
        let mut lamp = Backlight::new(7);
        assert!(lamp.shown().1 < 0.001);
        let (mut brightest, mut changes, mut was) = (0.0f32, 0, 0);
        for _ in 0..(60.0 / 0.04) as usize {
            lamp.step(0.04);
            let (profile, glow, next, bridge) = lamp.shown();
            assert!((0.0..=1.0).contains(&glow) && (0.0..=1.0).contains(&bridge));
            brightest = brightest.max(glow);
            if bridge > 0.0 {
                assert!(glow == 0.0 && next != profile && (0..3).contains(&next));
            }
            if profile != was {
                (was, changes) = (profile, changes + 1);
            }
        }
        assert!(brightest > 0.95);
        // Cycles last seven to ten seconds, so a minute holds five to eight changes.
        assert!((5..=8).contains(&changes), "{changes}");
    }

    #[test]
    fn ready_made_equalizer_settings_are_distinct_gentle_and_recognised() {
        for (which, (name, levels)) in EQ_PRESETS.iter().enumerate() {
            assert!(levels.iter().all(|level| level.abs() <= 7.5), "{name} goes past 7.5 dB");
            // What comes back from Plexamp, rounded to a tenth, is still recognised as the same one.
            let back = eq_levels(&serde_json::from_str(&format!("{{\"equalizerValues\":[{}]}}", eq_text(levels))).unwrap());
            assert_eq!(eq_preset(&back), which as i32, "{name}");
        }
        assert_eq!(EQ_PRESETS[0].0, "Flat");
        assert_eq!(eq_preset(&[0.0; EQ_BANDS]), 0);
        assert_eq!(eq_preset(&[6.0, 5.0, 3.5, 1.0, -1.5, -2.0, 1.0, 4.0, 6.0, 6.5]), -1);
        // A new player's untouched faders get the project's own setting, once.
        assert_eq!(EQ_PRESETS[EQ_FIRST].0, "Signature");
        assert_eq!(eq_to_start(&[0.0; EQ_BANDS], false), Some(EQ_PRESETS[EQ_FIRST].1));
        assert_eq!(eq_to_start(&[0.0; EQ_BANDS], true), None);
        assert_eq!(eq_to_start(&[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], false), None);
        assert_eq!(eq_preset(&[0.0; 3]), -1);
    }

    #[test]
    fn equalizer_levels_go_to_plexamp_as_ten_short_numbers() {
        assert_eq!(eq_text(&[2.44, -0.04, 13.0, -20.0]), "2.4,0.0,12.0,-12.0");
        let read = eq_levels(&serde_json::json!({ "equalizerValues": [2.421, 4.63, -30.0] }));
        assert_eq!(read.len(), EQ_BANDS);
        assert_eq!((read[1], read[2], read[9]), (4.63, -12.0, 0.0));
        assert_eq!(eq_levels(&serde_json::json!({})), vec![0.0; EQ_BANDS]);
    }

    #[test]
    fn the_response_display_follows_the_faders() {
        assert_eq!(eq_response(&[0.0; EQ_BANDS]), vec![0.0; EQ_CURVE_POINTS]);
        // Only the 1 kHz fader up six: a bump of about six there, next to nothing at the ends.
        let mut levels = [0.0f32; EQ_BANDS];
        levels[5] = 6.0;
        let curve = eq_response(&levels);
        let (peak_at, peak) = curve.iter().copied().enumerate().fold((0, f32::MIN), |best, now| if now.1 > best.1 { now } else { best });
        // 1 kHz is 0.566 of the way from 20 Hz to 20 kHz by pitch: column 45.
        assert!((44..=46).contains(&peak_at) && (5.5..=6.1).contains(&peak), "{peak_at} {peak}");
        assert!(curve[0].abs() < 0.2 && curve[EQ_CURVE_POINTS - 1].abs() < 0.3);
        // Neighbouring faders up together add to more than either alone.
        assert!(eq_response(&[6.0; EQ_BANDS])[45] > 7.0);
    }

    #[test]
    fn stats_rows_say_what_the_server_knows_about_a_track() {
        assert_eq!((grouped(0), grouped(999), grouped(27825), grouped(1234567)), ("0".into(), "999".into(), "27,825".into(), "1,234,567".into()));
        assert_eq!(ago(100, 130), "Just now");
        assert_eq!(ago(0, 60 * 45), "45 minutes ago");
        assert_eq!(ago(0, 3600 * 3), "3 hours ago");
        assert_eq!(ago(0, 86_400), "1 day ago");
        assert_eq!(ago(0, 86_400 * 200), "7 months ago");
        assert_eq!(ago(0, 86_400 * 800), "2 years ago");
        assert_eq!((parse_offset("-0500"), parse_offset("+0530"), parse_offset("junk")), (-18_000, 19_800, 0));
        // 02:00 UTC is 21:00 the evening before in New York: today began at 05:00 UTC the day before.
        assert_eq!(midnight(86_400 + 7_200, -18_000), 18_000);
        assert_eq!(midnight(86_400 + 7_200, 0), 86_400);
        let track = serde_json::json!({ "viewCount": 3, "lastViewedAt": 1000, "skipCount": 1, "addedAt": 0,
            "Media": [{ "Part": [{ "Stream": [{ "streamType": 2, "codec": "flac", "bitDepth": 16, "samplingRate": 44100, "bitrate": 858, "loudness": "-16.24", "lra": "5.72", "gain": "-4.61" }] }] }] });
        let rows = track_stat_rows(&track, 1000 + 7200);
        let value = |label: &str| rows.iter().find(|row| row.0 == label).map(|row| row.1.clone()).unwrap_or_default();
        assert_eq!(value("Plays"), "3");
        assert_eq!(value("Last played"), "2 hours ago");
        assert_eq!(value("Skipped"), "Once");
        assert_eq!(value("Format"), "FLAC \u{00B7} 16-bit / 44.1 kHz \u{00B7} 858 kbps");
        assert_eq!((value("Loudness"), value("Loudness range"), value("Leveling gain")), ("-16.2 LUFS".into(), "5.7 LU".into(), "-4.6 dB".into()));
        assert_eq!(track_stat_rows(&serde_json::json!({}), 0), vec![("Plays".to_string(), "First time through".to_string())]);
    }

    #[test]
    fn the_tuned_preset_is_marked() {
        let presets = parse_presets("jazz\n\nclassic-rock\njazz");
        assert_eq!(preset_marks(&presets, Some("jazz")), vec![2, 0, 1, 2, 0, 0]);
        assert_eq!(preset_marks(&presets, None), vec![1, 0, 1, 1, 0, 0]);
    }

    #[test]
    fn six_presets_whatever_was_saved() {
        assert_eq!(parse_presets(""), vec![String::new(); 6]);
        let read = parse_presets("jazz\n\nclassic-rock\n");
        assert_eq!((read.len(), read[0].as_str(), read[1].as_str(), read[2].as_str()), (6, "jazz", "", "classic-rock"));
        assert_eq!(parse_presets("a\nb\nc\nd\ne\nf\ng").len(), 6);
    }

    #[test]
    fn saved_stations_survive_the_file() {
        let stations = vec![["12".to_string(), "3".to_string(), "Jane".to_string(), "Jefferson Starship".to_string()], ["99".to_string(), String::new(), "Tab\there".to_string(), "A".to_string()]];
        let read = parse_stations(&stations_text(&stations));
        assert_eq!(read[0], stations[0]);
        assert_eq!(read[1][2], "Tab here");
        assert_eq!(parse_stations("junk\n\n1\t2\t3\n"), Vec::<[String; 4]>::new());
    }

    #[test]
    fn waits_step_along_the_list_and_stop_at_its_ends() {
        assert_eq!(step_minutes(10, 1), 15);
        assert_eq!(step_minutes(10, -1), 5);
        assert_eq!(step_minutes(60, 1), 60);
        assert_eq!(step_minutes(1, -1), 1);
        assert_eq!(step_minutes(7, 1), 10);
        assert_eq!(step_minutes(7, -1), 5);
    }

    #[test]
    fn cards_default_to_the_usual_order_all_on() {
        assert_eq!(parse_cards(""), vec![(1, true), (2, true), (3, true), (4, true), (5, true)]);
        assert_eq!(parse_cards("nonsense,9:on,:"), vec![(1, true), (2, true), (3, true), (4, true), (5, true)]);
    }

    #[test]
    fn cards_keep_their_saved_order_and_state() {
        let cards = parse_cards("3:on,1:off,2:on");
        assert_eq!(cards, vec![(3, true), (1, false), (2, true), (4, true), (5, true)]);
        assert_eq!(parse_cards(&cards_text(&cards)), cards);
        // One left out of the file, or named twice, still appears exactly once.
        assert_eq!(parse_cards("2:off,2:on"), vec![(2, false), (1, true), (3, true), (4, true), (5, true)]);
    }

    #[test]
    fn a_card_moves_one_place_and_stops_at_the_ends() {
        let mut cards = parse_cards("");
        move_card(&mut cards, 3, -1);
        assert_eq!(cards_text(&cards), "1:on,3:on,2:on,4:on,5:on");
        move_card(&mut cards, 1, -1);
        move_card(&mut cards, 5, 1);
        assert_eq!(cards_text(&cards), "1:on,3:on,2:on,4:on,5:on");
    }

    #[test]
    fn the_settings_row_names_the_cards_that_are_on() {
        assert_eq!(cards_summary(&parse_cards("3:on,1:off,2:on")), "Meters, Jukebox, Equalizer, Stats");
        assert_eq!(cards_summary(&parse_cards("1:off,2:off,3:off,4:off,5:off")), "Now Playing only");
    }
}
