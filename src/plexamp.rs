//! Client for a headless Plexamp player and the Plex server it plays from.
//!
//! Plexamp's local HTTP API (port 32500) gives playback state and accepts
//! transport commands. Browsing and artwork come from the Plex server, using
//! the server address and access token Plexamp keeps in its settings folder.

use std::path::PathBuf;
use std::process::Command as Process;
use std::time::Duration;

use serde_json::Value;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const CLIENT_ID: &str = "faceplate";
const LIBRARY_PROVIDER: &str = "com.plexapp.plugins.library";

#[derive(Clone, Debug)]
pub struct Config {
    /// Base URL of Plexamp's local API.
    pub player_url: String,
    /// Plexamp's settings folder on this machine.
    pub settings_dir: PathBuf,
    /// Development only: read the settings over SSH from `user@host` instead.
    pub settings_ssh: Option<String>,
}

impl Config {
    pub fn from_env() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        Config {
            player_url: player_url(std::env::var("PLEXAMP_URL").ok()),
            settings_dir: std::env::var("PLEXAMP_SETTINGS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(home).join(".local/share/Plexamp/Settings")),
            settings_ssh: std::env::var("PLEXAMP_SETTINGS_SSH").ok().filter(|s| !s.is_empty()),
        }
    }

    /// Plexamp's settings are there to be read but hold no sign-in: signed out, as
    /// opposed to a read that merely failed.
    fn signed_out(&self) -> bool {
        self.settings_ssh.is_none() && self.settings_dir.is_dir() && !self.settings_dir.join("%40Plexamp%3Aresources").exists()
    }

    /// One of Plexamp's saved values as plain words, if it has one.
    pub fn saved_value(&self, name: &str) -> Option<String> {
        crate::account::value(&self.read_setting(name).ok()?)
    }

    /// Where Plexamp keeps its settings, when that is on this machine.
    pub fn settings_folder(&self) -> Option<&std::path::Path> {
        self.settings_ssh.is_none().then_some(self.settings_dir.as_path())
    }

    /// Read one of Plexamp's saved settings, e.g. `@Plexamp:resources`.
    fn read_setting(&self, name: &str) -> Result<String, Error> {
        let file = name.replace('@', "%40").replace(':', "%3A");
        match &self.settings_ssh {
            Some(host) => {
                let output = Process::new("ssh")
                    .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", host])
                    .arg(format!("cat .local/share/Plexamp/Settings/{file}"))
                    .output()?;
                if !output.status.success() {
                    return Err(format!("could not read Plexamp setting {name} over SSH").into());
                }
                Ok(String::from_utf8(output.stdout)?)
            }
            None => Ok(std::fs::read_to_string(self.settings_dir.join(file))?),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub state: String,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub volume: i32,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Server-relative path of the cover image.
    pub thumb: Option<String>,
    /// The track's id on the server.
    pub rating_key: Option<String>,
    /// The artist's id on the server.
    pub artist_key: Option<String>,
    pub album_key: Option<String>,
    /// 0 off, 1 repeat the track, 2 repeat the queue.
    pub repeat: i32,
    pub queue_id: Option<String>,
    /// The current track's place in the queue.
    pub queue_item_id: Option<String>,
    /// Goes up whenever the queue's contents or order change.
    pub queue_version: Option<String>,
}

/// A track, as listed in the play queue or on an album.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: i64,
    pub rating_key: String,
    pub album_key: String,
    pub artist_key: String,
    /// Identifies this entry in a play queue; empty outside one.
    pub item_id: String,
    /// The user's rating, 0 (none) to 10 (five stars).
    pub rating: i32,
    /// Track number on its album.
    pub index: i64,
}

/// How big the library is and what gets played.
#[derive(Clone, Debug, Default)]
pub struct LibraryStats {
    pub artists: usize,
    pub albums: usize,
    pub tracks: usize,
    /// Tracks played at least once.
    pub played: usize,
    pub plays_today: usize,
    /// Plays in the last week.
    pub recent_plays: usize,
    /// Most played first.
    pub top_tracks: Vec<Played>,
    pub top_artists: Vec<Played>,
    pub top_albums: Vec<Played>,
}

/// One entry in a list of what is played most: a track, an artist or an album.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Played {
    pub title: String,
    /// A track's or an album's artist. Empty for an artist.
    pub artist: String,
    /// A track's album. Empty for anything else.
    pub album: String,
    pub rating_key: String,
    /// A track's length, or 0 where the server gives none.
    pub duration_ms: i64,
    /// When it was last played (seconds since 1970), or 0 where the server does not say.
    pub last_played: i64,
    pub plays: i64,
}

impl Played {
    /// The entry on one line: a track or an album with its artist, an artist alone.
    pub fn label(&self) -> String {
        if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} \u{2013} {}", self.title, self.artist)
        }
    }
}

/// A play queue as the server holds it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Queue {
    pub tracks: Vec<Track>,
    pub shuffled: bool,
    /// False for stations and other endless queues.
    pub can_shuffle: bool,
    /// Server path of what the queue was built from, e.g. an album.
    pub source: Option<String>,
    /// How many songs the whole queue holds, which may be more than were read.
    pub total: usize,
}

/// An album and its tracks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Album {
    pub title: String,
    pub artist: String,
    pub year: i64,
    pub thumb: Option<String>,
    pub tracks: Vec<Track>,
}

/// One line of a track's lyrics. `start_ms` is set when the lyrics are timed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LyricLine {
    pub start_ms: Option<i64>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lyrics {
    /// The server lists no lyrics for this track.
    None,
    /// The server lists lyrics but would not hand them over (it does this when throttled).
    Unavailable,
    Lines(Vec<LyricLine>),
}

impl Snapshot {
    pub fn has_track(&self) -> bool {
        !self.title.is_empty() && self.state != "stopped"
    }
    pub fn playing(&self) -> bool {
        self.state == "playing" || self.state == "buffering"
    }
}

/// The Plex server Plexamp is signed in to. It holds the access token, so it is
/// deliberately not printable.
#[derive(Clone)]
struct Server {
    id: String,
    token: String,
    /// `protocol://address:port`
    base: String,
    /// e.g. `/library/sections/4`
    library: String,
}

/// Something on the Home screen that can be played with one tap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    pub title: String,
    pub subtitle: String,
    pub thumb: Option<String>,
    /// Server path that a play queue is built from.
    pub target: String,
}

/// Something a search turned up.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// 0 = artist, 1 = album, 2 = track
    pub kind: u8,
    pub title: String,
    /// An album's or track's artist; empty for an artist.
    pub owner: String,
    /// How many albums an artist has.
    pub albums: usize,
    pub thumb: Option<String>,
    pub key: String,
    pub track: Option<Track>,
}

/// An artist or album in a library listing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub title: String,
    /// An album's artist; empty for an artist.
    pub owner: String,
    /// An album's year or an artist's main genre.
    pub detail: String,
    /// The name as the server sorts it ("Beatles" for "The Beatles").
    pub sort: String,
    pub thumb: Option<String>,
    pub key: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Home {
    pub stations: Vec<Item>,
    pub albums: Vec<Item>,
    pub playlists: Vec<Item>,
}

const PLAYER_URL: &str = "http://127.0.0.1:32500";

/// Plexamp's address as given, or the usual one when nothing usable was given. An address
/// with no scheme is refused here: the HTTP library's complaint about one quotes the whole
/// request, sign-in token and all, and that would reach the log.
fn player_url(given: Option<String>) -> String {
    let given = given.unwrap_or_default();
    let given = given.trim().trim_end_matches('/');
    if given.starts_with("http://") || given.starts_with("https://") {
        given.to_string()
    } else {
        if !given.is_empty() {
            eprintln!("PLEXAMP_URL must start with http:// or https://; using {PLAYER_URL}");
        }
        PLAYER_URL.to_string()
    }
}

