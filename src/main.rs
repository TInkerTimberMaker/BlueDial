//! Blue Dial: a native touch front end for headless Plexamp.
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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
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
const VU_FAVORITES: &str = "vu-favorites";
const CARDS_KEY: &str = "cards";
/// The cards that can sit beside Now Playing: (number in the UI, name, short name, what it is).
const CARDS: &[(i32, &str, &str, &str)] = &[
    (1, "Up next and Related", "Up next", "A small player beside the queue and related songs"),
    (2, "Jukebox", "Jukebox", "The code guests scan to add songs and vote"),
    (3, "Meters", "Meters", "Needles and LED lamps that follow the sound"),
    (4, "Equalizer", "Equalizer", "Ten faders that shape the sound"),
    (5, "Stats", "Stats", "Play counts and the numbers behind the song"),
];
/// Blue Dial Studio's meters card is its Visualizers: the same card 3 under another name.
const STUDIO_CARDS: &[(i32, &str, &str, &str)] = &[(3, "Visualizers", "Visualizers", "Meters, scopes, light shows and favorites")];

/// A card's (name, short name, what it is) as the theme in use words them.
fn card_words(id: i32, studio: bool) -> Option<(&'static str, &'static str, &'static str)> {
    let named = |cards: &'static [(i32, &'static str, &'static str, &'static str)]| cards.iter().find(|card| card.0 == id).map(|card| (card.1, card.2, card.3));
    named(if studio { STUDIO_CARDS } else { &[] }).or_else(|| named(CARDS))
}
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
            ("blue-dial-studio", "Blue Dial Studio", "Studio equipment: recessed glass, seated keys and lit indicators on one brushed plate"),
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
    ("precacheNetworkSpeed", "Network speed limit", false),
    ("cacheSize", "Cache size", false),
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
                    ui.set_bt_audio(state.devices.iter().any(|device| device.connected && device.audio));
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
                    // The meters card is named for the theme.
                    show_cards(&ui, &saved_cards());
                }
                return;
            }
            drop(library.send(LibraryRequest::SetSetting { key: key.to_string(), value: value.to_string() }))
        }
    });
    apply_local_settings(&ui);
    ui.set_spectrum(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.set_spectrum_peaks(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    // Blue Dial Studio flips Endless queue in place, and says beneath its name what On does.
    if let Some((_, _, choices)) = local_setting(ENDLESS_KEY) {
        ui.set_endless_detail(choices[0].2.into());
    }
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
    ui.on_tag_total(|count, name, folders| tag_total(count.max(0) as usize, &name, folders).into());
    ui.on_middle(|name, share| middle(&name, share).into());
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
    // Which of its faces the meters card last showed: three in most themes, the ready
    // instruments of the Visualizers in Blue Dial Studio. A theme without the saved one
    // shows another (see `view_shown` and `vu-shown`) and leaves the saved choice alone.
    ui.set_vu_view(saved_view(&std::fs::read_to_string(local_setting_file(VU_VIEW)).unwrap_or_default()));
    // The Visualizers: the catalog, and the instruments starred, in the order starred.
    let favorites = std::rc::Rc::new(std::cell::RefCell::new(parse_favorites(&std::fs::read_to_string(local_setting_file(VU_FAVORITES)).unwrap_or_default())));
    ui.set_visualizers(ModelRc::new(VecModel::from(catalog_rows(&favorites.borrow()))));
    show_favorites(&ui, &favorites.borrow());
    ui.on_vis_toggle({
        let (weak, favorites) = (ui.as_weak(), favorites.clone());
        move |id| {
            let mut favorites = favorites.borrow_mut();
            if !toggle_favorite(&mut favorites, id) {
                return;
            }
            save_local_choice(VU_FAVORITES, &favorites_text(&favorites));
            if let Some(ui) = weak.upgrade() {
                // The row is changed where it is, so the gallery keeps its tiles and its place.
                let rows = ui.get_visualizers();
                if let Some(mut row) = rows.row_data(id as usize) {
                    row.favorite = favorites.contains(&id);
                    rows.set_row_data(id as usize, row);
                }
                show_favorites(&ui, &favorites);
            }
        }
    });
    ui.on_vis_next({
        let (weak, favorites) = (ui.as_weak(), favorites.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let next = next_view(ui.get_vu_shown(), &ready_favorites(&favorites.borrow()), ui.get_vis_star_cycle());
            // Only a choice that is new is written.
            if next != ui.get_vu_view() {
                ui.set_vu_view(next);
                save_local_choice(VU_VIEW, &next.to_string());
            }
        }
    });
    ui.set_tube_levels(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.set_tube_peaks(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.set_pointer_places(ModelRc::new(VecModel::from(vec![0.0f32; vu::BARS])));
    ui.set_reels(ModelRc::new(VecModel::from(vu::reels(0.0, 1.0).map(reel_side).to_vec())));
    ui.set_reel_digits(ModelRc::new(VecModel::from(vec![0; 4])));
    ui.set_chart_ink(ModelRc::new(VecModel::from(vec![slint::SharedString::new(); 4])));
    ui.set_chart_pens(ModelRc::new(VecModel::from(vec![chart_pen(0, None), chart_pen(1, None)])));
    ui.set_fall_traces(ModelRc::new(VecModel::from(vec![slint::SharedString::new(); vu::Waterfall::ROWS])));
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
/// The meters card has `PLAIN_VIEWS` views outside Blue Dial Studio: 0 needles over bars,
/// 1 needles alone, 2 bars alone. Studio has the Visualizers' instruments instead, 1 to 14
/// (see `INSTRUMENTS`); 0 is kept for the other themes' mixed view and is never one of them.
/// A saved view is any of 0 to 14: `SAVED_VIEWS` is one past the last.
const SAVED_VIEWS: i32 = 15;
const PLAIN_VIEWS: i32 = 3;
/// Until a view is chosen, or when the saved one cannot be shown: the large needles
/// over the left and right lamp strips (Classic VU).
const USUAL_VIEW: i32 = 1;

/// The Visualizers' families in the gallery's order; the last holds whatever is starred.
const FAMILIES: &[&str] = &["Meters", "Analyzers", "Oscilloscopes", "Light Shows", "Mechanical", "Favorites"];
const FAVORITES_FAMILY: i32 = 5;

/// One instrument of Blue Dial Studio's Visualizers card.
struct Instrument {
    /// Saved and never changed, whatever order the gallery shows.
    id: i32,
    name: &'static str,
    /// Its place in `FAMILIES`, and its turn among that family's instruments in the gallery.
    family: i32,
    turn: i32,
    /// Built and drawn in ui/app.slint. Only these are shown, in the gallery and by a tap.
    ready: bool,
}

/// The one catalog of instruments. To bring one in: draw its view and its thumbnail in
/// ui/app.slint, then set `ready` here.
const INSTRUMENTS: &[Instrument] = &[
    Instrument { id: 1, name: "Classic VU", family: 0, turn: 0, ready: true },
    Instrument { id: 2, name: "LED Spectrum", family: 1, turn: 0, ready: true },
    Instrument { id: 3, name: "Amber VU", family: 0, turn: 1, ready: true },
    Instrument { id: 4, name: "Stereo Scope", family: 2, turn: 0, ready: true },
    Instrument { id: 5, name: "Color Organ", family: 3, turn: 0, ready: true },
    Instrument { id: 6, name: "Spectrum Waterfall", family: 1, turn: 2, ready: true },
    Instrument { id: 7, name: "Nixie Tubes", family: 1, turn: 1, ready: true },
    Instrument { id: 8, name: "Magic Eye", family: 2, turn: 2, ready: true },
    Instrument { id: 9, name: "Reel-to-Reel", family: 4, turn: 0, ready: true },
    Instrument { id: 10, name: "Mechanical Spectrum", family: 0, turn: 2, ready: true },
    Instrument { id: 11, name: "Persistence Scope", family: 2, turn: 1, ready: true },
    Instrument { id: 12, name: "Liquid Light", family: 3, turn: 1, ready: true },
    Instrument { id: 13, name: "VFD Dot Matrix", family: 1, turn: 3, ready: true },
    Instrument { id: 14, name: "Chart Recorder", family: 4, turn: 1, ready: true },
];

fn instrument(id: i32) -> Option<&'static Instrument> {
    INSTRUMENTS.iter().find(|instrument| instrument.id == id)
}

fn view_ready(id: i32) -> bool {
    instrument(id).is_some_and(|instrument| instrument.ready)
}

/// The saved view of the meters card: 0 to 14, anything else is the usual one.
fn saved_view(saved: &str) -> i32 {
    saved.trim().parse().ok().filter(|view| (0..SAVED_VIEWS).contains(view)).unwrap_or(USUAL_VIEW)
}

/// The view the meters card shows for a saved view. Blue Dial Studio shows an instrument
/// that is ready, and Classic VU for anything else (the other themes' mixed view 0 among
/// them); the other themes show their own three, and the usual one for an instrument.
/// (The same rule is `vu-shown` in ui/app.slint.)
fn view_shown(saved: i32, studio: bool) -> i32 {
    let has = if studio { view_ready(saved) } else { (0..PLAIN_VIEWS).contains(&saved) };
    if has { saved } else { USUAL_VIEW }
}

/// The starred instruments as saved: ids apart by commas, in the order starred. Anything
/// that is not an instrument (0 among them) is dropped, and so is a second mention.
fn parse_favorites(saved: &str) -> Vec<i32> {
    let mut favorites = Vec::new();
    for id in saved.split(|c: char| c == ',' || c.is_whitespace()).filter_map(|part| part.parse::<i32>().ok()) {
        if instrument(id).is_some() && !favorites.contains(&id) {
            favorites.push(id);
        }
    }
    favorites
}

fn favorites_text(favorites: &[i32]) -> String {
    favorites.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",")
}

/// Star an instrument, or take its star away. False if there is no such instrument.
fn toggle_favorite(favorites: &mut Vec<i32>, id: i32) -> bool {
    if instrument(id).is_none() {
        return false;
    }
    match favorites.iter().position(|starred| *starred == id) {
        Some(place) => drop(favorites.remove(place)),
        None => favorites.push(id),
    }
    true
}

/// The starred instruments that can be shown, in the order starred.
fn ready_favorites(favorites: &[i32]) -> Vec<i32> {
    favorites.iter().copied().filter(|id| view_ready(*id)).collect()
}

/// The instrument a tap on the glass goes on to. Usually the next ready one by id, the
/// first after the last. When an instrument was chosen from Favorites (`star_cycle`) and
/// two or more are starred, the next of those in the order starred; if the one showing
/// has lost its star, the first of them.
fn next_view(current: i32, favorites: &[i32], star_cycle: bool) -> i32 {
    if star_cycle && favorites.len() >= 2 {
        return match favorites.iter().position(|id| *id == current) {
            Some(place) => favorites[(place + 1) % favorites.len()],
            None => favorites[0],
        };
    }
    let mut ready: Vec<i32> = INSTRUMENTS.iter().filter(|instrument| instrument.ready).map(|instrument| instrument.id).collect();
    ready.sort_unstable();
    ready.iter().copied().find(|id| *id > current).or(ready.first().copied()).unwrap_or(USUAL_VIEW)
}

/// The catalog as the UI has it: row n is instrument n, and row 0 is no instrument.
/// `place` counts the ready instruments of the same family that come before in the gallery.
fn catalog_rows(favorites: &[i32]) -> Vec<Visualizer> {
    (0..SAVED_VIEWS)
        .map(|id| match instrument(id) {
            Some(found) => Visualizer {
                id,
                name: found.name.into(),
                family: found.family,
                place: INSTRUMENTS.iter().filter(|other| other.ready && other.family == found.family && other.turn < found.turn).count() as i32,
                ready: found.ready,
                favorite: favorites.contains(&id),
            },
            None => Visualizer { id, family: -1, ..Default::default() },
        })
        .collect()
}

/// The gallery's families with how many ready instruments each has. One with none is not
/// shown, except Favorites, which always is; `slot` is a shown family's row in the selector.
fn family_rows(favorites: &[i32]) -> Vec<VisFamily> {
    let mut slot = 0;
    FAMILIES
        .iter()
        .enumerate()
        .map(|(id, name)| {
            let id = id as i32;
            let count = if id == FAVORITES_FAMILY {
                ready_favorites(favorites).len()
            } else {
                INSTRUMENTS.iter().filter(|instrument| instrument.ready && instrument.family == id).count()
            } as i32;
            let shown = count > 0 || id == FAVORITES_FAMILY;
            let row = VisFamily { id, name: (*name).into(), count, slot, shown };
            slot += shown as i32;
            row
        })
        .collect()
}

/// Show what is starred: the Favorites family's tiles and every family's count. With fewer
/// than two starred, a tap goes round all the instruments again.
fn show_favorites(ui: &AppWindow, favorites: &[i32]) {
    let ready = ready_favorites(favorites);
    let rows = catalog_rows(favorites);
    if ready.len() < 2 {
        ui.set_vis_star_cycle(false);
    }
    ui.set_vis_favorites(ModelRc::new(VecModel::from(
        ready.iter().enumerate().map(|(place, id)| Visualizer { place: place as i32, ..rows[*id as usize].clone() }).collect::<Vec<_>>(),
    )));
    ui.set_vis_families(ModelRc::new(VecModel::from(family_rows(favorites))));
}

/// How large the stereo scope draws the sound. The meters' gain brings music up to
/// needle height, which would send a wave's peaks well off the tube; this brings
/// them back to about its edge. It is the same for both channels.
const SCOPE_TRIM: f32 = 0.55;
/// The scope's tube, in pixels: full scale of one channel alone reaches this far from the centre.
const SCOPE_REACH: f32 = 125.0;
const SCOPE_RADIUS: f32 = 179.0;
/// Half the height of a side trace.
const SCOPE_SWING: f32 = 63.0;
/// How many samples the figure on the tube joins up: 16 ms.
const SCOPE_FIGURE: usize = 512;
/// The tube's glow: this many earlier figures linger, none older than this.
const SCOPE_TRAIL: usize = 4;
const SCOPE_LINGER: Duration = Duration::from_millis(190);
/// A wave has to dip this far below zero before its climb back counts as a place to lock on.
const SCOPE_LOCK: f32 = 0.02;

/// Where one moment of the two channels falls on the scope's tube, from its centre:
/// across by their difference, up (so negative) by their sum. The same sound in both
/// is a point on the upright line; one the reverse of the other, on the level line.
fn scope_point(left: f32, right: f32) -> (f32, f32) {
    (SCOPE_REACH * SCOPE_TRIM * (left - right), -SCOPE_REACH * SCOPE_TRIM * (left + right))
}

/// The figure the latest pairs draw on the tube, as the points of a path in a square
/// two radii wide. Empty when there is nothing to draw.
fn scope_figure(pairs: &[[f32; 2]]) -> String {
    use std::fmt::Write;
    let mut path = String::with_capacity(SCOPE_FIGURE * 13);
    for (index, pair) in pairs[pairs.len().saturating_sub(SCOPE_FIGURE)..].iter().enumerate() {
        let (x, y) = scope_point(pair[0], pair[1]);
        // The tube's edge cuts the figure off; this only keeps wild numbers out of the path.
        let (x, y) = (x.clamp(-2.0 * SCOPE_RADIUS, 2.0 * SCOPE_RADIUS), y.clamp(-2.0 * SCOPE_RADIUS, 2.0 * SCOPE_RADIUS));
        let _ = write!(path, "{}{:.1} {:.1}", if index == 0 { "M" } else { "L" }, SCOPE_RADIUS + x, SCOPE_RADIUS + y);
    }
    path
}

/// One channel against time for the side of the scope, held still on a climb through
/// zero: 448 samples half a pixel apart, in a box 224 wide and 126 high.
fn scope_trace(pairs: &[[f32; 2]], side: usize) -> String {
    use std::fmt::Write;
    let samples: Vec<f32> = pairs.iter().map(|pair| pair[side] * SCOPE_TRIM).collect();
    let Some(start) = vu::locked(&samples, vu::TRACE, SCOPE_LOCK * SCOPE_TRIM) else {
        return scope_rest();
    };
    let mut path = String::with_capacity(vu::TRACE * 12);
    for (index, sample) in samples[start..start + vu::TRACE].iter().enumerate() {
        let _ = write!(path, "{}{:.1} {:.1}", if index == 0 { "M" } else { "L" }, index as f32 / 2.0, SCOPE_SWING - SCOPE_SWING * sample.clamp(-1.0, 1.0));
    }
    path
}

/// A side trace with nothing to show: a level line.
fn scope_rest() -> String {
    format!("M0 {SCOPE_SWING} L{} {SCOPE_SWING}", vu::TRACE / 2)
}

/// One row of the spectrum waterfall as a path in the 880 by 395 instrument area:
/// `age` is how many tenths of a second ago it was heard. Older rows are drawn higher,
/// narrower and lower, as if further away; the line is smoothed between the middles of
/// neighbouring bands only, and starts and ends on its own baseline.
fn fall_trace(row: &[f32; vu::BARS], age: usize) -> String {
    use std::fmt::Write;
    let depth = age as f32 / (vu::Waterfall::ROWS - 1) as f32;
    let (half, base, tall) = (376.0 * (1.0 - 0.28 * depth), 343.0 - 217.0 * depth, 126.0 - 50.0 * depth);
    let (left, step) = (440.0 - half, half / vu::BARS as f32);
    let mut path = String::with_capacity(40 * vu::BARS + 32);
    let _ = write!(path, "M{left:.1} {base:.1}");
    let mut last = base;
    for (band, value) in row.iter().enumerate() {
        let (x, y) = (left + step * (2 * band + 1) as f32, base - value.clamp(0.0, 1.0) * tall);
        let _ = write!(path, "C{0:.1} {last:.1} {0:.1} {y:.1} {x:.1} {y:.1}", x - step);
        last = y;
    }
    let _ = write!(path, "L{:.1} {base:.1}", 440.0 + half);
    path
}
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
    // A tune that has taken too long is called off. Its number is no longer the latest, so
    // whatever it was waiting for starts nothing when it arrives; the static stops and the
    // music that was turned down for it comes back.
    ui.on_tuner_timed_out({
        let (weak, parts) = (ui.as_weak(), parts.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            // A station that is on and was only fetching its next programme plays on.
            if tuner_playing(&ui) {
                return;
            }
            parts.latest.fetch_add(1, Ordering::SeqCst);
            let mut state = parts.state.lock().unwrap();
            state.tuned = None;
            state.ends = None;
            show_presets(&ui, &state);
            ui.set_tuner_signal(0);
            ui.set_tuner_idle("Couldn\u{2019}t tune in. Try again.".into());
            parts.hiss.set(0.0);
            parts.duck.set(1.0);
        }
    });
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

/// One entry of a most-played list as Blue Dial Studio shows it: every part the
/// server gave, in words where it is a length or a date, and empty where it gave none.
fn played_row(entry: &plexamp::Played, now: i64) -> PlayedRow {
    PlayedRow {
        title: entry.title.as_str().into(),
        artist: entry.artist.as_str().into(),
        album: entry.album.as_str().into(),
        rating_key: entry.rating_key.as_str().into(),
        length: if entry.duration_ms > 0 { clock(entry.duration_ms).into() } else { Default::default() },
        last: if entry.last_played > 0 { ago(entry.last_played, now).into() } else { Default::default() },
        plays: grouped(entry.plays).into(),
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
            // the equalizer switched on, a moderate volume and room to fetch large
            // recordings, unless the faders have been moved already.
            let started = local_setting_file(EQ_STARTED);
            if let Some(first) = eq_to_start(&levels, started.exists()) {
                if client.set_setting("equalizerValues", &eq_text(&first)).is_ok() {
                    levels = first.to_vec();
                    on = on || client.set_setting("equalizer", "true").is_ok();
                    let _ = client.playback("setParameters", &[("volume", FIRST_VOLUME.to_string())]);
                    // Plexamp fetches music at no more than 5 Mbps to begin with, which is
                    // less than a 24-bit 192 kHz recording needs to play without gaps.
                    if settings["precacheNetworkSpeed"].as_i64() == Some(5) {
                        let _ = client.set_setting("precacheNetworkSpeed", "50");
                    }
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

/// A picture being put together: four bytes a pixel, the colours already multiplied by
/// their alpha so one can be laid over another with a single sum.
#[derive(Clone)]
struct Glass {
    width: usize,
    height: usize,
    pixels: Vec<[u8; 4]>,
}

impl Glass {
    fn clear(width: usize, height: usize) -> Self {
        Self { width, height, pixels: vec![[0; 4]; width * height] }
    }

    /// One of the program's own PNG pictures.
    fn decode(png: &[u8]) -> Self {
        let decoded = image::load_from_memory(png).expect("a picture built into the program").to_rgba8();
        let pixels = decoded
            .pixels()
            .map(|pixel| {
                let [red, green, blue, alpha] = pixel.0;
                let scaled = |colour: u8| ((colour as u32 * alpha as u32 + 127) / 255) as u8;
                [scaled(red), scaled(green), scaled(blue), alpha]
            })
            .collect();
        Self { width: decoded.width() as usize, height: decoded.height() as usize, pixels }
    }

    /// Lay `over` on this with its top left corner at (`x`, `y`), which need not fall on
    /// whole pixels: between them it is spread over its neighbours. For making the cached
    /// pieces; `lay` is the quick one.
    fn stamp(&mut self, over: &Glass, x: f32, y: f32) {
        let (left, top) = (x.floor(), y.floor());
        let (across, down) = (x - left, y - top);
        let at = |column: isize, row: isize| -> [f32; 4] {
            if column < 0 || row < 0 || column >= over.width as isize || row >= over.height as isize {
                return [0.0; 4];
            }
            over.pixels[row as usize * over.width + column as usize].map(|part| part as f32)
        };
        for row in 0..=over.height as isize {
            for column in 0..=over.width as isize {
                let (to_x, to_y) = (left as isize + column, top as isize + row);
                if to_x < 0 || to_y < 0 || to_x >= self.width as isize || to_y >= self.height as isize {
                    continue;
                }
                let (a, b, c, d) = (at(column - 1, row - 1), at(column, row - 1), at(column - 1, row), at(column, row));
                let source: [f32; 4] = std::array::from_fn(|part| {
                    (a[part] * across + b[part] * (1.0 - across)) * down + (c[part] * across + d[part] * (1.0 - across)) * (1.0 - down)
                });
                if source[3] <= 0.0 {
                    continue;
                }
                let under = &mut self.pixels[to_y as usize * self.width + to_x as usize];
                for part in 0..4 {
                    under[part] = (source[part] + under[part] as f32 * (1.0 - source[3] / 255.0)).round().min(255.0) as u8;
                }
            }
        }
    }

    /// Lay the rows of `over` from `first` down on this, its top left corner at the whole pixel (`x`, `y`).
    fn lay(&mut self, over: &Glass, x: usize, y: usize, first: usize) {
        for row in first..over.height.min(self.height.saturating_sub(y)) {
            let width = over.width.min(self.width.saturating_sub(x));
            let source = &over.pixels[row * over.width..row * over.width + width];
            let under = &mut self.pixels[(y + row) * self.width + x..(y + row) * self.width + x + width];
            for (under, source) in under.iter_mut().zip(source) {
                if source[3] == 0 {
                    continue;
                }
                let keep = 255 - source[3] as u32;
                for part in 0..4 {
                    under[part] = (source[part] as u32 + (under[part] as u32 * keep + 127) / 255).min(255) as u8;
                }
            }
        }
    }

    fn picture(&self) -> Pixels {
        Pixels::clone_from_slice(self.pixels.as_flattened(), self.width as u32, self.height as u32)
    }
}

/// The VFD dot matrix's cells, drawn here rather than as 2048 elements: one picture of the
/// part of the instrument area the cells and their glow can reach, made again only when a
/// column's height or a peak mark's row changes. The unlit array and a lit column of each
/// height (so the glow at its top is whole) are made once.
struct Matrix {
    unlit: Glass,
    /// A column with 0 to 32 cells lit: 35 wide, from the top of the highest cell's glow down.
    columns: Vec<Glass>,
    /// The peak mark, for a row whose top edge is on a whole pixel and for one half a pixel down.
    marks: [Glass; 2],
    /// Each column's peak mark, in rows, and how long it still hangs before it falls
    /// `vu::CELL_FALL` rows a second.
    holds: [f32; vu::COLUMNS],
    hangs: [f32; vu::COLUMNS],
    /// The heights and peak rows of the picture last made.
    drawn: Option<([u8; vu::COLUMNS], [u8; vu::COLUMNS])>,
}

impl Matrix {
    /// Where the picture sits in the 880 by 395 instrument area, and its size: from the
    /// leftmost peak mark's glow to the rightmost, the highest mark to the lowest.
    const AT: (usize, usize) = (9, 38);
    const SIZE: (usize, usize) = (862, 308);
    /// Cell (0, 0), bottom left, is centred on (30.5, 323.5); columns are 13 apart and rows 8.5.
    const PITCH: (f32, f32) = (13.0, 8.5);
    /// A lit column's picture starts this far down the instrument area.
    const COLUMN_TOP: usize = 41;

    fn new() -> Self {
        let off = Glass::decode(include_bytes!("../ui/studio/vfd-off.png"));
        let on = Glass::decode(include_bytes!("../ui/studio/vfd-on.png"));
        let peak = Glass::decode(include_bytes!("../ui/studio/vfd-peak.png"));
        let mut unlit = Glass::clear(Self::SIZE.0, Self::SIZE.1);
        for column in 0..vu::COLUMNS {
            for row in 0..vu::CELLS {
                // The unlit cell's picture is 14 by 10 about its centre.
                unlit.stamp(&off, 30.5 - 7.0 + Self::PITCH.0 * column as f32 - Self::AT.0 as f32, 323.5 - 5.0 - Self::PITCH.1 * row as f32 - Self::AT.1 as f32);
            }
        }
        // The lit cell's picture is 35 by 38 about its centre, glow and all.
        let mut columns = vec![Glass::clear(on.width, 323 + 19 + 1 - Self::COLUMN_TOP)];
        for cells in 1..=vu::CELLS {
            let mut column = columns[cells - 1].clone();
            column.stamp(&on, 0.0, 323.5 - 19.0 - Self::PITCH.1 * (cells - 1) as f32 - Self::COLUMN_TOP as f32);
            columns.push(column);
        }
        let mut marks = [Glass::clear(peak.width, peak.height + 1), Glass::clear(peak.width, peak.height + 1)];
        marks[0].stamp(&peak, 0.0, 0.0);
        marks[1].stamp(&peak, 0.0, 0.5);
        Self { unlit, columns, marks, holds: [0.0; vu::COLUMNS], hangs: [0.0; vu::COLUMNS], drawn: None }
    }

    /// All dark, the peak marks gone.
    fn reset(&mut self) {
        self.holds = [0.0; vu::COLUMNS];
        self.hangs = [0.0; vu::COLUMNS];
        self.drawn = None;
    }

    /// The array with nothing lit.
    fn rest(&self) -> Pixels {
        self.unlit.picture()
    }

    /// `secs` more have passed with the bands at `bands`: the picture, if it has changed.
    fn step(&mut self, secs: f32, bands: &[f32; vu::BARS]) -> Option<Pixels> {
        let (mut cells, mut tops) = ([0u8; vu::COLUMNS], [0u8; vu::COLUMNS]);
        for column in 0..vu::COLUMNS {
            cells[column] = vu::matrix_cells(bands, column) as u8;
            vu::hung(&mut self.holds[column], &mut self.hangs[column], cells[column] as f32, secs, vu::CELL_FALL);
            tops[column] = self.holds[column].round() as u8;
        }
        if self.drawn == Some((cells, tops)) {
            return None;
        }
        self.drawn = Some((cells, tops));
        let mut glass = self.unlit.clone();
        for (column, lit) in cells.iter().enumerate() {
            if *lit > 0 {
                // Nothing of the column's picture is above its highest cell's glow.
                let first = (323.5 - 19.0 - Self::PITCH.1 * (*lit - 1) as f32).floor() as usize - Self::COLUMN_TOP;
                glass.lay(&self.columns[*lit as usize], 13 + 13 * column - Self::AT.0, Self::COLUMN_TOP - Self::AT.1, first);
            }
        }
        // The marks go over the columns: 43 square about the centre of row `top` - 1.
        for (column, top) in tops.iter().enumerate() {
            if *top > 0 {
                let y = 323.5 - 21.5 - Self::PITCH.1 * (*top - 1) as f32;
                glass.lay(&self.marks[if y.fract() == 0.0 { 0 } else { 1 }], 9 + 13 * column - Self::AT.0, y.floor() as usize - Self::AT.1, 0);
            }
        }
        Some(glass.picture())
    }
}

/// One reel of the tape deck as ui/app.slint is given it.
fn reel_side(reel: vu::Reel) -> ReelSide {
    let [span_x, span_y, span_length, span_turn] = reel.span;
    ReelSide { radius: reel.radius, turn: reel.turn, span_x, span_y, span_length, span_turn }
}

/// One pen of the chart recorder writing `levels` (decibels), or at the foot of its travel.
fn chart_pen(side: usize, levels: Option<[f32; 2]>) -> ChartPen {
    let pen = vu::pen(side, vu::nib_y(side, levels.map_or(-36.0, |levels| levels[side])));
    ChartPen { nib: pen.nib, elbow_x: pen.elbow.0, elbow_y: pen.elbow.1, upper: pen.upper, lower: pen.lower }
}

/// The paper's window in the chart recorder starts here in the instrument area; the ink
/// is drawn within it.
const CHART_WINDOW: (f32, f32) = (35.0, 15.0);
/// The paper repeats every 320 px, and a roller (10 px in radius, 32 pictures to a turn)
/// rolls with it.
const CHART_TILE: f64 = 320.0;
const CHART_ROLLER: f64 = 10.0;

/// One channel's line on the chart, as two paths within the paper's window: the whole
/// line, and again just the stretches where the pen hardly moved up or down, which are
/// drawn wider, as ink pools where a pen dwells.
fn chart_ink(chart: &vu::Chart, side: usize) -> [String; 2] {
    use std::fmt::Write;
    let (mut line, mut pooled) = (String::with_capacity(chart.marks().len() * 12), String::new());
    let mut before: Option<(f32, f32)> = None;
    let mut dwelling = false;
    for (back, levels) in chart.marks() {
        let (x, y) = (vu::NIB_X - CHART_WINDOW.0 - back, vu::nib_y(side, levels[side]) - CHART_WINDOW.1);
        let _ = write!(line, "{}{x:.1} {y:.1}", if before.is_none() { "M" } else { "L" });
        match before {
            Some((before_x, before_y)) if (y - before_y).abs() < 0.9 => {
                if !dwelling {
                    let _ = write!(pooled, "M{before_x:.1} {before_y:.1}");
                }
                let _ = write!(pooled, "L{x:.1} {y:.1}");
                dwelling = true;
            }
            _ => dwelling = false,
        }
        before = Some((x, y));
    }
    [line, pooled]
}

/// How often the liquid light is drawn again. (The worker looks every `METER_FRAME`, so
/// this is kept to a whole number of those.) Its size is `vu::LIQUID_SIZE`.
const LIQUID_EVERY: Duration = Duration::from_millis(40);
/// Where the liquid light's drifting starts: the study's own starting time.
const LIQUID_START: f32 = 1.3;

/// What one of the later instruments (7 the Nixie tubes, 8 the magic eye, 9 the tape deck,
/// 10 the mechanical spectrum, 11 the persistence scope, 12 the liquid light, 13 the dot
/// matrix, 14 the chart recorder) is to show next.
enum Staged {
    /// Both reels, the counter's four digits, and whether the tape is running.
    Reels([vu::Reel; 2], [i32; 4], bool),
    /// The scope's lines as a picture of light (`vu::Persistence`), or none for a dark screen.
    Sweeps(Option<Pixels>),
    Liquid(Pixels),
    /// How far the paper has moved along its repeat (px), which picture of the rollers,
    /// the four paths of ink (see `chart_ink`, left then right), and what the pens write.
    Chart(f32, i32, [String; 4], Option<[f32; 2]>),
    /// The glow in each tube and its peak mark, 0 to 1.
    Tubes([f32; vu::BARS], [f32; vu::BARS]),
    /// Each eye's half gap, in radians.
    Eye([f32; 2]),
    /// Where each pointer is on its scale, 0 to 1.
    Pointers([f32; vu::BARS]),
    Matrix(Pixels),
}

/// The Nixie tubes' peak marks drift down this much of the scale a second, with no hang:
/// slower than the other spectrums', which suits them.
const TUBE_PEAK_FALL: f32 = 0.18;

fn meter_worker(config: Config, ui: Weak<AppWindow>, music: attractor::Shared) {
    let mut client = Client::new(config);
    let showing = Arc::new(AtomicBool::new(false));
    let live: vu::Shared = Arc::default();
    // Blue Dial Studio's further views of the meters card: which one is showing (3 the amber
    // needles, 4 the scope, 5 the colour organ, 6 the waterfall, 7 the Nixie tubes, 8 the
    // magic eye, 9 the tape deck, 10 the mechanical spectrum, 11 the persistence scope, 12 the
    // liquid light, 13 the dot matrix, 14 the chart recorder), or -1. Their extra work is
    // only done while they show, and they are never given the stored curve: with no sound
    // heard they rest.
    let further = Arc::new(AtomicI32::new(-1));
    let scope: vu::SharedScope = Arc::default();
    // How many of each block's pairs of samples a scope wants kept: none, or as many as it shows.
    let scope_wanted = Arc::new(AtomicUsize::new(0));
    {
        let (live, scope, showing, scope_wanted) = (live.clone(), scope.clone(), showing.clone(), scope_wanted.clone());
        thread::spawn(move || vu::worker(live, scope, showing, scope_wanted));
    }
    // The scope: the block last drawn, the figures before it (newest first, with when each was drawn)
    // and whether it is drawn at rest.
    let mut scope_block = 0u64;
    let mut scope_now = String::new();
    let mut scope_trail: std::collections::VecDeque<(Instant, String)> = std::collections::VecDeque::new();
    let mut scope_resting = false;
    // The waterfall, and which listening its rows belong to.
    let mut falls = vu::Waterfall::default();
    let mut falls_session = 0u32;
    // The later instruments. Each moves only while it is the one on the glass, by the time
    // that has really passed, and is put back to rest when another takes its place.
    let mut staged_view = -1;
    let mut staged_at = Instant::now();
    let mut staged_session = 0u32;
    let mut tube_peaks = [0.0f32; vu::BARS];
    let mut pointers = vu::Pointers::default();
    let mut matrix = Matrix::new();
    // The unlit array is there from the start, so the instrument never comes up bare.
    let mut matrix_first = Some(matrix.rest());
    // The tape deck: what was last sent, so nothing is sent while the tape stands still.
    let mut reels_sent: Option<([vu::Reel; 2], [i32; 4], bool)> = None;
    // The persistence scope's sweeps. Its own, apart from the stereo scope's figures above.
    let mut sweeps = vu::Persistence::new();
    // The liquid light: its field, how far its drifting has got, and the bands it was last drawn with.
    let mut liquid = vu::Liquid::new(vu::LIQUID_SIZE.0, vu::LIQUID_SIZE.1);
    let mut liquid_time = LIQUID_START;
    let mut liquid_drawn: Option<(Instant, [f32; vu::BARS])> = None;
    // The chart recorder: its paper, the block of sound last written on it, and what was last sent.
    let mut chart = vu::Chart::default();
    let mut chart_block: Option<Instant> = None;
    let mut chart_sent: Option<(f64, Option<[f32; 2]>)> = None;
    // Where the song was the last time round, to tell a move through it from playing on.
    let mut tape_before = (String::new(), 0.0f64);
    let demo = std::env::var_os("FACEPLATE_VU_DEMO").is_some();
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
        let latest = *live.lock().unwrap();
        let real = Some(latest).filter(|level| on && level.heard.is_some_and(|when| when.elapsed() < Duration::from_secs(1)));
        let view = if on { further.load(Ordering::Relaxed) } else { -1 };
        scope_wanted.store(match view { 4 => vu::PAIRS, 11 => vu::SWEEP_PAIRS, _ => 0 }, Ordering::Relaxed);
        // Where the song is, for the tape deck and the chart: the player's last word and the
        // time since, as the loudness curve above is read.
        let (tape_at, tape_long, tape_runs) = if demo && now.track.is_empty() {
            // Development only (FACEPLATE_VU_DEMO with no song): a made-up place in a made-up song.
            (226.0 + started.elapsed().as_secs_f64(), 254.0, true)
        } else {
            let at = (now.position_ms + if now.playing { now.at.elapsed().as_millis() as i64 } else { 0 }).max(0) as f64 / 1000.0;
            let long = now.duration_ms as f64 / 1000.0;
            (if long > 0.0 { at.min(long) } else { at }, long, now.playing)
        };
        let tape_said = tape_at;
        // ---- The stereo scope: a new figure for each new block, the last few lingering.
        let mut scope_drawn: Option<[String; 4]> = None;
        if view == 4 {
            let fresh = real.and_then(|_| {
                let scope = scope.lock().unwrap();
                let new = scope.block != scope_block && scope.taken.is_some_and(|when| when.elapsed() < SCOPE_LINGER) && !scope.pairs.is_empty();
                new.then(|| {
                    scope_block = scope.block;
                    [scope_figure(&scope.pairs), scope_trace(&scope.pairs, 0), scope_trace(&scope.pairs, 1)]
                })
            });
            let before = scope_trail.len();
            scope_trail.retain(|(when, _)| when.elapsed() < SCOPE_LINGER);
            if real.is_none() {
                // Nothing heard: no figure, no afterglow, level lines at the sides. Sent once.
                scope_trail.clear();
                scope_now.clear();
                if !scope_resting {
                    scope_resting = true;
                    scope_drawn = Some([String::new(), String::new(), scope_rest(), scope_rest()]);
                }
            } else if let Some([figure, left, right]) = fresh {
                scope_resting = false;
                if !scope_now.is_empty() {
                    scope_trail.push_front((Instant::now(), std::mem::take(&mut scope_now)));
                    scope_trail.truncate(SCOPE_TRAIL);
                }
                scope_now = figure;
                let trail = scope_trail.iter().map(|(_, figure)| figure.as_str()).collect::<String>();
                scope_drawn = Some([scope_now.clone(), trail, left, right]);
            } else if scope_trail.len() != before {
                // No new block this time round, but an old figure has faded.
                let trail = scope_trail.iter().map(|(_, figure)| figure.as_str()).collect::<String>();
                scope_drawn = Some([scope_now.clone(), trail, String::new(), String::new()]);
            }
        } else if !scope_trail.is_empty() || !scope_now.is_empty() || scope_resting {
            // Away from the scope: it starts clean next time.
            scope_trail.clear();
            scope_now.clear();
            scope_resting = false;
        }
        // ---- The waterfall: a row every tenth of a second by its own clock.
        let mut falls_drawn: Option<Vec<String>> = None;
        if on {
            // Another listening (the recorder started again, or the sound goes out another way),
            // or the music plays and the recorder has gone quiet altogether: the rows are of no use.
            let lost = now.playing && !latest.arrived.is_some_and(|when| when.elapsed() < Duration::from_secs(4));
            let mut changed = false;
            if latest.session != falls_session || lost {
                falls_session = latest.session;
                changed = falls.clear();
            }
            if view == 6 {
                changed |= falls.tick(Instant::now(), real.map(|level| level.bars));
            }
            if changed {
                // Oldest first, as they are drawn; the places with no row yet are empty.
                let mut traces = vec![String::new(); vu::Waterfall::ROWS - falls.rows().len()];
                traces.extend(falls.rows().enumerate().rev().map(|(age, row)| fall_trace(row, age)));
                falls_drawn = Some(traces);
            }
        }
        for (side, (needle, wander)) in needles.iter_mut().enumerate() {
            dice = dice.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let roll = (dice >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
            *wander += (roll - *wander) * 0.12;
            let own = match real {
                Some(level) => vu::needle(if side == 0 { level.left } else { level.right }),
                // The further views show the sound itself or nothing.
                None if view >= PLAIN_VIEWS => 0.0,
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
        // ---- The later instruments: only the one on the glass is worked out and sent.
        let passed = staged_at.elapsed().as_secs_f32();
        staged_at = Instant::now();
        let mut staged: [Option<Staged>; 2] = [matrix_first.take().map(Staged::Matrix), None];
        if view != staged_view || latest.session != staged_session {
            // Another instrument, the gallery, or another listening: what was held is of no use.
            if view != staged_view {
                staged[0] = match staged_view {
                    7 => Some(Staged::Tubes([0.0; vu::BARS], [0.0; vu::BARS])),
                    8 => Some(Staged::Eye([vu::eye_half_gap(0.0); 2])),
                    10 => Some(Staged::Pointers([0.0; vu::BARS])),
                    11 => Some(Staged::Sweeps(None)),
                    13 => Some(Staged::Matrix(matrix.rest())),
                    14 => Some(Staged::Chart(0.0, 0, Default::default(), None)),
                    _ => staged[0].take(),
                };
                pointers.reset();
                // The tape deck and the liquid light hold nothing of the sound: they are
                // only made to draw themselves afresh when they come back.
                (reels_sent, liquid_drawn) = (None, None);
            }
            tube_peaks = [0.0; vu::BARS];
            matrix.reset();
            sweeps.reset();
            chart.clear();
            (chart_block, chart_sent) = (None, None);
            (staged_view, staged_session) = (view, latest.session);
        }
        // Another song, or another place in this one than playing on would have reached.
        // The player's word is too rough to turn a reel by, so they keep a clock of their own.
        let (mut tape_at, mut moved) = vu::steady(tape_before.1, tape_at, passed as f64, tape_runs);
        if tape_before.0 != now.track {
            tape_before.0 = now.track.clone();
            // The next song is written straight on after the last: the paper is not changed.
            (tape_at, moved) = (tape_said, false);
        }
        if tape_long > 0.0 {
            tape_at = tape_at.min(tape_long);
        }
        tape_before.1 = tape_at;
        match view {
            7 => {
                // The glow follows the bars; a tube under a hundredth is dark anyway.
                let glow = bars.map(|bar| if bar < 0.004 { 0.0 } else { bar });
                for (peak, level) in tube_peaks.iter_mut().zip(glow) {
                    *peak = level.max(*peak - TUBE_PEAK_FALL * passed);
                }
                staged[1] = Some(Staged::Tubes(glow, tube_peaks));
            }
            // The eyes close as the needles rise; with no sound the needles rest and the eyes are open.
            8 => staged[1] = Some(Staged::Eye([vu::eye_half_gap(needles[0].0), vu::eye_half_gap(needles[1].0)])),
            10 => {
                // The pointers' own weight is all the smoothing they get.
                pointers.advance(passed, &real.map_or([0.0; vu::BARS], |level| level.bars));
                staged[1] = Some(Staged::Pointers(pointers.shown()));
            }
            13 => staged[1] = matrix.step(passed, &bars).map(Staged::Matrix),
            9 => {
                // The deck follows the player whether or not the sound can be heard; with no
                // song at all it stands with a full reel of tape. Its small meter is the needles.
                let (at, long) = if now.track.is_empty() && !demo { (0.0, 1.0) } else { (tape_at, tape_long) };
                let shown = (vu::reels(at, long), vu::counter(at), tape_runs);
                if reels_sent != Some(shown) {
                    reels_sent = Some(shown);
                    staged[1] = Some(Staged::Reels(shown.0, shown.1, shown.2));
                }
            }
            11 => {
                if sweeps.due(passed) {
                    // The latest block of sound, each channel from its own rising edge; with
                    // none heard, or none lately, the level line.
                    let fresh = real.and_then(|_| {
                        let scope = scope.lock().unwrap();
                        let lately = scope.taken.is_some_and(|when| when.elapsed() < SCOPE_LINGER);
                        lately.then(|| [0, 1].map(|side| vu::sweep(&scope.pairs, side, SCOPE_TRIM, SCOPE_LOCK))).filter(|pair| pair.iter().all(|sweep| sweep.is_some()))
                    });
                    let lines = fresh.as_ref().map_or([None, None], |pair| [pair[0].as_deref(), pair[1].as_deref()]);
                    if sweeps.push(lines) {
                        let mut pixels = Pixels::new(vu::Persistence::SIZE.0 as u32, vu::Persistence::SIZE.1 as u32);
                        sweeps.render(pixels.make_mut_bytes());
                        staged[1] = Some(Staged::Sweeps(Some(pixels)));
                    }
                }
            }
            12 => {
                // The drops drift only while sound is heard, and swell with the bars; when
                // the bars have sunk and nothing moves, the last picture stays.
                if real.is_some() {
                    liquid_time += passed;
                }
                let still = real.is_none() && liquid_drawn.is_some_and(|(_, drawn)| drawn.iter().zip(&bars).all(|(drawn, bar)| (drawn - bar).abs() < 0.002));
                if !still && !liquid_drawn.is_some_and(|(when, _)| when.elapsed() < LIQUID_EVERY) {
                    let mut pixels = Pixels::new(vu::LIQUID_SIZE.0 as u32, vu::LIQUID_SIZE.1 as u32);
                    liquid.render(liquid_time, &bars, pixels.make_mut_bytes());
                    liquid_drawn = Some((Instant::now(), bars));
                    staged[1] = Some(Staged::Liquid(pixels));
                }
            }
            14 => {
                // What is on the paper is one unbroken stretch of playing, from song to song;
                // a move within a song breaks it, and with the song playing but the recorder
                // gone quiet it is of no use either.
                let alive = latest.arrived.is_some_and(|when| when.elapsed() < Duration::from_secs(1));
                let lost = tape_runs && !latest.arrived.is_some_and(|when| when.elapsed() < Duration::from_secs(4));
                if moved || lost {
                    chart.clear();
                }
                // The paper is fed while the song plays and the sound arrives; paused, it stands.
                if tape_runs && alive {
                    chart.feed(passed as f64);
                    if latest.arrived != chart_block {
                        chart_block = latest.arrived;
                        chart.mark(latest.raw.map(vu::chart_db));
                    }
                }
                let shown = (chart.fed(), chart.latest());
                if chart_sent != Some(shown) {
                    chart_sent = Some(shown);
                    let ([left, left_pooled], [right, right_pooled]) = (chart_ink(&chart, 0), chart_ink(&chart, 1));
                    let roll = (32.0 * (chart.fed() / (std::f64::consts::TAU * CHART_ROLLER)).fract()) as i32;
                    staged[1] = Some(Staged::Chart((chart.fed() % CHART_TILE) as f32, roll, [left, left_pooled, right, right_pooled], shown.1));
                }
            }
            _ => {}
        }
        let tops = peaks.map(|(peak, _)| peak);
        let (showing, left, right, heard) = (showing.clone(), needles[0].0, needles[1].0, real.is_some());
        let further = further.clone();
        let (left_peak, right_peak) = (needle_peaks[0].0, needle_peaks[1].0);
        let sent = ui.upgrade_in_event_loop(move |ui| {
            let studio = ui.global::<Theme>().get_studio();
            let shown = view_shown(ui.get_vu_view(), studio);
            // Blue Dial Studio's Visualizers card, and whether its gallery covers the instrument.
            let card = studio && ui.get_page() == 0 && ui.get_vu_open();
            let gallery = card && ui.get_vis_gallery();
            // The bars are for the large cover and the meters card; in Studio, only for the
            // instruments made of them (the LED spectrum and the colour organ), and not
            // while the gallery is over them.
            let bars_wanted = ui.get_art_full() || if studio { card && !gallery && matches!(shown, 2 | 5) } else { ui.get_vu_open() };
            if bars_wanted && (heard || ui.get_spectrum_live()) {
                let (model, held) = (ui.get_spectrum(), ui.get_spectrum_peaks());
                for (bar, shown) in bars.iter().enumerate() {
                    model.set_row_data(bar, *shown);
                    held.set_row_data(bar, tops[bar]);
                }
            }
            // The colour organ's rings follow the bars down to dark when the sound stops.
            if view == 5 && !heard && !gallery {
                let model = ui.get_spectrum();
                for (bar, shown) in bars.iter().enumerate() {
                    let shown = if *shown < 0.004 { 0.0 } else { *shown };
                    if model.row_data(bar).is_some_and(|was| (was - shown).abs() > 0.0005) {
                        model.set_row_data(bar, shown);
                    }
                }
            }
            ui.set_spectrum_live(heard);
            // The large cover shows the meters in every theme.
            let visible = (ui.get_page() == 6 || ui.get_page() == 0 && (ui.global::<Theme>().get_meters() || ui.get_art_full() || ui.get_vu_open())) && !ui.get_idle();
            showing.store(visible, Ordering::Relaxed);
            // The scope's samples and the waterfall's rows are only asked for while their
            // instrument is the one on the glass.
            further.store(if visible && card && !gallery && shown >= PLAIN_VIEWS { shown } else { -1 }, Ordering::Relaxed);
            if let Some([figure, trail, left, right]) = scope_drawn {
                ui.set_scope_figure(figure.into());
                ui.set_scope_trail(trail.into());
                // Empty: the side traces stay as they were.
                if !left.is_empty() {
                    ui.set_scope_left(left.into());
                    ui.set_scope_right(right.into());
                }
            }
            for staged in staged.into_iter().flatten() {
                // Only what has moved is written.
                let place = |model: ModelRc<f32>, values: &[f32]| {
                    for (row, value) in values.iter().enumerate() {
                        if model.row_data(row).is_some_and(|was| (was - value).abs() > 0.0005 || (*value == 0.0 && was != 0.0)) {
                            model.set_row_data(row, *value);
                        }
                    }
                };
                match staged {
                    Staged::Tubes(levels, peaks) => {
                        place(ui.get_tube_levels(), &levels);
                        place(ui.get_tube_peaks(), &peaks);
                    }
                    Staged::Eye([left, right]) => {
                        ui.set_eye_left(left);
                        ui.set_eye_right(right);
                    }
                    Staged::Pointers(places) => place(ui.get_pointer_places(), &places),
                    Staged::Matrix(pixels) => ui.set_matrix_cells(Image::from_rgba8_premultiplied(pixels)),
                    Staged::Reels(sides, digits, running) => {
                        let (model, wheels) = (ui.get_reels(), ui.get_reel_digits());
                        for (row, side) in sides.into_iter().enumerate() {
                            let side = reel_side(side);
                            if model.row_data(row).is_some_and(|was| was != side) {
                                model.set_row_data(row, side);
                            }
                        }
                        for (row, digit) in digits.into_iter().enumerate() {
                            if wheels.row_data(row).is_some_and(|was| was != digit) {
                                wheels.set_row_data(row, digit);
                            }
                        }
                        ui.set_reel_running(running);
                    }
                    Staged::Sweeps(pixels) => ui.set_sweep_light(pixels.map(Image::from_rgba8_premultiplied).unwrap_or_default()),
                    Staged::Liquid(pixels) => ui.set_liquid_field(Image::from_rgba8(pixels)),
                    Staged::Chart(shift, roll, ink, levels) => {
                        ui.set_chart_shift(shift);
                        ui.set_chart_roll(roll);
                        let (lines, pens) = (ui.get_chart_ink(), ui.get_chart_pens());
                        for (row, path) in ink.into_iter().enumerate() {
                            if lines.row_data(row).is_some_and(|was| was.as_str() != path) {
                                lines.set_row_data(row, path.into());
                            }
                        }
                        for side in 0..2 {
                            let pen = chart_pen(side, levels);
                            if pens.row_data(side).is_some_and(|was| was != pen) {
                                pens.set_row_data(side, pen);
                            }
                        }
                    }
                }
            }
            if let Some(traces) = falls_drawn {
                let model = ui.get_fall_traces();
                for (place, trace) in traces.into_iter().enumerate() {
                    if model.row_data(place).is_some_and(|was| was.as_str() != trace) {
                        model.set_row_data(place, trace.into());
                    }
                }
            }
            // Under the gallery nothing that moves is drawn. (The recorder is left running:
            // stopping it would start a new listening and empty the waterfall.)
            if visible && !gallery {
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

/// Blue Dial Studio's place in the list of themes.
const STUDIO_THEME: usize = 8;

/// Blue Dial has one look. The earlier themes are still here but are neither offered
/// in Settings nor applied, unless FACEPLATE_THEMES is set (for development). A theme
/// saved before this is left in its file.
fn themes_offered() -> bool {
    std::env::var_os("FACEPLATE_THEMES").is_some()
}

/// Which choice is in force for one of this app's own settings: its place in the list.
fn local_choice(key: &str) -> usize {
    if key == THEME_KEY && !themes_offered() {
        return STUDIO_THEME;
    }
    let saved = std::fs::read_to_string(local_setting_file(key)).unwrap_or_default();
    local_setting(key)
        .and_then(|(_, _, choices)| choices.iter().position(|(value, _, _)| *value == saved.trim()))
        // Until one is chosen: the first on the list, except that the screensaver starts as
        // Flying Tapesters and the theme as Blue Dial Studio.
        .unwrap_or(match key {
            SAVER_KEY => 2,
            THEME_KEY => STUDIO_THEME,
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
fn cards_summary(cards: &[(i32, bool)], studio: bool) -> String {
    let names: Vec<&str> = cards.iter().filter(|(_, on)| *on).filter_map(|(id, _)| card_words(*id, studio).map(|words| words.1)).collect();
    if names.is_empty() { "Now Playing only".into() } else { names.join(", ") }
}

fn show_cards(ui: &AppWindow, cards: &[(i32, bool)]) {
    let studio = ui.global::<Theme>().get_studio();
    let rows: Vec<CardRow> = cards
        .iter()
        .filter_map(|(id, on)| card_words(*id, studio).map(|(label, _, detail)| CardRow { id: *id, label: label.into(), detail: detail.into(), on: *on }))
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
        if *key == THEME_KEY && !themes_offered() {
            continue;
        }
        let mut value = choices[local_choice(key)].1.to_string();
        if *key == SAVER_KEY {
            value = if saver_on() { format!("{value}, after {} min", saver_minutes()) } else { "Off".into() };
        }
        rows.push(row(key, label, "", value));
    }
    rows.push(row(CARDS_KEY, "Cards", "", cards_summary(&saved_cards(), ui.global::<Theme>().get_studio())));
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
/// The total over a list of tags, named after the list: 54 of "Record Labels" are
/// "54 labels", one of "Album Genres" is "1 genre", and folders are folders.
fn tag_total(count: usize, name: &str, folders: bool) -> String {
    let lower = name.to_lowercase();
    let mut noun = if folders { "folders" } else { lower.split_whitespace().last().unwrap_or("entries") };
    if count == 1 {
        noun = noun.strip_suffix('s').unwrap_or(noun);
    }
    let digits = count.to_string();
    let mut number = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place) % 3 == 0 {
            number.push(',');
        }
        number.push(digit);
    }
    format!("{number} {noun}")
}

/// A name too long for its place, with its middle left out so that the end stays
/// readable. `share` is how much of the name there is room for, 0 to 1. Most of what
/// is kept comes from the end, and the whole of a path's last part where that fits.
fn middle(name: &str, share: f32) -> String {
    let letters: Vec<char> = name.chars().collect();
    // Two letters' room goes to the mark and to letters wider than most. With room
    // for all of it, or for too little to be worth cutting, the name is left alone.
    let keep = (letters.len() as f32 * share.clamp(0.0, 1.0)).floor() as usize;
    let keep = keep.saturating_sub(2);
    if !(share < 1.0) || keep < 6 {
        return name.to_string();
    }
    let mut tail = keep - 1 - keep / 4;
    if let Some(slash) = letters.iter().rposition(|&c| c == '/') {
        let last = letters.len() - slash;
        if last > tail && last + 4 <= keep {
            tail = last;
        }
    }
    let head: String = letters[..keep - 1 - tail].iter().collect();
    let tail: String = letters[letters.len() - tail..].iter().collect();
    format!("{}…{}", head.trim_end(), tail.trim_start())
}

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
        added: false,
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
    // A station of the server's cannot be shuffled; one made here is known by its queue.
    let station = !items.is_empty() && (!can_shuffle || plexamp::made_station(queue_id));
    let current_index = items.iter().position(|item| item.item_id == current).map(|i| i as i32).unwrap_or(-1);
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.set_shuffle(shuffled);
        ui.set_can_shuffle(can_shuffle);
        ui.set_queue_station(station);
        // The queue's own rows say which of them Endless queue added.
        let rows: Vec<TrackRow> = items.into_iter().map(|item| TrackRow { added: endless::added(&item.rating_key), ..track_row(item) }).collect();
        ui.set_queue(ModelRc::new(VecModel::from(rows)));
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
                    // Blue Dial Studio is given each part of an entry by itself; the others one line and the count.
                    let played = |list: &[plexamp::Played]| ModelRc::new(VecModel::from(list.iter().map(|entry| played_row(entry, now)).collect::<Vec<_>>()));
                    ui.set_stats_played_tracks(played(&library.top_tracks));
                    ui.set_stats_played_artists(played(&library.top_artists));
                    ui.set_stats_played_albums(played(&library.top_albums));
                    let counted = |list: Vec<plexamp::Played>| list.into_iter().map(|entry| (entry.label(), grouped(entry.plays))).collect();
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
    fn a_list_of_tags_is_totalled_in_its_own_words() {
        assert_eq!(tag_total(54, "Record Labels", false), "54 labels");
        assert_eq!(tag_total(1, "Album Genres", false), "1 genre");
        assert_eq!(tag_total(1234, "Styles", false), "1,234 styles");
        assert_eq!(tag_total(12, "Music", true), "12 folders");
        assert_eq!(tag_total(1, "Music", true), "1 folder");
        assert_eq!(tag_total(3, "", false), "3 entries");
    }

    #[test]
    fn a_long_folder_name_loses_its_middle_and_keeps_its_end() {
        // Room for all of it, or for too little to be worth cutting: left alone.
        assert_eq!(middle("Blue Note", 1.0), "Blue Note");
        assert_eq!(middle("Blue Note", 0.5), "Blue Note");
        // 41 letters with room for half: 18 kept at most, three in four of them from the end.
        let name = "The Complete Recordings 1957 (Remastered)";
        let short = middle(name, 0.5);
        assert_eq!(short, "The…(Remastered)");
        assert!(short.chars().count() <= 18);
        // A path is cut the same way, which keeps its last part.
        let path = "Music / Various Artists / Compilations and Samplers / Kind of Blue";
        assert_eq!(middle(path, 0.5), "Music /…Samplers / Kind of Blue");
        assert_eq!(middle(path, 0.2), "Mu…of Blue");
        // A last part longer than the usual share of the end is kept whole where it fits.
        assert_eq!(middle("Music / Jazz / Kind of Blue (Legacy Edition)", 0.9), "Music…/ Kind of Blue (Legacy Edition)");
        // Letters of more than one byte are counted as letters.
        assert_eq!(middle("Ólafur Arnalds – Íslenzk tónlist og fleira gott", 0.5), "Ólafu…og fleira gott");
        // A share out of range is no room at all, or all of it.
        assert_eq!(middle(name, -1.0), name);
        assert_eq!(middle(name, 7.0), name);
    }

    #[test]
    fn the_saved_meter_view_is_checked_and_each_theme_shows_one_it_has() {
        // 0 to 14 can be saved and are kept as they are; anything else is the usual one.
        for view in 0..15 {
            assert_eq!(saved_view(&format!("{view}\n")), view);
        }
        for bad in ["15", "-1", "-7", "42", "", "two", "1.5", "0x2", "6 7", "\u{0}\u{1}"] {
            assert_eq!(saved_view(bad), 1, "{bad:?}");
        }
        // The other themes have 0 to 2 and show the large needles for an instrument of Studio's.
        for view in -3..20 {
            assert_eq!(view_shown(view, false), if (0..3).contains(&view) { view } else { 1 }, "{view}");
        }
        // Blue Dial Studio has no mixed view: 0 shows Classic VU. 1 to 6 mean what they did.
        assert_eq!(view_shown(saved_view("0"), true), 1);
        assert_eq!(view_shown(saved_view("0"), false), 0);
        for view in [1, 2, 6] {
            assert_eq!(view_shown(saved_view(&view.to_string()), true), view);
        }
        assert_eq!((view_shown(1, false), view_shown(2, false), view_shown(6, false)), (1, 2, 1));
        // An instrument is shown once it is ready; until then Classic VU, and the saved choice stays.
        for view in [7, 14] {
            assert_eq!(saved_view(&view.to_string()), view);
            assert_eq!(view_shown(view, true), if view_ready(view) { view } else { 1 });
            assert_eq!(view_shown(view, false), 1);
        }
        // Out of range, negative and unreadable: Classic VU in Studio, the needles elsewhere.
        for bad in ["15", "-1", "-2147483648", "99999999999999999999", "", "junk", "\u{fffd}"] {
            assert_eq!((view_shown(saved_view(bad), true), view_shown(saved_view(bad), false)), (1, 1), "{bad:?}");
        }
        assert_eq!((view_shown(15, true), view_shown(-1, true), view_shown(-1, false)), (1, 1, 1));
    }

    #[test]
    fn the_catalog_has_fourteen_instruments_in_their_families() {
        let mut ids: Vec<i32> = INSTRUMENTS.iter().map(|instrument| instrument.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=14).collect::<Vec<_>>());
        assert!(instrument(0).is_none() && instrument(15).is_none());
        // The gallery's order within each family.
        let family = |family: i32| {
            let mut members: Vec<&Instrument> = INSTRUMENTS.iter().filter(|instrument| instrument.family == family).collect();
            members.sort_by_key(|instrument| instrument.turn);
            members.iter().map(|instrument| instrument.id).collect::<Vec<_>>()
        };
        assert_eq!(family(0), [1, 3, 10]);
        assert_eq!(family(1), [2, 7, 6, 13]);
        assert_eq!(family(2), [4, 11, 8]);
        assert_eq!(family(3), [5, 12]);
        assert_eq!(family(4), [9, 14]);
        assert!(family(FAVORITES_FAMILY).is_empty());
        // The six that were there before the gallery are ready and keep their numbers.
        for (id, name) in [(1, "Classic VU"), (2, "LED Spectrum"), (3, "Amber VU"), (4, "Stereo Scope"), (5, "Color Organ"), (6, "Spectrum Waterfall")] {
            assert!(view_ready(id));
            assert_eq!(instrument(id).unwrap().name, name);
        }
        // The UI's rows: row n is instrument n, row 0 is none, and places count ready ones only.
        let rows = catalog_rows(&[3]);
        assert_eq!(rows.len(), 15);
        assert!(!rows[0].ready && rows[0].family == -1);
        assert!(rows.iter().enumerate().all(|(row, entry)| entry.id == row as i32));
        assert!(rows[3].favorite && !rows[1].favorite);
        for entry in rows.iter().filter(|entry| entry.ready) {
            let before = INSTRUMENTS.iter().filter(|other| other.ready && other.family == entry.family && other.turn < instrument(entry.id).unwrap().turn).count();
            assert_eq!(entry.place, before as i32);
        }
        // A family with nothing ready is left out; Favorites is there even when empty.
        let families = family_rows(&[]);
        assert_eq!(families.len(), 6);
        for entry in &families {
            let ready = INSTRUMENTS.iter().filter(|instrument| instrument.ready && instrument.family == entry.id).count() as i32;
            assert_eq!(entry.shown, ready > 0 || entry.id == FAVORITES_FAMILY, "{}", entry.name);
            assert_eq!(entry.count, ready);
        }
        let shown: Vec<i32> = families.iter().filter(|entry| entry.shown).map(|entry| entry.slot).collect();
        assert_eq!(shown, (0..shown.len() as i32).collect::<Vec<_>>());
        assert_eq!(family_rows(&[5, 1]).last().map(|entry| (entry.count, entry.shown)), Some((2, true)));
    }

    #[test]
    fn favorites_are_kept_in_the_order_starred_without_repeats_or_strangers() {
        assert_eq!(parse_favorites(""), Vec::<i32>::new());
        assert_eq!(parse_favorites("5,1,3\n"), [5, 1, 3]);
        // Twice is once, where it first stood; 0, 15, negatives and rubbish are dropped.
        assert_eq!(parse_favorites("5,1,5,0,3,15,-2,x,1, 6 ,,2.5"), [5, 1, 3, 6]);
        assert_eq!(parse_favorites("nonsense"), Vec::<i32>::new());
        assert_eq!(parse_favorites(&favorites_text(&[6, 2, 14])), [6, 2, 14]);
        assert_eq!(favorites_text(&[]), "");
        // Starring adds at the end; starring again takes it out and leaves the rest in order.
        let mut favorites = vec![];
        assert!(toggle_favorite(&mut favorites, 4));
        assert!(toggle_favorite(&mut favorites, 2));
        assert!(toggle_favorite(&mut favorites, 6));
        assert_eq!(favorites, [4, 2, 6]);
        assert!(toggle_favorite(&mut favorites, 2));
        assert_eq!(favorites, [4, 6]);
        assert!(toggle_favorite(&mut favorites, 2));
        assert_eq!(favorites, [4, 6, 2]);
        // No such instrument: nothing changes.
        assert!(!toggle_favorite(&mut favorites, 0) && !toggle_favorite(&mut favorites, 15) && !toggle_favorite(&mut favorites, -1));
        assert_eq!(favorites, [4, 6, 2]);
        // Only those that can be shown are offered.
        let ready = ready_favorites(&[14, 3, 7, 1]);
        assert_eq!(ready, [14, 3, 7, 1].into_iter().filter(|id| view_ready(*id)).collect::<Vec<_>>());
        assert!(ready.contains(&3) && ready.contains(&1));
    }

    #[test]
    fn a_tap_goes_round_the_ready_instruments_or_the_starred_ones() {
        // The usual round: each ready instrument once, by number, then the first again.
        let mut ready: Vec<i32> = INSTRUMENTS.iter().filter(|instrument| instrument.ready).map(|instrument| instrument.id).collect();
        ready.sort_unstable();
        let mut seen = vec![];
        let mut view = 1;
        for _ in 0..ready.len() {
            seen.push(view);
            view = next_view(view, &[], false);
        }
        assert_eq!(seen, ready);
        assert_eq!(view, 1);
        assert_eq!(next_view(1, &[], false), 2);
        assert_eq!(next_view(*ready.last().unwrap(), &[], false), 1);
        // Stars alone change nothing; nor does the flag with fewer than two starred.
        assert_eq!(next_view(1, &[5, 3], false), 2);
        assert_eq!(next_view(1, &[5], true), 2);
        assert_eq!(next_view(5, &[5], true), 6);
        assert_eq!(next_view(1, &[], true), 2);
        // Chosen from Favorites: round the starred ones in the order starred.
        assert_eq!(next_view(5, &[5, 1, 3], true), 1);
        assert_eq!(next_view(1, &[5, 1, 3], true), 3);
        assert_eq!(next_view(3, &[5, 1, 3], true), 5);
        // The one showing has just lost its star: the first that is left.
        assert_eq!(next_view(1, &[5, 3], true), 5);
        assert_eq!(next_view(6, &[4, 2], true), 4);
    }

    #[test]
    fn the_scope_draws_mono_upright_and_reversed_polarity_level() {
        let wave: Vec<f32> = (0..vu::PAIRS).map(|i| 0.6 * (i as f32 * 0.05).sin()).collect();
        let points = |path: &str| -> Vec<(f32, f32)> {
            path.split(['M', 'L']).filter(|point| !point.is_empty()).map(|point| {
                let (x, y) = point.trim().split_once(' ').unwrap();
                (x.parse().unwrap(), y.parse().unwrap())
            }).collect()
        };
        // The same in both channels: every point on the upright line through the centre, and the line has height.
        let mono: Vec<[f32; 2]> = wave.iter().map(|s| [*s, *s]).collect();
        let drawn = points(&scope_figure(&mono));
        assert_eq!(drawn.len(), SCOPE_FIGURE);
        assert!(drawn.iter().all(|(x, _)| *x == SCOPE_RADIUS));
        assert!(drawn.iter().any(|(_, y)| *y < SCOPE_RADIUS - 50.0) && drawn.iter().any(|(_, y)| *y > SCOPE_RADIUS + 50.0));
        // One the reverse of the other: every point on the level line.
        let reversed: Vec<[f32; 2]> = wave.iter().map(|s| [*s, -*s]).collect();
        let drawn = points(&scope_figure(&reversed));
        assert!(drawn.iter().all(|(_, y)| *y == SCOPE_RADIUS));
        assert!(drawn.iter().any(|(x, _)| *x < SCOPE_RADIUS - 50.0) && drawn.iter().any(|(x, _)| *x > SCOPE_RADIUS + 50.0));
        // Left alone leans to the right-hand "L" mark, up; louder left is further out: balance is kept.
        let (x, y) = scope_point(0.5, 0.0);
        assert!(x > 0.0 && y < 0.0 && x == -y);
        assert!(scope_point(0.5, 0.25).0 > 0.0 && scope_point(0.25, 0.5).0 < 0.0);
        // One silent channel: its side trace is a level line, the other still moves and starts on a climb.
        let one: Vec<[f32; 2]> = wave.iter().map(|s| [*s, 0.0]).collect();
        let (left, right) = (points(&scope_trace(&one, 0)), points(&scope_trace(&one, 1)));
        assert_eq!((left.len(), right.len()), (vu::TRACE, vu::TRACE));
        assert!(right.iter().all(|(_, y)| *y == SCOPE_SWING));
        assert!((left[0].1 - SCOPE_SWING).abs() < 2.0 && left[10].1 < left[0].1);
        assert_eq!(left.last().unwrap().0, 223.5);
        // Nothing to draw.
        assert_eq!(scope_figure(&[]), "");
        assert_eq!(points(&scope_trace(&[], 0)), [(0.0, 63.0), (224.0, 63.0)]);
    }

    #[test]
    fn a_waterfall_row_recedes_with_age() {
        let numbers = |path: &str| -> Vec<f32> { path.split(['M', 'C', 'L', ' ']).filter(|n| !n.is_empty()).map(|n| n.parse().unwrap()).collect() };
        // Now: the full width on the front baseline, a flat row a level line.
        let flat = numbers(&fall_trace(&[0.0; vu::BARS], 0));
        assert_eq!((flat[0], flat[1]), (64.0, 343.0));
        assert_eq!(flat[flat.len() - 2..], [816.0, 343.0]);
        assert!(flat.iter().skip(1).step_by(2).all(|y| *y == 343.0));
        assert_eq!(flat.len(), 2 + 6 * vu::BARS + 2);
        // A full band stands 126 high over its own middle.
        let mut row = [0.0; vu::BARS];
        row[0] = 1.0;
        let one = numbers(&fall_trace(&row, 0));
        assert_eq!((one[6], one[7]), (64.0 + 23.5, 343.0 - 126.0));
        // Five seconds ago: narrower, higher up the glass, lower.
        let far = numbers(&fall_trace(&row, 50));
        assert!((far[0] - 169.3).abs() < 0.11 && far[1] == 126.0 && (far[7] - 50.0).abs() < 0.11, "{far:?}");
    }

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
        let entry = plexamp::Played { title: "Song".into(), artist: "Band".into(), album: "Record".into(), rating_key: "11".into(), duration_ms: 254_000, last_played: 1000, plays: 1234 };
        let row = played_row(&entry, 1000 + 3 * 86_400);
        assert_eq!((row.title.as_str(), row.artist.as_str(), row.album.as_str(), row.rating_key.as_str()), ("Song", "Band", "Record", "11"));
        assert_eq!((row.length.as_str(), row.last.as_str(), row.plays.as_str()), ("4:14", "3 days ago", "1,234"));
        // What the server did not say stays empty rather than reading as zero.
        let row = played_row(&plexamp::Played { title: "Band".into(), plays: 7, ..Default::default() }, 5000);
        assert_eq!((row.length.as_str(), row.last.as_str(), row.plays.as_str(), row.artist.as_str()), ("", "", "7", ""));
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
        assert_eq!(cards_summary(&parse_cards("3:on,1:off,2:on"), false), "Meters, Jukebox, Equalizer, Stats");
        assert_eq!(cards_summary(&parse_cards("1:off,2:off,3:off,4:off,5:off"), false), "Now Playing only");
        // Blue Dial Studio calls card 3 its Visualizers; the card, its place and its switch are the same.
        assert_eq!(cards_summary(&parse_cards("3:on,1:off,2:on"), true), "Visualizers, Jukebox, Equalizer, Stats");
        assert_eq!(card_words(3, true), Some(("Visualizers", "Visualizers", "Meters, scopes, light shows and favorites")));
        assert_eq!(card_words(3, false).map(|words| words.0), Some("Meters"));
        assert_eq!(card_words(4, true), card_words(4, false));
        assert_eq!(card_words(9, true), None);
    }
}