/// Goes up at each sign-out, so that every client lets go of the server it remembers.
static SIGN_OUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The player has been signed out: nothing may go on using the server it was signed in to.
pub fn forget_servers() {
    SIGN_OUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How long a server address is given to answer when there are several to choose from.
const PROBE: Duration = Duration::from_secs(2);
/// A request that could not reach the server has the address looked up afresh, this often at most.
const SERVER_RETRIED: Duration = Duration::from_secs(30);

pub struct Client {
    config: Config,
    agent: ureq::Agent,
    command_id: u64,
    server: Option<Server>,
    /// When the server's details were last read from Plexamp's settings.
    server_read: Option<std::time::Instant>,
    /// The count of sign-outs when the server was last looked up.
    sign_outs: u64,
}

/// How long the server's address and token are trusted before Plexamp's settings
/// are read again, so that a new address or a fresh sign-in is picked up.
const SERVER_KEPT: Duration = Duration::from_secs(600);

impl Client {
    pub fn new(config: Config) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into();
        Client { config, agent, command_id: 0, server: None, server_read: None, sign_outs: SIGN_OUTS.load(std::sync::atomic::Ordering::Relaxed) }
    }

    pub fn player_url(&self) -> &str {
        &self.config.player_url
    }

    // ---- Plexamp player -------------------------------------------------

    fn player_get(&mut self, path: &str, params: &[(&str, String)]) -> Result<String, Error> {
        self.command_id += 1;
        let mut url = format!(
            "{}{}?type=music&commandID={}",
            self.config.player_url, path, self.command_id
        );
        for (key, value) in params {
            url.push_str(&format!("&{}={}", key, encode(value)));
        }
        let mut response = self
            .agent
            .get(&url)
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .header("X-Plex-Device-Name", "Blue Dial")
            .call()?;
        Ok(response.body_mut().read_to_string()?)
    }

    pub fn timeline(&mut self) -> Result<Snapshot, Error> {
        let body = self.player_get(
            "/player/timeline/poll",
            &[("wait", "0".into()), ("includeMetadata", "1".into())],
        )?;
        parse_timeline(&body)
    }

    pub fn playback(&mut self, name: &str, params: &[(&str, String)]) -> Result<(), Error> {
        self.player_get(&format!("/player/playback/{name}"), params).map(|_| ())
    }

    /// Build a play queue on the server from `target` and start it in Plexamp,
    /// optionally shuffled or starting from the track with id `start`.
    pub fn play_target(&mut self, target: &str, start: Option<&str>, shuffle: bool) -> Result<(), Error> {
        let (mut queue_id, mut first) = self.create_queue(target, start, shuffle)?;
        // The server will only shuffle a queue later if it was created with a
        // starting track, so name the first track explicitly.
        if start.is_none() && !shuffle && target.starts_with("/library/metadata/") {
            if let Ok(named) = self.create_queue(target, Some(&first), false) {
                (queue_id, first) = named;
            }
        }
        self.start_queue(&queue_id, &first, 0)
    }

    /// Create a play queue; returns its id and the id of its selected track.
    fn create_queue(&mut self, target: &str, start: Option<&str>, shuffle: bool) -> Result<(String, String), Error> {
        let server = self.server()?;
        let uri = format!("server://{}/{}{}", server.id, LIBRARY_PROVIDER, target);
        let mut request = format!(
            "/playQueues?type=audio&shuffle={}&repeat=0&continuous=0&uri={}",
            shuffle as u8,
            encode(&uri)
        );
        if let Some(track) = start {
            request.push_str(&format!("&key={}", encode(&format!("/library/metadata/{track}"))));
        }
        let queue = self.server_request("POST", &request)?;
        let container = &queue["MediaContainer"];
        let queue_id = text(&container["playQueueID"]).ok_or("server did not create a play queue")?;
        let first = text(&container["playQueueSelectedMetadataItemID"])
            .or_else(|| text(&container["Metadata"][0]["ratingKey"]))
            .ok_or("play queue is empty")?;
        Ok((queue_id, first))
    }

    /// Have Plexamp play a queue from the track `first`, `offset_ms` into it.
    fn start_queue(&mut self, queue_id: &str, first: &str, offset_ms: i64) -> Result<(), Error> {
        let server = self.server()?;
        let (protocol, rest) = server.base.split_once("://").ok_or("bad server address")?;
        let (address, port) = address_and_port(protocol, rest);
        let token = server.token.clone();
        self.playback(
            "playMedia",
            &[
                ("key", format!("/library/metadata/{first}")),
                ("containerKey", format!("/playQueues/{queue_id}?own=1")),
                ("machineIdentifier", server.id.clone()),
                ("address", address),
                ("port", port),
                ("protocol", protocol.to_string()),
                ("token", server.token.clone()),
                ("offset", offset_ms.max(0).to_string()),
            ],
        )
        // This request carries the sign-in token: whatever went wrong, it is not repeated.
        .map_err(|error| error.to_string().replace(&token, "\u{2026}").into())
    }

    /// Jump to an entry of the current play queue.
    /// Replace the queue with a station grown from one track, which keeps playing from where it is.
    pub fn play_radio(&mut self, track: &str, artist_key: &str, offset_ms: i64) -> Result<(), Error> {
        // The server's own track radio. It needs the server's sonic analysis, and comes back empty without it.
        let station = format!("/library/metadata/{track}/station/{}?type=10", random_id());
        match self.create_queue(&station, None, false) {
            Ok((queue_id, first)) => {
                let offset = if first == track { offset_ms } else { 0 };
                return self.start_queue(&queue_id, &first, offset);
            }
            Err(error) => eprintln!("station: the server made none ({error}); making one from related songs"),
        }
        // Otherwise: the song itself, then the best of its artist and of similar artists.
        let related = self.related(artist_key, track)?;
        if related.is_empty() {
            return Err("nothing in the library is related to this song".into());
        }
        let (queue_id, first) = self.create_queue(&format!("/library/metadata/{track}"), None, false)?;
        // To the server this is an ordinary queue; that it is a station is only known here.
        *MADE_STATION.lock().unwrap() = Some(queue_id.clone());
        let server = self.server()?;
        for song in &related {
            let uri = format!("server://{}/{}/library/metadata/{}", server.id, LIBRARY_PROVIDER, song.rating_key);
            self.server_request("PUT", &format!("/playQueues/{queue_id}?uri={}", encode(&uri)))?;
        }
        self.start_queue(&queue_id, &first, offset_ms)
    }

    /// The library's album genres ("genre") or styles ("style"): names in lower case, with the ids the server filters by.
    pub fn tag_ids(&mut self, kind: &str) -> Result<std::collections::HashMap<String, String>, Error> {
        let library = self.server()?.library;
        let body = self.server_request("GET", &format!("{library}/{kind}?type=9"))?;
        Ok(list(&body["MediaContainer"]["Directory"])
            .iter()
            .filter_map(|tag| Some((tag["title"].as_str()?.to_lowercase(), text(&tag["key"])?)))
            .collect())
    }

    /// Songs picked at random from those a filter matches (all of the library when it is empty).
    pub fn random_tracks(&mut self, filter: &str, size: usize) -> Result<Vec<Track>, Error> {
        let library = self.server()?.library;
        let filter = if filter.is_empty() { String::new() } else { format!("&{filter}") };
        let body = self.server_request(
            "GET",
            &format!("{library}/all?type=10{filter}&sort=random&X-Plex-Container-Start=0&X-Plex-Container-Size={size}"),
        )?;
        Ok(parse_tracks(&body))
    }

    /// Replace the queue with these songs, in this order, starting part-way into the first. Gives the queue's id.
    ///
    /// Making the queue can be slow. `wanted` is asked once it is made, and nothing is
    /// started if the answer is no: `Ok(None)`.
    pub fn play_tracks(&mut self, rating_keys: &[String], offset_ms: i64, wanted: impl Fn() -> bool) -> Result<Option<String>, Error> {
        if rating_keys.is_empty() {
            return Err("nothing to play".into());
        }
        let (queue_id, first) = self.create_queue(&format!("/library/metadata/{}", rating_keys.join(",")), None, false)?;
        if !wanted() {
            return Ok(None);
        }
        let offset = if first == rating_keys[0] { offset_ms } else { 0 };
        self.start_queue(&queue_id, &first, offset)?;
        Ok(Some(queue_id))
    }

    pub fn skip_to(&mut self, rating_key: &str, item_id: &str) -> Result<(), Error> {
        self.playback(
            "skipTo",
            &[("key", format!("/library/metadata/{rating_key}")), ("playQueueItemID", item_id.to_string())],
        )
    }

    /// The tracks around the current one in a play queue, at most `window` of them.
    pub fn queue(&mut self, queue_id: &str, window: u32) -> Result<Queue, Error> {
        let body = self.server_request("GET", &format!("/playQueues/{queue_id}?own=1&window={window}"))?;
        Ok(parse_queue(&body))
    }

    /// Shuffle or unshuffle the play queue, keeping the current track playing.
    ///
    /// Plexamp ignores the remote-control shuffle command when headless, so
    /// the queue is reordered on the server. The server refuses that for
    /// queues created without a starting track; those are rebuilt from their
    /// source and resumed at the same position, at the cost of a brief gap.
    /// Songs added since (by hand, by a guest, by Endless queue) are put back
    /// into the rebuilt queue. Only a refusal leads to a rebuild: a request
    /// that went astray changes nothing.
    pub fn set_shuffle(&mut self, queue_id: &str, on: bool, track: &str, position_ms: i64) -> Result<(), Error> {
        let action = if on { "shuffle" } else { "unshuffle" };
        match self.server_request("PUT", &format!("/playQueues/{queue_id}/{action}")) {
            Ok(_) => return self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())]),
            // The server said no. If it is merely busy, or did it all the same, nothing is
            // rebuilt; otherwise this is a queue it will not reorder as it stands.
            Err(error) if refused(&error) => {
                if self.queue(queue_id, 1).is_ok_and(|queue| queue.shuffled == on) {
                    return self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())]);
                }
                if busy(&error) {
                    return Err(error);
                }
            }
            Err(error) => {
                // The server may have done it and the answer been lost: Plexamp looks again.
                let _ = self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())]);
                return Err(error);
            }
        }
        if track.is_empty() {
            return Err("nothing is playing".into());
        }
        let before = self.queue(queue_id, QUEUE_WHOLE)?;
        let source = before.source.clone().ok_or("this queue can't be shuffled")?;
        let (rebuilt, _) = self.create_queue(&source, Some(track), false)?;
        // What the queue holds beyond its source goes back in, ahead of the shuffle so
        // that it is mixed in with the rest.
        let fresh = self.queue(&rebuilt, QUEUE_WHOLE)?;
        // Only where both were read whole can the difference be told. A queue longer than
        // that is rebuilt from its source alone, as every queue used to be.
        let whole = before.tracks.len() >= before.total && fresh.tracks.len() >= fresh.total;
        if !whole {
            eprintln!("shuffle: a queue of {} songs is too long to look for added songs in", before.total);
        }
        let server = self.server()?;
        let put_back = |client: &mut Self, extra: Vec<String>| -> Result<(), Error> {
            for rating_key in &extra {
                let uri = format!("server://{}/{}/library/metadata/{}", server.id, LIBRARY_PROVIDER, rating_key);
                client.server_request("PUT", &format!("/playQueues/{rebuilt}?uri={}", encode(&uri)))?;
            }
            Ok(())
        };
        if whole {
            put_back(self, added_since(&before.tracks, &fresh.tracks))?;
        }
        if on {
            self.server_request("PUT", &format!("/playQueues/{rebuilt}/shuffle"))?;
        }
        // A song added while all that went on (a guest, Endless queue) is carried over too.
        if whole {
            if let Ok(lately) = self.queue(queue_id, QUEUE_WHOLE) {
                put_back(self, added_since(&lately.tracks, &before.tracks))?;
            }
        }
        // All that took a moment. If something else has been started meanwhile it is left
        // alone; if the queue has merely moved on, the new one starts where it has got to.
        let now = self.timeline()?;
        if now.queue_id.as_deref() != Some(queue_id) {
            return Err("something else started playing; the queue was left as it was".into());
        }
        let (first, at) = match now.rating_key {
            Some(playing) if before.tracks.iter().any(|song| song.rating_key == playing) => (playing, now.position_ms),
            _ => (track.to_string(), position_ms),
        };
        self.start_queue(&rebuilt, &first, at)
    }

    /// An artist's best-known tracks, most popular first.
    pub fn top_tracks(&mut self, artist_key: &str, size: usize) -> Result<Vec<Track>, Error> {
        let library = self.server()?.library;
        let request = format!(
            "{library}/all?artist.id={artist_key}&type=10&sort=ratingCount:desc&group=title\
             &X-Plex-Container-Start=0&X-Plex-Container-Size={size}"
        );
        Ok(parse_tracks(&self.server_request("GET", &request)?))
    }

    /// Move an entry of the play queue to directly after another entry.
    pub fn move_in_queue(&mut self, queue_id: &str, item_id: &str, after_item_id: &str) -> Result<(), Error> {
        self.server_request("PUT", &format!("/playQueues/{queue_id}/items/{item_id}/move?after={after_item_id}"))?;
        self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())])
    }

    /// A cover as a small JPEG, as the server sends it.
    pub fn artwork_file(&mut self, thumb: &str, size: u32) -> Result<Vec<u8>, Error> {
        let server = self.server()?;
        let scaled = format!(
            "{}/photo/:/transcode?width={size}&height={size}&minSize=1&upscale=1&url={}",
            server.base,
            encode(thumb)
        );
        self.fetch(&scaled, &server.token)
    }

    /// Add a track to a play queue, right after the current track or at the
    /// end, then tell Plexamp the queue changed.
    pub fn enqueue(&mut self, queue_id: &str, rating_key: &str, next: bool) -> Result<(), Error> {
        let server = self.server()?;
        let uri = format!("server://{}/{}/library/metadata/{}", server.id, LIBRARY_PROVIDER, rating_key);
        let mut request = format!("/playQueues/{queue_id}?uri={}", encode(&uri));
        if next {
            request.push_str("&next=1");
        }
        self.server_request("PUT", &request)?;
        self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())])
    }

    /// Add several tracks to the end of a play queue, in order, then tell Plexamp once.
    ///
    /// Gives how many went in, and what stopped the rest if anything did. Plexamp is
    /// told of those that went in even so: left untold, it does not notice them.
    pub fn enqueue_all(&mut self, queue_id: &str, rating_keys: &[&str]) -> (usize, Result<(), Error>) {
        let server = match self.server() {
            Ok(server) => server,
            Err(error) => return (0, Err(error)),
        };
        let mut added = 0;
        let mut stopped = Ok(());
        for rating_key in rating_keys {
            let uri = format!("server://{}/{}/library/metadata/{}", server.id, LIBRARY_PROVIDER, rating_key);
            match self.server_request("PUT", &format!("/playQueues/{queue_id}?uri={}", encode(&uri))) {
                Ok(_) => added += 1,
                Err(error) => {
                    stopped = Err(error);
                    break;
                }
            }
        }
        if added == 0 {
            return (0, stopped);
        }
        let told = self.playback("refreshPlayQueue", &[("playQueueID", queue_id.to_string())]);
        (added, stopped.and(told))
    }

    /// Set the user's rating for a track: 1 to 10, or 0 to clear it.
    pub fn rate(&mut self, rating_key: &str, rating: i32) -> Result<(), Error> {
        let value = if rating <= 0 { -1 } else { rating.min(10) };
        self.server_request(
            "PUT",
            &format!("/:/rate?key={}&identifier={LIBRARY_PROVIDER}&rating={value}", encode(rating_key)),
        )
        .map(|_| ())
    }

    /// An album's tracks. `target` is the album's server path.
    pub fn album(&mut self, target: &str) -> Result<Album, Error> {
        let body = self.server_request("GET", &format!("{target}/children"))?;
        let container = &body["MediaContainer"];
        Ok(Album {
            title: container["parentTitle"].as_str().or(container["title2"].as_str()).unwrap_or("").to_string(),
            artist: container["grandparentTitle"].as_str().or(container["title1"].as_str()).unwrap_or("").to_string(),
            year: container["parentYear"].as_i64().unwrap_or(0),
            thumb: container["thumb"].as_str().map(str::to_string),
            tracks: parse_tracks(&body),
        })
    }

    // ---- Plexamp settings -----------------------------------------------

    fn player_plain(&self, path: &str) -> Result<Value, Error> {
        let url = format!("{}{}", self.config.player_url, path);
        let body = self.agent.get(&url).call()?.body_mut().read_to_string()?;
        Ok(serde_json::from_str(&body)?)
    }

    /// Every Plexamp setting, keyed by name.
    pub fn settings(&self) -> Result<Value, Error> {
        self.player_plain("/settings")
    }

    /// The values Plexamp offers for a setting, e.g. the audio outputs it can see.
    pub fn setting_choices(&self, key: &str) -> Result<Vec<Choice>, Error> {
        let rows = self.player_plain(&format!("/settings/values?name={}", encode(key)))?;
        Ok(parse_choices(&rows))
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), Error> {
        let url = format!("{}/settings?name={}&value={}", self.config.player_url, encode(key), encode(value));
        self.agent.put(&url).send_empty()?;
        Ok(())
    }

    // ---- Plex server ----------------------------------------------------

    fn server(&mut self) -> Result<Server, Error> {
        let sign_outs = SIGN_OUTS.load(std::sync::atomic::Ordering::Relaxed);
        if self.sign_outs != sign_outs {
            (self.sign_outs, self.server, self.server_read) = (sign_outs, None, None);
        }
        if self.server.is_none() || self.server_read.is_none_or(|read| read.elapsed() > SERVER_KEPT) {
            match self.load_server() {
                Ok(server) => self.server = Some(server),
                // What was read before still stands if the settings cannot be read just now,
                // but not once the sign-in itself is gone.
                Err(error) if self.server.is_none() || self.config.signed_out() => {
                    (self.server, self.server_read) = (None, None);
                    return Err(error);
                }
                Err(_) => {}
            }
            self.server_read = Some(std::time::Instant::now());
        }
        Ok(self.server.clone().expect("just loaded"))
    }

    fn load_server(&self) -> Result<Server, Error> {
        let resources: Value = serde_json::from_str(&self.config.read_setting("@Plexamp:resources")?)?;
        let entries: Vec<&Value> = match &resources {
            Value::Array(items) => items.iter().collect(),
            Value::Object(map) => map.values().collect(),
            _ => Vec::new(),
        };
        // Plexamp stores plain strings with a leading type tag, e.g. "S/library/sections/4".
        let saved = |name: &str| {
            self.config
                .read_setting(name)
                .ok()
                .map(|raw| raw.trim().trim_matches('"').to_string())
                .map(|raw| raw.strip_prefix('S').map(str::to_string).unwrap_or(raw))
        };
        let preferred = saved("@Plexamp:server:identifier");

        let servers: Vec<&Value> = entries
            .into_iter()
            .filter(|e| e["provides"].as_str().unwrap_or("").contains("server"))
            .collect();
        let entry = servers
            .iter()
            .find(|e| e["clientIdentifier"].as_str() == preferred.as_deref())
            .or(servers.first())
            .ok_or("Plexamp's settings list no Plex server")?;

        let connections = entry["connections"].as_array().cloned().unwrap_or_default();
        let addresses = addresses(&connections);
        let base = self.answering(&addresses).ok_or("Plex server has no known address")?;

        let library = saved("@Plexamp:server:library")
            .filter(|path| path.starts_with("/library/sections/"))
            .ok_or("Plexamp has no music library selected")?;

        Ok(Server {
            id: entry["clientIdentifier"].as_str().ok_or("server has no identifier")?.to_string(),
            token: entry["accessToken"].as_str().ok_or("server has no access token")?.to_string(),
            base,
            library,
        })
    }

    /// The first of a server's addresses that answers. One address is taken as it is, and
    /// so is the first when none answers: the server may only be away for a moment.
    fn answering(&self, addresses: &[String]) -> Option<String> {
        if addresses.len() > 1 {
            for address in addresses {
                let asked = self.agent.get(&format!("{address}/identity")).config().timeout_global(Some(PROBE)).build().call();
                // Any answer will do, a refusal included: the point is that something is there.
                if asked.is_ok() || matches!(asked, Err(ureq::Error::StatusCode(_))) {
                    return Some(address.clone());
                }
            }
            eprintln!("server: none of its {} addresses answered; using the first", addresses.len());
        }
        addresses.first().cloned()
    }

    fn server_request(&mut self, method: &str, path: &str) -> Result<Value, Error> {
        let asked = self.server_asked(method, path);
        // A server that could not be reached at all may have moved: its address is looked
        // up again before long, not only when the ten minutes are up.
        if asked.as_ref().is_err_and(unreached) && self.server_read.is_some_and(|read| read.elapsed() > SERVER_RETRIED) {
            self.server_read = None;
        }
        asked
    }

    fn server_asked(&mut self, method: &str, path: &str) -> Result<Value, Error> {
        let server = self.server()?;
        let url = format!("{}{}", server.base, path);
        let body = match method {
            "PUT" => self
                .agent
                .put(&url)
                .header("X-Plex-Token", &server.token)
                .header("X-Plex-Client-Identifier", CLIENT_ID)
                .header("Accept", "application/json")
                .send_empty()?
                .body_mut()
                .read_to_string()?,
            "POST" => self
                .agent
                .post(&url)
                .header("X-Plex-Token", &server.token)
                .header("X-Plex-Client-Identifier", CLIENT_ID)
                .header("Accept", "application/json")
                .send_empty()?
                .body_mut()
                .read_to_string()?,
            _ => self
                .agent
                .get(&url)
                .header("X-Plex-Token", &server.token)
                .header("X-Plex-Client-Identifier", CLIENT_ID)
                .header("Accept", "application/json")
                .call()?
                .body_mut()
                .read_to_string()?,
        };
        // Some writes (ratings) answer with an empty body.
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&body)?)
    }

    /// Stations, recently added albums and playlists for the selected library.
    pub fn home(&mut self) -> Result<Home, Error> {
        let server = self.server()?;
        let section = server.library.rsplit('/').next().unwrap_or("").to_string();

        let hubs = self.server_request("GET", &format!("/hubs/sections/{section}?includeStations=1&count=12"))?;
        let stations = list(&hubs["MediaContainer"]["Hub"])
            .iter()
            .filter(|hub| hub["hubIdentifier"].as_str().unwrap_or("").contains("station"))
            .flat_map(|hub| list(&hub["Metadata"]))
            .filter_map(|station| {
                Some(Item {
                    title: station["title"].as_str()?.to_string(),
                    target: station["key"].as_str()?.to_string(),
                    ..Item::default()
                })
            })
            .collect();

        let recent = self.server_request(
            "GET",
            &format!("{}/recentlyAdded?X-Plex-Container-Start=0&X-Plex-Container-Size=20", server.library),
        )?;
        let albums = list(&recent["MediaContainer"]["Metadata"])
            .iter()
            .filter(|album| album["type"].as_str() == Some("album"))
            .filter_map(|album| {
                Some(Item {
                    title: album["title"].as_str()?.to_string(),
                    subtitle: album["parentTitle"].as_str().unwrap_or("").to_string(),
                    thumb: album["thumb"].as_str().map(str::to_string),
                    target: format!("/library/metadata/{}", text(&album["ratingKey"])?),
                })
            })
            .collect();

        let saved = self.server_request("GET", "/playlists?playlistType=audio")?;
        let playlists = list(&saved["MediaContainer"]["Metadata"])
            .iter()
            .filter_map(|playlist| {
                let count = playlist["leafCount"].as_i64().unwrap_or(0);
                if count == 0 {
                    return None;
                }
                Some(Item {
                    title: playlist["title"].as_str()?.to_string(),
                    subtitle: format!("{count} tracks"),
                    thumb: None,
                    target: format!("/playlists/{}/items", text(&playlist["ratingKey"])?),
                })
            })
            .collect();

        Ok(Home { stations, albums, playlists })
    }

    /// A track's loudness over time, in decibels, about ten readings a second.
    /// Only tracks the server has run loudness analysis on have one.
    pub fn loudness(&mut self, rating_key: &str) -> Result<Vec<f32>, Error> {
        let metadata = self.server_request("GET", &format!("/library/metadata/{rating_key}"))?;
        let track = &metadata["MediaContainer"]["Metadata"][0];
        let stream = list(&track["Media"])
            .iter()
            .flat_map(|media| list(&media["Part"]))
            .flat_map(|part| list(&part["Stream"]))
            .find(|stream| stream["streamType"].as_i64() == Some(2))
            .and_then(|stream| text(&stream["id"]))
            .ok_or("the track has no audio stream")?;
        let body = self.server_request("GET", &format!("/library/streams/{stream}/levels"))?;
        Ok(list(&body["MediaContainer"]["Level"]).iter().filter_map(|level| level["v"].as_f64()).map(|v| v as f32).collect())
    }

    /// Artwork paths for a random handful of albums from the selected library.
    pub fn random_covers(&mut self, count: usize) -> Result<Vec<String>, Error> {
        let server = self.server()?;
        let body = self.server_request(
            "GET",
            &format!("{}/all?type=9&sort=random&X-Plex-Container-Start=0&X-Plex-Container-Size={count}", server.library),
        )?;
        let mut covers: Vec<String> = list(&body["MediaContainer"]["Metadata"])
            .iter()
            .filter_map(|album| album["thumb"].as_str().map(str::to_string))
            .collect();
        covers.dedup();
        Ok(covers)
    }

    /// An artist's albums, newest first.
    pub fn artist_albums(&mut self, artist_key: &str) -> Result<Vec<Item>, Error> {
        let body = self.server_request("GET", &format!("/library/metadata/{artist_key}/children"))?;
        let mut albums: Vec<(i64, Item)> = list(&body["MediaContainer"]["Metadata"])
            .iter()
            .filter(|album| album["type"].as_str() == Some("album"))
            .filter_map(|album| {
                let year = album["year"].as_i64().unwrap_or(0);
                Some((
                    year,
                    Item {
                        title: album["title"].as_str()?.to_string(),
                        subtitle: if year > 0 { year.to_string() } else { String::new() },
                        thumb: album["thumb"].as_str().map(str::to_string),
                        target: format!("/library/metadata/{}", text(&album["ratingKey"])?),
                    },
                ))
            })
            .collect();
        albums.sort_by_key(|(year, _)| -year);
        Ok(albums.into_iter().map(|(_, album)| album).collect())
    }

    // ---- Browsing the whole library ---------------------------------------

    /// Server path of the selected music library, e.g. `/library/sections/4`.
    pub fn library_path(&mut self) -> Result<String, Error> {
        Ok(self.server()?.library)
    }

    /// How many items a listing holds, without fetching them.
    /// Everything the server knows about one track: play counts, dates and how the file is encoded.
    pub fn track_details(&mut self, rating_key: &str) -> Result<Value, Error> {
        let body = self.server_request("GET", &format!("/library/metadata/{rating_key}"))?;
        Ok(body["MediaContainer"]["Metadata"][0].clone())
    }

    /// The most played tracks (type 10), artists (8) or albums (9), most first.
    fn most_played(&mut self, library: &str, kind: u8) -> Result<Vec<Played>, Error> {
        let body = self.server_request("GET", &format!("{library}/all?type={kind}&sort=viewCount:desc&X-Plex-Container-Start=0&X-Plex-Container-Size=40"))?;
        Ok(parse_most_played(&body, kind))
    }

    /// The size of the library and what has been played most. `today` and `week`
    /// are the moments (seconds since 1970) those two counts start from.
    pub fn library_stats(&mut self, today: i64, week: i64) -> Result<LibraryStats, Error> {
        let library = self.server()?.library;
        let section = library.rsplit('/').next().unwrap_or("").to_string();
        let plays_since = |client: &mut Self, since: i64| client.count(&format!("/status/sessions/history/all?librarySectionID={section}&viewedAt%3E={since}")).unwrap_or(0);
        Ok(LibraryStats {
            artists: self.count(&format!("{library}/all?type=8"))?,
            albums: self.count(&format!("{library}/all?type=9"))?,
            tracks: self.count(&format!("{library}/all?type=10"))?,
            played: self.count(&format!("{library}/all?type=10&viewCount%3E=1"))?,
            plays_today: plays_since(self, today),
            recent_plays: plays_since(self, week),
            top_tracks: self.most_played(&library, 10)?,
            top_artists: self.most_played(&library, 8)?,
            top_albums: self.most_played(&library, 9)?,
        })
    }

    pub fn count(&mut self, path: &str) -> Result<usize, Error> {
        let body = self.server_request("GET", &with(path, "X-Plex-Container-Start=0&X-Plex-Container-Size=0"))?;
        let container = &body["MediaContainer"];
        Ok(container["totalSize"].as_u64().or(container["size"].as_u64()).unwrap_or(0) as usize)
    }

    /// The values of a tag (genre, style, mood, record label) in use: (name, key).
    pub fn tags(&mut self, path: &str) -> Result<Vec<(String, String)>, Error> {
        let body = self.server_request("GET", path)?;
        Ok(list(&body["MediaContainer"]["Directory"])
            .iter()
            .filter_map(|tag| Some((tag["title"].as_str()?.to_string(), text(&tag["key"])?)))
            .collect())
    }

    /// Audio playlists that hold something: (name, track count, server path).
    pub fn playlists(&mut self) -> Result<Vec<(String, usize, String)>, Error> {
        let saved = self.server_request("GET", "/playlists?playlistType=audio")?;
        Ok(list(&saved["MediaContainer"]["Metadata"])
            .iter()
            .filter_map(|playlist| {
                let count = playlist["leafCount"].as_u64().unwrap_or(0) as usize;
                let path = format!("/playlists/{}/items", text(&playlist["ratingKey"])?);
                (count > 0).then_some((playlist["title"].as_str()?.to_string(), count, path))
            })
            .collect())
    }

    /// Every artist or album a listing holds, in the server's order.
    pub fn entries(&mut self, path: &str) -> Result<Vec<Entry>, Error> {
        let body = self.server_request("GET", &with(path, "excludeFields=summary"))?;
        Ok(list(&body["MediaContainer"]["Metadata"])
            .iter()
            .filter_map(|entry| {
                let album = entry["type"].as_str() == Some("album");
                let year = entry["year"].as_i64().unwrap_or(0);
                Some(Entry {
                    title: entry["title"].as_str()?.to_string(),
                    owner: entry["parentTitle"].as_str().unwrap_or("").to_string(),
                    detail: if album {
                        if year > 0 { year.to_string() } else { String::new() }
                    } else {
                        entry["Genre"][0]["tag"].as_str().unwrap_or("").to_string()
                    },
                    sort: entry["titleSort"].as_str().or(entry["title"].as_str()).unwrap_or("").to_string(),
                    thumb: entry["thumb"].as_str().map(str::to_string),
                    key: text(&entry["ratingKey"])?,
                })
            })
            .collect())
    }

    /// Part of a long list of tracks: the list's full length, and `size` tracks from `start`.
    pub fn track_page(&mut self, path: &str, start: usize, size: usize) -> Result<(usize, Vec<Track>), Error> {
        let window = format!("excludeFields=summary&X-Plex-Container-Start={start}&X-Plex-Container-Size={size}");
        let body = self.server_request("GET", &with(path, &window))?;
        let container = &body["MediaContainer"];
        let total = container["totalSize"].as_u64().or(container["size"].as_u64()).unwrap_or(0) as usize;
        Ok((total, parse_tracks(&body)))
    }

    /// Artists, albums and tracks in the music library matching some words,
    /// in the server's order of relevance, at most `limit` of each.
    pub fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Found>, Error> {
        let library = self.server()?.library;
        let section = library.rsplit('/').next().unwrap_or("").to_string();
        let request = format!("/hubs/search?query={}&sectionId={section}&limit={limit}", encode(query));
        let body = self.server_request("GET", &request)?;
        let mut found = Vec::new();
        for hub in list(&body["MediaContainer"]["Hub"]) {
            let kind = match hub["type"].as_str() {
                Some("artist") => 0,
                Some("album") => 1,
                Some("track") => 2,
                _ => continue,
            };
            for item in list(&hub["Metadata"]) {
                // The server also searches its film and television libraries.
                if text(&item["librarySectionID"]).as_deref() != Some(section.as_str()) {
                    continue;
                }
                let (Some(title), Some(key)) = (item["title"].as_str(), text(&item["ratingKey"])) else { continue };
                let track = if kind == 2 { parse_track(item) } else { None };
                found.push(Found {
                    kind,
                    title: title.to_string(),
                    owner: match &track {
                        Some(track) => track.artist.clone(),
                        None => item["parentTitle"].as_str().unwrap_or("").to_string(),
                    },
                    albums: item["childCount"].as_u64().unwrap_or(0) as usize,
                    thumb: item["thumb"].as_str().map(str::to_string),
                    key,
                    track,
                });
            }
        }
        Ok(found)
    }

    /// Tracks that go with an artist's, for the Related list, the endless queue and the
    /// jukebox. The pool is meant to be wide and to differ from one asking to the next:
    /// a random handful from the artist's better known songs, the same from a dozen
    /// similar artists in the library (a different dozen each time when there are more),
    /// taken in turn, and every fifth song one by anybody of the same genre and decade.
    /// `skip` (the playing track) is left out.
    pub fn related(&mut self, artist_key: &str, skip: &str) -> Result<Vec<Track>, Error> {
        let library = self.server()?.library;
        let mut dice = Dice::new();
        let best = |artist: &str| {
            format!(
                "{library}/all?artist.id={artist}&type=10&sort=ratingCount:desc&group=title\
                 &X-Plex-Container-Start=0&X-Plex-Container-Size={RELATED_DEPTH}"
            )
        };
        // One group of tracks per artist, the playing artist's first.
        let mut own = parse_tracks(&self.server_request("GET", &best(artist_key))?);
        dice.keep(&mut own, RELATED_OWN);
        let mut groups = vec![own];
        let artist = self.server_request("GET", &format!("/library/metadata/{artist_key}"))?;
        let artist = &artist["MediaContainer"]["Metadata"][0];
        let mut similar: Vec<String> = list(&artist["Similar"]).iter().filter_map(|similar| similar["tag"].as_str().map(str::to_string)).collect();
        dice.shuffle(&mut similar);
        let mut matched = 0;
        for name in similar.into_iter().take(RELATED_LOOKUPS) {
            if matched == RELATED_ARTISTS {
                break;
            }
            // The server matches part of a name; only the artist of exactly this name will do.
            let Ok(found) = self.server_request("GET", &format!("{library}/all?type=8&title={}", encode(&name))) else { continue };
            let same = list(&found["MediaContainer"]["Metadata"])
                .iter()
                .find(|entry| entry["title"].as_str().is_some_and(|title| title.eq_ignore_ascii_case(&name)))
                .and_then(|entry| text(&entry["ratingKey"]));
            let Some(id) = same else { continue };
            matched += 1;
            if let Ok(body) = self.server_request("GET", &best(&id)) {
                let mut theirs = parse_tracks(&body);
                dice.keep(&mut theirs, RELATED_EACH);
                groups.push(theirs);
            }
        }
        // Deal them out in turn, so no artist fills a stretch of the list.
        let dealt = deal(groups);
        // Songs by anybody, of the artist's kind of music and the song's years. Done as
        // well as it can be: without a genre the server knows, there are none.
        let genres: Vec<String> = list(&artist["Genre"]).iter().filter_map(|genre| genre["tag"].as_str().map(str::to_lowercase)).collect();
        let wild = self.wildcards(&genres, skip, dealt.len() / (RELATED_WILD_EVERY - 1) + 1).unwrap_or_default();
        let mut tracks = salted(dealt, wild, RELATED_WILD_EVERY);
        // A song often appears on several albums; one of each is enough.
        let mut seen = std::collections::HashSet::new();
        // (Typeset and plain quotation marks count as the same.)
        let plain = |name: &str| name.to_lowercase().replace(['“', '”'], "\"").replace(['‘', '’'], "'");
        tracks.retain(|track| track.rating_key != skip && seen.insert((plain(&track.title), plain(&track.artist))));
        Ok(tracks)
    }

    /// Random songs from albums of one of `genres` (names in lower case), of the decade
    /// of the album `track` is on when that is known.
    fn wildcards(&mut self, genres: &[String], track: &str, size: usize) -> Result<Vec<Track>, Error> {
        let known = self.tag_ids("genre")?;
        let ids: Vec<&str> = genres.iter().filter_map(|genre| known.get(genre).map(String::as_str)).take(3).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = format!("album.genre={}", ids.join(","));
        let year = match track.is_empty() {
            true => None,
            false => self.server_request("GET", &format!("/library/metadata/{track}")).ok().and_then(|body| {
                let song = &body["MediaContainer"]["Metadata"][0];
                song["parentYear"].as_i64().or(song["year"].as_i64())
            }),
        };
        if let Some(year) = year.filter(|year| (1900..2100).contains(year)) {
            filter.push_str(&format!("&album.decade={}", year / 10 * 10));
        }
        self.random_tracks(&filter, size)
    }

    /// What a folder on disk holds: its sub-folders as (name, server path), and its tracks.
    pub fn folder(&mut self, path: &str) -> Result<(Vec<(String, String)>, Vec<Track>), Error> {
        let body = self.server_request("GET", &with(path, "excludeFields=summary"))?;
        let folders = list(&body["MediaContainer"]["Metadata"])
            .iter()
            .filter(|entry| entry["ratingKey"].is_null())
            .filter_map(|entry| Some((entry["title"].as_str()?.to_string(), entry["key"].as_str()?.to_string())))
            .collect();
        Ok((folders, parse_tracks(&body)))
    }

    /// For a listing sorted by name: each first letter and how many items start with it.
    pub fn first_letters(&mut self, path: &str) -> Result<Vec<(String, usize)>, Error> {
        let body = self.server_request("GET", path)?;
        Ok(list(&body["MediaContainer"]["Directory"])
            .iter()
            .filter_map(|letter| Some((letter["title"].as_str()?.to_string(), letter["size"].as_u64()? as usize)))
            .collect())
    }

    /// Lyrics for a track. Makes at most two requests and never retries:
    /// the lyrics service throttles clients that ask too often.
    pub fn lyrics(&mut self, rating_key: &str) -> Result<Lyrics, Error> {
        let metadata = self.server_request("GET", &format!("/library/metadata/{rating_key}"))?;
        let track = &metadata["MediaContainer"]["Metadata"][0];
        let streams: Vec<&Value> = list(&track["Media"])
            .iter()
            .flat_map(|media| list(&media["Part"]))
            .flat_map(|part| list(&part["Stream"]))
            .filter(|stream| stream["streamType"].as_i64() == Some(4))
            .collect();
        let timed = |stream: &&Value| text(&stream["timed"]).as_deref() == Some("1") || stream["timed"].as_bool() == Some(true);
        let Some(key) = streams
            .iter()
            .find(|s| timed(s))
            .or(streams.first())
            .and_then(|stream| stream["key"].as_str())
        else {
            return Ok(Lyrics::None);
        };
        match self.server_request("GET", key) {
            Ok(body) => {
                let lines = parse_lyrics(&body);
                Ok(if lines.is_empty() { Lyrics::Unavailable } else { Lyrics::Lines(lines) })
            }
            Err(_) => Ok(Lyrics::Unavailable),
        }
    }

    /// Fetch and decode artwork at roughly `size` pixels square. Returns RGBA8 pixels.
    pub fn artwork(&mut self, thumb: &str, size: u32) -> Result<(Vec<u8>, u32, u32), Error> {
        let server = self.server()?;
        let scaled = format!(
            "{}/photo/:/transcode?width={size}&height={size}&minSize=1&upscale=1&url={}",
            server.base,
            encode(thumb)
        );
        let bytes = match self.fetch(&scaled, &server.token) {
            Ok(bytes) => bytes,
            Err(_) => self.fetch(&format!("{}{}", server.base, thumb), &server.token)?,
        };
        let decoded = image::load_from_memory(&bytes)?.to_rgba8();
        let (width, height) = decoded.dimensions();
        Ok((decoded.into_raw(), width, height))
    }

    fn fetch(&self, url: &str, token: &str) -> Result<Vec<u8>, Error> {
        let mut response = self
            .agent
            .get(url)
            .header("X-Plex-Token", token)
            .header("X-Plex-Client-Identifier", CLIENT_ID)
            .call()?;
        Ok(response.body_mut().read_to_vec()?)
    }
}

/// The server sends lyrics as `MediaContainer.Lyrics` holding `Line` entries,
/// each with an optional `startOffset` (ms) and its words in `Span[].text`.
fn parse_lyrics(body: &Value) -> Vec<LyricLine> {
    let lyrics = &body["MediaContainer"]["Lyrics"];
    let lyrics = if lyrics.is_array() { &lyrics[0] } else { lyrics };
    list(&lyrics["Line"])
        .iter()
        .map(|line| LyricLine {
            start_ms: line["startOffset"].as_i64().or_else(|| text(&line["startOffset"])?.parse().ok()),
            text: list(&line["Span"])
                .iter()
                .filter_map(|span| span["text"].as_str())
                .collect::<Vec<_>>()
                .join(" "),
        })
        .collect()
}

/// What a listing sorted by play count holds, for tracks (type 10), artists (8) or
/// albums (9): at most 25 entries, each with whatever the listing says about it.
fn parse_most_played(body: &Value, kind: u8) -> Vec<Played> {
    let mut found: Vec<Played> = Vec::new();
    for item in list(&body["MediaContainer"]["Metadata"]) {
        // A track is named with its artist, an album with its artist; an artist stands alone.
        let artist = if kind == 8 { None } else { text(&item[if kind == 10 { "grandparentTitle" } else { "parentTitle" }]) };
        let entry = Played {
            title: text(&item["title"]).unwrap_or_default(),
            artist: artist.unwrap_or_default(),
            album: if kind == 10 { text(&item["parentTitle"]).unwrap_or_default() } else { String::new() },
            rating_key: text(&item["ratingKey"]).unwrap_or_default(),
            duration_ms: if kind == 10 { item["duration"].as_i64().unwrap_or(0) } else { 0 },
            last_played: item["lastViewedAt"].as_i64().unwrap_or(0),
            plays: item["viewCount"].as_i64().unwrap_or(0),
        };
        // The same song on two albums is listed once.
        if entry.plays > 0 && !found.iter().any(|known| known.label() == entry.label()) {
            found.push(entry);
        }
    }
    found.truncate(25);
    found
}

fn parse_tracks(body: &Value) -> Vec<Track> {
    list(&body["MediaContainer"]["Metadata"]).iter().filter_map(parse_track).collect()
}

fn parse_track(track: &Value) -> Option<Track> {
    {
        {
            Some(Track {
                title: track["title"].as_str()?.to_string(),
                artist: track["originalTitle"]
                    .as_str()
                    .or(track["grandparentTitle"].as_str())
                    .unwrap_or("")
                    .to_string(),
                album: track["parentTitle"].as_str().unwrap_or("").to_string(),
                duration_ms: track["duration"].as_i64().unwrap_or(0),
                rating_key: text(&track["ratingKey"])?,
                album_key: text(&track["parentRatingKey"]).unwrap_or_default(),
                artist_key: text(&track["grandparentRatingKey"]).unwrap_or_default(),
                item_id: text(&track["playQueueItemID"]).unwrap_or_default(),
                rating: track["userRating"].as_f64().unwrap_or(0.0).round() as i32,
                index: track["index"].as_i64().unwrap_or(0),
            })
        }
    }
}

/// A play queue. Entries without a queue id cannot be jumped to and are left out.
fn parse_queue(body: &Value) -> Queue {
    let container = &body["MediaContainer"];
    // e.g. "library://x/item/%2Flibrary%2Fmetadata%2F38221"; stations use "/station/".
    let source = container["playQueueSourceURI"]
        .as_str()
        .and_then(|uri| uri.split_once("/item/"))
        .map(|(_, path)| decode(path))
        .filter(|path| path.starts_with('/'));
    Queue {
        tracks: parse_tracks(body).into_iter().filter(|track| !track.item_id.is_empty()).collect(),
        shuffled: container["playQueueShuffled"].as_bool().unwrap_or(false),
        can_shuffle: container["allowShuffle"].as_bool().unwrap_or(true) && source.is_some(),
        total: container["playQueueTotalCount"].as_u64().unwrap_or(0) as usize,
        source,
    }
}

/// As many rows as a whole play queue is read in.
const QUEUE_WHOLE: u32 = 2000;

/// The songs of `before` that a queue rebuilt from the same source no longer holds: what
/// was added to it since. In their order, each as often as it was added.
fn added_since(before: &[Track], rebuilt: &[Track]) -> Vec<String> {
    let mut held: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for song in rebuilt {
        *held.entry(song.rating_key.as_str()).or_default() += 1;
    }
    let mut extra = Vec::new();
    for song in before {
        match held.get_mut(song.rating_key.as_str()) {
            Some(left) if *left > 0 => *left -= 1,
            _ => extra.push(song.rating_key.clone()),
        }
    }
    extra
}

/// The request never got an answer (no connection, timed out), as opposed to an answer
/// that said no.
fn unreached(error: &Error) -> bool {
    !matches!(error.downcast_ref::<ureq::Error>(), Some(ureq::Error::StatusCode(_)) | None)
}

/// The server answered that it cannot just now: too busy, or something between here and it.
fn busy(error: &Error) -> bool {
    matches!(error.downcast_ref::<ureq::Error>(), Some(ureq::Error::StatusCode(408 | 429 | 502 | 503 | 504)))
}

/// The server answered, and the answer was no.
fn refused(error: &Error) -> bool {
    matches!(error.downcast_ref::<ureq::Error>(), Some(ureq::Error::StatusCode(_)))
}

/// A server's addresses in the order to try them: on this network first, a relay last.
fn addresses(connections: &[Value]) -> Vec<String> {
    let rank = |c: &Value| match (c["local"].as_bool() == Some(true), c["relay"].as_bool() == Some(true)) {
        (true, false) => 0,
        (false, false) => 1,
        _ => 2,
    };
    let mut listed: Vec<(i32, String)> = connections
        .iter()
        .filter_map(|c| Some((rank(c), c["uri"].as_str()?.trim_end_matches('/').to_string())))
        .filter(|(_, uri)| !uri.is_empty())
        .collect();
    listed.sort_by_key(|(rank, _)| *rank);
    listed.into_iter().map(|(_, uri)| uri).collect()
}

/// The host and port of a server address, the port being the scheme's own when none is written.
fn address_and_port(protocol: &str, rest: &str) -> (String, String) {
    let host = rest.split('/').next().unwrap_or(rest);
    match host.rsplit_once(':') {
        Some((address, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => (address.to_string(), port.to_string()),
        _ => (host.to_string(), if protocol == "https" { "443" } else { "80" }.to_string()),
    }
}

/// Undo percent-encoding.
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| value.get(i + 1..i + 3)).flatten();
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One selectable value of a Plexamp setting.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub detail: String,
}

/// Plexamp lists choices as rows of `[value, label, _, _, description]`.
fn parse_choices(rows: &Value) -> Vec<Choice> {
    list(rows)
        .iter()
        .filter_map(|row| {
            Some(Choice {
                value: setting_text(&row[0]),
                label: row[1].as_str()?.to_string(),
                detail: row[4].as_str().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// A setting's value in the form Plexamp accepts back in a query string.
pub fn setting_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// A JSON array as a slice, or empty when the field is missing.
fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// A JSON string or number as text. The server is not consistent about which it sends.
fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_timeline(xml: &str) -> Result<Snapshot, Error> {
    let doc = roxmltree::Document::parse(xml)?;
    let timeline = doc
        .descendants()
        .find(|n| n.has_tag_name("Timeline") && n.attribute("type") == Some("music"))
        .ok_or("no music timeline in response")?;
    let number = |name: &str| timeline.attribute(name).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);

    let mut snapshot = Snapshot {
        state: timeline.attribute("state").unwrap_or("stopped").to_string(),
        position_ms: number("time").max(0),
        duration_ms: number("duration").max(0),
        volume: number("volume") as i32,
        rating_key: timeline.attribute("ratingKey").map(str::to_string),
        repeat: number("repeat") as i32,
        queue_id: timeline.attribute("playQueueID").map(str::to_string),
        queue_item_id: timeline.attribute("playQueueItemID").map(str::to_string),
        queue_version: timeline.attribute("playQueueVersion").map(str::to_string),
        ..Snapshot::default()
    };
    if let Some(track) = timeline.children().find(|n| n.has_tag_name("Track")) {
        let field = |name: &str| track.attribute(name).unwrap_or("").to_string();
        snapshot.title = field("title");
        snapshot.artist = field("grandparentTitle");
        snapshot.album = field("parentTitle");
        snapshot.artist_key = track.attribute("grandparentRatingKey").map(str::to_string);
        snapshot.album_key = track.attribute("parentRatingKey").map(str::to_string);
        snapshot.thumb = ["thumb", "parentThumb", "grandparentThumb"]
            .iter()
            .find_map(|name| track.attribute(*name))
            .map(str::to_string);
    }
    Ok(snapshot)
}

/// Add query parameters to a path that may already have some.
fn with(path: &str, query: &str) -> String {
    format!("{path}{}{query}", if path.contains('?') { '&' } else { '?' })
}

/// The queue last made here as a station from related songs, when the server had none to give.
static MADE_STATION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Whether this queue is a station that was made here.
pub fn made_station(queue_id: &str) -> bool {
    !queue_id.is_empty() && MADE_STATION.lock().unwrap().as_deref() == Some(queue_id)
}

/// How the Related pool is made: how far down an artist's songs (by how well known) are
/// in the running, how many of them are taken for the artist and for each similar artist,
/// how many similar artists, how many names are looked up to find them, and how often a
/// song by anybody of the same kind and years comes (every fifth).
const RELATED_DEPTH: usize = 25;
const RELATED_OWN: usize = 6;
const RELATED_EACH: usize = 3;
const RELATED_ARTISTS: usize = 12;
const RELATED_LOOKUPS: usize = 30;
const RELATED_WILD_EVERY: usize = 5;

/// Chance, for the Related pool: different each time it is asked.
struct Dice(u64);

impl Dice {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        Dice(nanos | 1)
    }

    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % limit.max(1) as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for place in (1..items.len()).rev() {
            items.swap(place, self.below(place + 1));
        }
    }

    /// Keep `count` of them, picked by chance, in a chance order.
    fn keep<T>(&mut self, items: &mut Vec<T>, count: usize) {
        self.shuffle(items);
        items.truncate(count);
    }
}

/// One from each group in turn until all are dealt.
fn deal(groups: Vec<Vec<Track>>) -> Vec<Track> {
    let mut tracks = Vec::new();
    let mut groups: Vec<_> = groups.into_iter().map(|group| group.into_iter()).collect();
    loop {
        let before = tracks.len();
        tracks.extend(groups.iter_mut().filter_map(|group| group.next()));
        if tracks.len() == before {
            return tracks;
        }
    }
}

/// `tracks` with one of `wild` as every `every`th song, for as long as there are any.
fn salted(tracks: Vec<Track>, wild: Vec<Track>, every: usize) -> Vec<Track> {
    let mut wild = wild.into_iter();
    let mut mixed = Vec::new();
    for track in tracks {
        if mixed.len() % every == every - 1 {
            mixed.extend(wild.next());
        }
        mixed.push(track);
    }
    mixed
}

/// A fresh identifier in the usual 8-4-4-4-12 shape, which the server wants for each new station.
fn random_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut state = nanos ^ COUNT.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let (a, b) = (next(), next());
    format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}", a >> 32, a & 0xffff, (a >> 16) & 0xfff, 0x8000 | (b & 0x3fff), b >> 16)
}

/// Percent-encode a query value.
pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_player_address_without_a_scheme_is_not_used() {
        assert_eq!(player_url(None), PLAYER_URL);
        assert_eq!(player_url(Some(String::new())), PLAYER_URL);
        assert_eq!(player_url(Some("/tmp".into())), PLAYER_URL);
        assert_eq!(player_url(Some("//host:32500".into())), PLAYER_URL);
        assert_eq!(player_url(Some("http://10.0.0.5:32500/".into())), "http://10.0.0.5:32500");
    }

    #[test]
    fn a_server_address_without_a_port_takes_the_schemes() {
        assert_eq!(address_and_port("http", "192.168.1.9:32400"), ("192.168.1.9".into(), "32400".into()));
        assert_eq!(address_and_port("https", "music.example.org"), ("music.example.org".into(), "443".into()));
        assert_eq!(address_and_port("http", "music.example.org/plex"), ("music.example.org".into(), "80".into()));
    }

    #[test]
    fn server_addresses_are_tried_local_first_and_relays_last() {
        let listed = serde_json::json!([
            {"uri": "https://relay.example:8443", "local": false, "relay": true},
            {"uri": "https://far.example:32400/", "local": false, "relay": false},
            {"uri": "http://172.17.0.2:32400", "local": true, "relay": false},
            {"uri": "http://192.168.1.9:32400", "local": true, "relay": false},
            {"local": true},
        ]);
        assert_eq!(
            addresses(listed.as_array().unwrap()),
            ["http://172.17.0.2:32400", "http://192.168.1.9:32400", "https://far.example:32400", "https://relay.example:8443"]
        );
    }

    #[test]
    fn the_server_address_that_answers_is_the_one_used() {
        // Something that answers on a port of this machine, and a port nothing listens on.
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let shut = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (open_at, shut_at) = (open.local_addr().unwrap(), shut.local_addr().unwrap());
        drop(shut);
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in open.incoming().flatten().take(1) {
                let mut stream = stream;
                let _ = stream.read(&mut [0u8; 512]);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let client = Client::new(Config { player_url: PLAYER_URL.into(), settings_dir: PathBuf::from("/nonexistent"), settings_ssh: None });
        let both = [format!("http://{shut_at}"), format!("http://{open_at}")];
        assert_eq!(client.answering(&both), Some(both[1].clone()));
        // One address is not asked at all, and with none answering the first stands.
        assert_eq!(client.answering(&both[..1]), Some(both[0].clone()));
        assert_eq!(client.answering(&[both[0].clone(), both[0].clone()]), Some(both[0].clone()));
        assert_eq!(client.answering(&[]), None);
    }

    #[test]
    fn signing_out_makes_a_client_let_go_of_its_server() {
        let folder = std::env::temp_dir().join(format!("faceplate-signout-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let resources = serde_json::json!([{
            "provides": "server", "clientIdentifier": "abc", "accessToken": "t",
            "connections": [{"uri": "http://127.0.0.1:9", "local": true, "relay": false}],
        }]);
        std::fs::write(folder.join("%40Plexamp%3Aresources"), resources.to_string()).unwrap();
        std::fs::write(folder.join("%40Plexamp%3Aserver%3Alibrary"), "\"S/library/sections/4\"").unwrap();
        let mut client = Client::new(Config { player_url: PLAYER_URL.into(), settings_dir: folder.clone(), settings_ssh: None });
        assert_eq!(client.server().unwrap().id, "abc");
        // The sign-in goes, and the next look finds nothing however lately it was read.
        std::fs::remove_file(folder.join("%40Plexamp%3Aresources")).unwrap();
        assert!(client.server().is_ok(), "still inside the time a read is trusted for");
        forget_servers();
        assert!(client.server().is_err());
        assert!(client.server.is_none());
        // And without being told: once the time is up, a missing sign-in is not papered over.
        std::fs::write(folder.join("%40Plexamp%3Aresources"), resources.to_string()).unwrap();
        assert!(client.server().is_ok());
        std::fs::remove_file(folder.join("%40Plexamp%3Aresources")).unwrap();
        client.server_read = None;
        assert!(client.server().is_err());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn songs_added_to_a_queue_are_found_again_after_a_rebuild() {
        let song = |key: &str| Track { rating_key: key.into(), ..Track::default() };
        let before = [song("1"), song("9"), song("2"), song("3"), song("2"), song("7")];
        let rebuilt = [song("3"), song("1"), song("2")];
        assert_eq!(added_since(&before, &rebuilt), ["9", "2", "7"]);
        assert!(added_since(&rebuilt, &before).is_empty());
    }

    #[test]
    fn only_an_answer_of_no_counts_as_a_refusal() {
        let no: Error = ureq::Error::StatusCode(400).into();
        let lost: Error = ureq::Error::Timeout(ureq::Timeout::Global).into();
        let other: Error = "play queue is empty".into();
        assert!(refused(&no) && !unreached(&no));
        assert!(!refused(&lost) && unreached(&lost));
        assert!(!refused(&other) && !unreached(&other));
        // A server that is only busy has refused nothing for good.
        let later: Error = ureq::Error::StatusCode(503).into();
        assert!(busy(&later) && !busy(&no));
    }

    use super::*;

    #[test]
    fn the_related_pool_is_dealt_in_turn_with_a_stranger_every_fifth() {
        let song = |key: &str| Track { rating_key: key.into(), ..Track::default() };
        let keys = |tracks: Vec<Track>| tracks.into_iter().map(|track| track.rating_key).collect::<Vec<_>>().join(" ");
        let dealt = deal(vec![vec![song("a1"), song("a2"), song("a3")], vec![song("b1")], vec![song("c1"), song("c2")]]);
        assert_eq!(keys(dealt.clone()), "a1 b1 c1 a2 c2 a3");
        assert_eq!(keys(salted(dealt.clone(), vec![song("w1"), song("w2"), song("w3")], 5)), "a1 b1 c1 a2 w1 c2 a3");
        // No strangers to be had: the pool as it was.
        assert_eq!(keys(salted(dealt, Vec::new(), 5)), "a1 b1 c1 a2 c2 a3");
    }

    #[test]
    fn chance_keeps_some_of_each_and_loses_none_in_a_shuffle() {
        let mut dice = Dice(0x1234_5678_9ABC_DEF1);
        let mut all: Vec<usize> = (0..25).collect();
        dice.shuffle(&mut all);
        assert_ne!(all, (0..25).collect::<Vec<_>>());
        let mut sorted = all.clone();
        sorted.sort();
        assert_eq!(sorted, (0..25).collect::<Vec<_>>());
        // Over many goes every place in the 25 gets taken, not only the first few.
        let mut taken = [false; 25];
        for _ in 0..200 {
            let mut some: Vec<usize> = (0..25).collect();
            dice.keep(&mut some, 3);
            assert_eq!(some.len(), 3);
            some.iter().for_each(|place| taken[*place] = true);
        }
        assert!(taken.iter().all(|taken| *taken));
        let mut few = vec![1, 2];
        dice.keep(&mut few, 6);
        assert_eq!(few.len(), 2);
    }

    const PLAYING: &str = r#"<MediaContainer commandID="3"><Timeline state="playing" duration="259738" time="3409" playQueueID="9" type="music" volume="15" shuffle="0" repeat="0" machineIdentifier="abc123" protocol="https" address="192-168-1-42.example.plex.direct" port="32400"><Track title="Vesuvius" grandparentTitle="David Lanz" parentTitle="Skyline Firedance" thumb="/library/metadata/38331/thumb/1796166418"><Media/></Track></Timeline><Timeline type="video" state="stopped"/></MediaContainer>"#;
    const STOPPED: &str = r#"<MediaContainer commandID="1"><Timeline state="stopped" time="-1000" type="music" itemType="music" volume="100" shuffle="1" repeat="0"/><Timeline type="video" state="stopped"/></MediaContainer>"#;

    #[test]
    fn parses_a_playing_timeline() {
        let s = parse_timeline(PLAYING).unwrap();
        assert!(s.playing() && s.has_track());
        assert_eq!((s.position_ms, s.duration_ms, s.volume), (3409, 259738, 15));
        assert_eq!((s.title.as_str(), s.artist.as_str(), s.album.as_str()), ("Vesuvius", "David Lanz", "Skyline Firedance"));
        assert_eq!(s.thumb.as_deref(), Some("/library/metadata/38331/thumb/1796166418"));
    }

    #[test]
    fn parses_a_stopped_timeline() {
        let s = parse_timeline(STOPPED).unwrap();
        assert!(!s.playing() && !s.has_track());
        assert_eq!((s.position_ms, s.volume), (0, 100));
        assert!(s.thumb.is_none());
    }

    #[test]
    fn reads_queue_state_from_the_timeline() {
        let xml = r#"<MediaContainer><Timeline state="paused" time="1" duration="2" playQueueItemID="375" ratingKey="34798" playQueueID="12" playQueueVersion="2" type="music" volume="33" shuffle="1" repeat="2" controllable="volume,shuffle,repeat"/></MediaContainer>"#;
        let s = parse_timeline(xml).unwrap();
        assert_eq!(s.repeat, 2);
        assert_eq!((s.queue_id.as_deref(), s.queue_item_id.as_deref(), s.queue_version.as_deref()), (Some("12"), Some("375"), Some("2")));
    }

    #[test]
    fn parses_a_play_queue() {
        let body = serde_json::json!({"MediaContainer": {"playQueueShuffled": true, "playQueueSourceURI": "library://x/item/%2Flibrary%2Fmetadata%2F38221", "Metadata": [
            {"title": "One", "grandparentTitle": "Band", "duration": 1000, "ratingKey": "5", "playQueueItemID": 70, "userRating": 8.0, "parentRatingKey": "3", "grandparentRatingKey": 2, "index": 4},
            {"title": "Two", "grandparentTitle": "Various Artists", "originalTitle": "Guest", "ratingKey": 6, "playQueueItemID": 71},
            {"title": "No queue id", "ratingKey": "7"}
        ]}});
        let parsed = parse_queue(&body);
        assert!(parsed.shuffled && parsed.can_shuffle);
        assert_eq!(parsed.source.as_deref(), Some("/library/metadata/38221"));
        let station = serde_json::json!({"MediaContainer": {"allowShuffle": false, "playQueueSourceURI": "library://x/station/%2Flibrary%2Fsections%2F4%2Fstations%2F8"}});
        assert!(!parse_queue(&station).can_shuffle && parse_queue(&station).source.is_none());
        let queue = parsed.tracks;
        assert_eq!(queue.len(), 2);
        assert_eq!((queue[0].artist.as_str(), queue[0].duration_ms, queue[0].item_id.as_str()), ("Band", 1000, "70"));
        assert_eq!((queue[1].artist.as_str(), queue[1].rating_key.as_str()), ("Guest", "6"));
        assert_eq!((queue[0].rating, queue[0].album_key.as_str(), queue[0].artist_key.as_str(), queue[0].index), (8, "3", "2", 4));
        assert_eq!((queue[1].rating, parse_tracks(&body).len()), (0, 3));
    }

    #[test]
    fn keeps_the_parts_of_what_is_played_most() {
        let body = serde_json::json!({ "MediaContainer": { "Metadata": [
            { "ratingKey": "11", "title": "Song", "grandparentTitle": "Band", "parentTitle": "First Album", "duration": 254000, "viewCount": 47, "lastViewedAt": 1700000000 },
            // The same song on another album is listed once, under the first.
            { "ratingKey": "12", "title": "Song", "grandparentTitle": "Band", "parentTitle": "Best Of", "duration": 254000, "viewCount": 40 },
            { "ratingKey": 13, "title": "Other", "grandparentTitle": "Band", "viewCount": 3 },
            { "ratingKey": "14", "title": "Unplayed", "grandparentTitle": "Band", "viewCount": 0 },
            { "ratingKey": "15", "title": "Never", "grandparentTitle": "Band" }
        ] } });
        let tracks = parse_most_played(&body, 10);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0], Played { title: "Song".into(), artist: "Band".into(), album: "First Album".into(), rating_key: "11".into(), duration_ms: 254000, last_played: 1700000000, plays: 47 });
        assert_eq!((tracks[1].rating_key.as_str(), tracks[1].album.as_str(), tracks[1].duration_ms, tracks[1].last_played), ("13", "", 0, 0));
        // The one line the other themes show is what it always was.
        assert_eq!((tracks[0].label(), tracks[1].label()), ("Song \u{2013} Band".to_string(), "Other \u{2013} Band".to_string()));

        let body = serde_json::json!({ "MediaContainer": { "Metadata": [
            { "ratingKey": "21", "title": "Band", "parentTitle": "ignored", "viewCount": 391, "lastViewedAt": 5 },
            { "ratingKey": "22", "title": "Record", "parentTitle": "Band", "viewCount": 113, "duration": 99 }
        ] } });
        let artists = parse_most_played(&body, 8);
        assert_eq!((artists[0].label(), artists[0].artist.as_str(), artists[0].rating_key.as_str(), artists[0].last_played), ("Band".to_string(), "", "21", 5));
        let albums = parse_most_played(&body, 9);
        assert_eq!((albums[1].label(), albums[1].artist.as_str(), albums[1].album.as_str(), albums[1].duration_ms), ("Record \u{2013} Band".to_string(), "Band", "", 0));

        let many: Vec<Value> = (0..40).map(|n| serde_json::json!({ "ratingKey": n, "title": format!("Track {n}"), "viewCount": 100 - n })).collect();
        assert_eq!(parse_most_played(&serde_json::json!({ "MediaContainer": { "Metadata": many } }), 10).len(), 25);
    }

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode("/library/metadata/1/thumb/2"), "%2Flibrary%2Fmetadata%2F1%2Fthumb%2F2");
    }

    #[test]
    fn parses_timed_and_untimed_lyrics() {
        let timed = serde_json::json!({"MediaContainer": {"Lyrics": [{"timed": "1", "Line": [
            {"startOffset": 1200, "endOffset": 3400, "Span": [{"text": "first placeholder line"}]},
            {"startOffset": 3400},
            {"startOffset": "5600", "Span": [{"text": "second"}, {"text": "placeholder"}]}
        ]}]}});
        let lines = parse_lyrics(&timed);
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].start_ms, lines[0].text.as_str()), (Some(1200), "first placeholder line"));
        assert_eq!((lines[1].start_ms, lines[1].text.as_str()), (Some(3400), ""));
        assert_eq!((lines[2].start_ms, lines[2].text.as_str()), (Some(5600), "second placeholder"));

        let untimed = serde_json::json!({"MediaContainer": {"Lyrics": {"Line": [{"Span": [{"text": "only line"}]}]}}});
        assert_eq!(parse_lyrics(&untimed), vec![LyricLine { start_ms: None, text: "only line".into() }]);
        assert!(parse_lyrics(&serde_json::json!({"MediaContainer": {}})).is_empty());
    }

    #[test]
    fn parses_setting_choices() {
        let rows = serde_json::json!([
            ["hw:0,0", "vc4-hdmi-0: MAI PCM i2s-hifi-0", ""],
            [2, "16 point sinc", null, null, "Audio bliss"],
            [4, "+4 dB", null, "+4 dB", "Default"]
        ]);
        let choices = parse_choices(&rows);
        assert_eq!(choices.len(), 3);
        assert_eq!((choices[0].value.as_str(), choices[0].detail.as_str()), ("hw:0,0", ""));
        assert_eq!((choices[1].value.as_str(), choices[1].label.as_str(), choices[1].detail.as_str()), ("2", "16 point sinc", "Audio bliss"));
        assert_eq!(setting_text(&serde_json::json!(true)), "true");
    }

    #[test]
    fn reads_ids_sent_as_text_or_number() {
        assert_eq!(text(&serde_json::json!("38355")).as_deref(), Some("38355"));
        assert_eq!(text(&serde_json::json!(9)).as_deref(), Some("9"));
        assert_eq!(text(&serde_json::json!(null)), None);
    }
}
