//! The jukebox: a small web page guests open on their phones (by scanning a
//! code on the player's screen) to see what is coming up, add songs and vote
//! songs up the queue.
//!
//! What a guest can do is deliberately narrow. They can look, search, add a
//! song, browse the library and vote. There is nothing here that skips, removes, pauses, changes a
//! setting or touches the library. The page is only served while the jukebox
//! is switched on, and only to addresses on the local network.
//!
//! The web server is a few dozen lines of its own, so that every limit is in
//! plain sight: a request is its first lines and nothing more (no body is ever
//! read), it must arrive within seconds, and each phone gets only so many
//! answers. A guest can only ask about songs, albums, artists and covers the
//! jukebox itself has shown, so nothing else on the Plex server is in reach.
//!
//! Order of play: each guest may vote an upcoming song up or down, once, and a
//! song a guest adds starts with that guest's vote. A song's score is its ups
//! less its downs. Songs with a score above nothing play first, highest first;
//! a song voted back to nothing leads the songs nobody has voted on; a song
//! below nothing sinks behind them.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::plexamp::{Client, Config, Queue, Snapshot, Track};

pub const PORT: u16 = 8090;
const PAGE: &str = include_str!("../web/jukebox.html");
/// How many upcoming songs a guest is shown, and how many search results.
const SHOWN: usize = 30;
const FOUND: usize = 20;
/// A guest must wait this long between adding songs.
const ADD_EVERY: Duration = Duration::from_secs(8);
const QUEUE_WINDOW: u32 = 80;
/// How long a list of artists, albums or genres is kept before it is asked for again.
const LIST_KEPT: Duration = Duration::from_secs(600);
/// A request is its first line and headers: this many bytes at most, within this long.
const HEAD_LIMIT: usize = 8 * 1024;
const HEAD_WAIT: Duration = Duration::from_secs(4);
/// Threads that take connections, and requests that may wait their turn.
const DOORS: usize = 4;
const WAITING: usize = 24;
/// Each phone gets this many answers, and this many covers, in each stretch of time.
const RATE_WINDOW: Duration = Duration::from_secs(10);
const API_LIMIT: u32 = 50;
const ART_LIMIT: u32 = 400;
/// How many songs, albums and covers are remembered as shown before starting over.
const KNOWN_LIMIT: usize = 150_000;
/// What browsing fails with when asked for something the jukebox has not shown.
const STALE: &str = "not something the jukebox has shown";

/// Shared with the screen: whether the jukebox is on, and what guests have done.
#[derive(Default)]
pub struct Shared {
    pub on: AtomicBool,
    pub added: AtomicUsize,
    pub votes: AtomicUsize,
    /// Set from the screen to forget every vote and each guest's last add.
    pub reset: AtomicBool,
}

/// The address guests open, e.g. "http://192.168.1.56:8090", if this machine is on a network.
pub fn address() -> Option<String> {
    // Connecting a UDP socket sends nothing; it only picks the outgoing interface.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("10.255.255.255:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| format!("http://{ip}:{PORT}"))
}

/// A QR code for `text` as RGBA pixels: (pixels, width, height).
pub fn qr(text: &str) -> Option<(Vec<u8>, u32, u32)> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let modules = code.width();
    let colours = code.to_colors();
    // Each module is several pixels, with the quiet border the standard asks for.
    let (scale, border) = (8, 4);
    let side = (modules + 2 * border) * scale;
    let mut pixels = vec![255u8; side * side * 4];
    for (index, colour) in colours.iter().enumerate() {
        if *colour != qrcode::Color::Dark {
            continue;
        }
        let (column, row) = (index % modules + border, index / modules + border);
        for y in row * scale..(row + 1) * scale {
            for x in column * scale..(column + 1) * scale {
                let at = (y * side + x) * 4;
                pixels[at..at + 3].copy_from_slice(&[24, 20, 22]);
            }
        }
    }
    Some((pixels, side as u32, side as u32))
}

/// Only machines on the local network are answered.
fn local(peer: Option<&SocketAddr>) -> bool {
    match peer.map(|peer| peer.ip()) {
        Some(IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        Some(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
            // Loopback, unique local (fc00::/7) and link-local (fe80::/10).
            None => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
        },
        None => false,
    }
}

/// Undo percent-encoding in a query value ("+" is a space).
fn unescape(value: &str) -> String {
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
                out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One value from a query string.
fn param(query: &str, name: &str) -> Option<String> {
    query.split('&').filter_map(|pair| pair.split_once('=')).find(|(key, _)| *key == name).map(|(_, value)| unescape(value))
}

/// A path the artwork route will fetch: "/library/metadata/<number>/thumb", with
/// or without a version number after it. Nothing else on the server.
fn is_cover(thumb: &str) -> bool {
    let Some(rest) = thumb.strip_prefix("/library/metadata/") else { return false };
    let mut parts = rest.split('/');
    let (id, word, version) = (parts.next().unwrap_or(""), parts.next(), parts.next());
    digits(id) && word == Some("thumb") && version.is_none_or(digits) && parts.next().is_none()
}

/// What the jukebox has shown to guests. A guest may only ask about these, so a
/// made-up number cannot reach anything else the Plex server holds.
#[derive(Default)]
struct Known {
    tracks: HashSet<String>,
    albums: HashSet<String>,
    artists: HashSet<String>,
    genres: HashSet<String>,
    covers: HashSet<String>,
}

impl Known {
    /// Remember every song, album, artist, genre and cover in an answer.
    fn note(&mut self, body: &Value) {
        if self.tracks.len() + self.albums.len() + self.artists.len() + self.genres.len() + self.covers.len() > KNOWN_LIMIT {
            *self = Known::default();
        }
        self.take(body);
    }

    fn take(&mut self, body: &Value) {
        match body {
            Value::Array(items) => items.iter().for_each(|item| self.take(item)),
            Value::Object(map) => {
                if let (Some(kind), Some(key)) = (map.get("kind").and_then(Value::as_str), map.get("key").and_then(Value::as_str)) {
                    let set = match kind {
                        "track" => Some(&mut self.tracks),
                        "album" => Some(&mut self.albums),
                        "artist" => Some(&mut self.artists),
                        "genre" => Some(&mut self.genres),
                        _ => None,
                    };
                    if let Some(set) = set.filter(|_| digits(key)) {
                        set.insert(key.to_string());
                    }
                }
                if let Some(thumb) = map.get("art").and_then(Value::as_str).and_then(|art| art.strip_prefix("/art?thumb=")) {
                    self.covers.insert(thumb.to_string());
                }
                map.values().for_each(|value| self.take(value));
            }
            _ => {}
        }
    }
}

fn cover(album_key: &str) -> Value {
    if album_key.is_empty() {
        Value::Null
    } else {
        json!(format!("/art?thumb=/library/metadata/{album_key}/thumb"))
    }
}

/// What the jukebox remembers between requests.
#[derive(Default)]
struct Votes {
    /// Queue entry -> each guest's vote on it: 1 up, -1 down.
    by_item: HashMap<String, HashMap<String, i32>>,
    last_add: HashMap<String, Instant>,
    /// Where the votes are kept so that they outlast a restart.
    store: Option<PathBuf>,
    /// Lists of the library already fetched, by what was asked for.
    lists: HashMap<String, (Instant, Value)>,
    /// The songs that go with a track: (track, songs).
    related: Option<(String, Vec<Track>)>,
    known: Known,
    /// Each phone's count of answers and covers since its stretch began.
    asked: HashMap<IpAddr, (Instant, u32, u32)>,
}

impl Votes {
    /// The votes and counts as they were last saved.
    fn load(store: PathBuf, shared: &Shared) -> Self {
        let saved: Value = std::fs::read_to_string(&store).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        shared.added.store(saved["added"].as_u64().unwrap_or(0) as usize, Ordering::Relaxed);
        shared.votes.store(saved["votes"].as_u64().unwrap_or(0) as usize, Ordering::Relaxed);
        let by_item = saved["by_item"]
            .as_object()
            .map(|items| {
                items
                    .iter()
                    .map(|(item, cast)| {
                        let cast = cast.as_object().map(|cast| cast.iter().map(|(guest, way)| (guest.clone(), way.as_i64().unwrap_or(0).signum() as i32)).collect());
                        (item.clone(), cast.unwrap_or_default())
                    })
                    .collect()
            })
            .unwrap_or_default();
        Votes { by_item, store: Some(store), ..Votes::default() }
    }

    fn save(&self, shared: &Shared) {
        let Some(store) = &self.store else { return };
        let saved = json!({
            "added": shared.added.load(Ordering::Relaxed),
            "votes": shared.votes.load(Ordering::Relaxed),
            "by_item": self.by_item,
        });
        if let Err(error) = crate::write_whole(store, &saved.to_string()) {
            eprintln!("jukebox: votes not saved: {error}");
        }
    }

    /// Ups less downs.
    fn score(&self, item: &str) -> i32 {
        self.by_item.get(item).map_or(0, |votes| votes.values().sum())
    }

    /// Whether this phone may have another answer yet (or another cover).
    fn allowed(&mut self, peer: IpAddr, art: bool) -> bool {
        if self.asked.len() > 500 {
            self.asked.retain(|_, (began, ..)| began.elapsed() < RATE_WINDOW);
        }
        let entry = self.asked.entry(peer).or_insert((Instant::now(), 0, 0));
        if entry.0.elapsed() >= RATE_WINDOW {
            *entry = (Instant::now(), 0, 0);
        }
        let (count, limit) = if art { (&mut entry.2, ART_LIMIT) } else { (&mut entry.1, API_LIMIT) };
        *count += 1;
        *count <= limit
    }

    /// Note that a guest has just added a song, and forget the adds that no longer hold anyone back.
    fn added_by(&mut self, guest: &str) {
        self.last_add.retain(|_, last| last.elapsed() < ADD_EVERY);
        self.last_add.insert(guest.to_string(), Instant::now());
    }

    /// This guest's vote on an entry: 1, -1, or 0 for none.
    fn mine(&self, item: &str, guest: &str) -> i32 {
        self.by_item.get(item).and_then(|votes| votes.get(guest)).copied().unwrap_or(0)
    }
}

/// The entries still to play: everything after the current one.
fn upcoming<'a>(queue: &'a Queue, now: &Snapshot) -> &'a [crate::plexamp::Track] {
    let current = now.queue_item_id.as_deref().unwrap_or("");
    match queue.tracks.iter().position(|track| track.item_id == current) {
        Some(place) => &queue.tracks[place + 1..],
        None => &[],
    }
}

/// Where an entry belongs: the entry it should directly follow. `None` when it is there already.
/// It goes behind the last upcoming entry scoring at least as much, or first if there is none.
/// An entry back at nothing goes behind the last entry above nothing instead, so it
/// leads the songs nobody has voted on rather than trailing all of them.
fn anchor(next: &[(String, i32)], current: &str, item: &str) -> Option<String> {
    let mine = next.iter().find(|(id, _)| id == item)?.1;
    let others: Vec<&(String, i32)> = next.iter().filter(|(id, _)| id != item).collect();
    let behind = others.iter().rposition(|(_, score)| if mine == 0 { *score > 0 } else { *score >= mine });
    let after = behind.map_or(current, |place| others[place].0.as_str());
    let place = next.iter().position(|(id, _)| id == item)?;
    let before_me = if place == 0 { current } else { next[place - 1].0.as_str() };
    (before_me != after).then(|| after.to_string())
}

/// Move an entry to where its votes put it.
fn settle(client: &mut Client, votes: &Votes, now: &Snapshot, item: &str) {
    let (Some(queue_id), Some(current)) = (&now.queue_id, &now.queue_item_id) else { return };
    let Ok(queue) = client.queue(queue_id, QUEUE_WINDOW) else { return };
    let next: Vec<(String, i32)> = upcoming(&queue, now).iter().map(|track| (track.item_id.clone(), votes.score(&track.item_id))).collect();
    if let Some(after) = anchor(&next, current, item) {
        if let Err(error) = client.move_in_queue(queue_id, item, &after) {
            eprintln!("jukebox: could not move a song: {error}");
        }
    }
}

/// An answer to a guest.
struct Reply {
    status: u16,
    kind: &'static str,
    cache: &'static str,
    body: Vec<u8>,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply { status, kind: "application/json", cache: "no-store", body: body.to_string().into_bytes() }
}

fn sorry(status: u16, words: &str) -> Reply {
    reply(status, json!({ "error": words }))
}

/// What a guest asked for: the first line of the request and the three headers that matter.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    method: String,
    path: String,
    query: String,
    host: Option<String>,
    origin: Option<String>,
    /// Whether the jukebox page's own header came with it. Another website cannot send it.
    named: bool,
}

fn parse_head(head: &str) -> Option<Asked> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    if first.next().is_some() || !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut asked = Asked { method: method.into(), path: path.into(), query: query.into(), ..Asked::default() };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => asked.host = Some(value.to_string()),
            "origin" => asked.origin = Some(value.to_string()),
            "x-guest" => asked.named = !value.is_empty() && value.len() <= 40 && value.bytes().all(|byte| byte.is_ascii_alphanumeric()),
            _ => {}
        }
    }
    Some(asked)
}

/// Whether a Host header is a bare address, as in the code guests scan. A page on
/// another site that has pointed its own name at the player is turned away by this.
fn plain_address(host: &str) -> bool {
    host.parse::<SocketAddr>().is_ok() || host.parse::<IpAddr>().is_ok()
}

/// The first lines of a request, if they arrive whole, in time and within the limit.
fn read_head(stream: &mut TcpStream) -> Option<String> {
    let began = Instant::now();
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0u8; 1024];
    loop {
        if began.elapsed() > HEAD_WAIT {
            return None;
        }
        let count = stream.read(&mut buffer).ok().filter(|count| *count > 0)?;
        // The end may straddle two reads, so look a little way back.
        let from = head.len().saturating_sub(3);
        head.extend_from_slice(&buffer[..count]);
        if let Some(end) = head[from..].windows(4).position(|window| window == b"\r\n\r\n") {
            head.truncate(from + end);
            return String::from_utf8(head).ok();
        }
        if head.len() > HEAD_LIMIT {
            return None;
        }
    }
}

fn send(stream: &mut TcpStream, reply: &Reply) {
    let reason = match reply.status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: frame-ancestors 'none'\r\nConnection: close\r\n\r\n",
        reply.status,
        reply.kind,
        reply.body.len(),
        reply.cache,
    );
    let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&reply.body)).and_then(|_| stream.flush());
    let _ = stream.shutdown(Shutdown::Write);
}

/// Take connections, read what each asks, and pass it on to be answered. Anything
/// that is not from the local network, or not a request, is dropped without a word.
fn greet(listener: TcpListener, requests: SyncSender<(Asked, IpAddr, TcpStream)>) {
    loop {
        let (mut stream, peer) = match listener.accept() {
            Ok(connection) => connection,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        if !local(Some(&peer)) {
            continue;
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
        let Some(asked) = read_head(&mut stream).and_then(|head| parse_head(&head)) else { continue };
        match requests.try_send((asked, peer.ip(), stream)) {
            Ok(()) => {}
            Err(TrySendError::Full((_, _, mut stream))) => send(&mut stream, &sorry(503, "The jukebox is busy. Try again in a moment.")),
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
}

fn state(client: &mut Client, votes: &mut Votes, guest: &str) -> Result<Value, crate::plexamp::Error> {
    let now = client.timeline()?;
    let queue = match &now.queue_id {
        Some(queue_id) => client.queue(queue_id, QUEUE_WINDOW)?,
        None => Queue::default(),
    };
    let next = upcoming(&queue, &now);
    // Votes for songs that have played, or left the queue, are forgotten.
    votes.by_item.retain(|item, _| next.iter().any(|track| track.item_id == *item));
    let playing = now.rating_key.is_some().then(|| {
        json!({
            "title": now.title,
            "artist": now.artist,
            "playing": now.state == "playing",
            "position": now.position_ms,
            "duration": now.duration_ms,
            "art": cover(now.album_key.as_deref().unwrap_or("")),
        })
    });
    let list: Vec<Value> = next
        .iter()
        .take(SHOWN)
        .map(|track| {
            json!({
                "id": track.item_id,
                "title": track.title,
                "artist": track.artist,
                "art": cover(&track.album_key),
                "score": votes.score(&track.item_id),
                "mine": votes.mine(&track.item_id, guest),
            })
        })
        .collect();
    Ok(json!({ "now": playing, "next": list }))
}

/// The songs already coming up, so the page can show them as queued.
fn queued(client: &mut Client, now: &Snapshot) -> Result<HashSet<String>, crate::plexamp::Error> {
    Ok(match &now.queue_id {
        Some(queue_id) => upcoming(&client.queue(queue_id, QUEUE_WINDOW)?, now).iter().map(|track| track.rating_key.clone()).collect(),
        None => HashSet::new(),
    })
}

/// A song a guest could add.
fn song(track: &Track, queued: &HashSet<String>) -> Value {
    json!({
        "kind": "track",
        "key": track.rating_key,
        "title": track.title,
        "artist": track.artist,
        "album": track.album,
        "art": cover(&track.album_key),
        "queued": queued.contains(&track.rating_key),
    })
}

/// Songs that go with the one playing.
fn related(client: &mut Client, votes: &mut Votes) -> Result<Value, crate::plexamp::Error> {
    let now = client.timeline()?;
    let (Some(track), Some(artist)) = (&now.rating_key, &now.artist_key) else {
        return Ok(json!({ "title": "", "tracks": [] }));
    };
    if votes.related.as_ref().is_none_or(|(kept, _)| kept != track) {
        votes.related = Some((track.clone(), client.related(artist, track)?));
    }
    let queued = queued(client, &now)?;
    let tracks: Vec<Value> = votes.related.iter().flat_map(|(_, songs)| songs).take(40).map(|track| song(track, &queued)).collect();
    Ok(json!({ "title": now.title, "tracks": tracks }))
}

/// The letter a name is filed under, from the name as the server sorts it; "#" for
/// names that start with a number or a mark, which the server lists first.
fn letter(sort: &str) -> String {
    match sort.trim_start().chars().next() {
        Some(first) if first.is_ascii_alphabetic() => first.to_ascii_uppercase().to_string(),
        _ => "#".to_string(),
    }
}

fn digits(key: &str) -> bool {
    !key.is_empty() && key.len() <= 12 && key.bytes().all(|byte| byte.is_ascii_digit())
}

/// A page of the library: every artist, album or genre, an artist's albums,
/// a genre's albums, or an album's songs. Only reads; keys are numbers only.
fn browse(client: &mut Client, votes: &mut Votes, query: &str) -> Result<Value, crate::plexamp::Error> {
    let library = client.library_path()?;
    let row = |kind: &str, key: &str, title: &str, sub: &str| json!({ "kind": kind, "key": key, "title": title, "sub": sub, "art": cover(key) });
    let albums = |entries: Vec<crate::plexamp::Entry>| -> Vec<Value> {
        entries
            .iter()
            .map(|album| {
                let mut found = row("album", &album.key, &album.title, &[album.owner.as_str(), album.detail.as_str()].iter().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join(" · "));
                found["letter"] = json!(letter(&album.sort));
                found
            })
            .collect()
    };
    // Only what the jukebox has shown can be opened.
    let stale = || crate::plexamp::Error::from(STALE);
    if let Some(album) = param(query, "album").filter(|key| digits(key)) {
        if !votes.known.albums.contains(&album) {
            return Err(stale());
        }
        let found = client.album(&format!("/library/metadata/{album}"))?;
        let now = client.timeline()?;
        let queued = queued(client, &now)?;
        let rows: Vec<Value> = found.tracks.iter().map(|track| song(track, &queued)).collect();
        return Ok(json!({ "title": found.title, "sub": found.artist, "rows": rows }));
    }
    let asked = if let Some(artist) = param(query, "artist").filter(|key| digits(key)) {
        if !votes.known.artists.contains(&artist) {
            return Err(stale());
        }
        format!("artist {artist}")
    } else if let Some(genre) = param(query, "genre").filter(|key| digits(key)) {
        if !votes.known.genres.contains(&genre) {
            return Err(stale());
        }
        format!("genre {genre}")
    } else {
        match param(query, "list").as_deref() {
            Some("albums") => "albums".to_string(),
            Some("genres") => "genres".to_string(),
            _ => "artists".to_string(),
        }
    };
    if let Some((_, kept)) = votes.lists.get(&asked).filter(|(when, _)| when.elapsed() < LIST_KEPT) {
        return Ok(kept.clone());
    }
    let rows: Vec<Value> = match asked.split_once(' ') {
        Some(("artist", artist)) => client
            .artist_albums(artist)?
            .iter()
            .filter_map(|album| Some(row("album", album.target.rsplit('/').next()?, &album.title, &album.subtitle)))
            .collect(),
        Some((_, genre)) => albums(client.entries(&format!("{library}/all?type=9&genre={genre}&sort=titleSort"))?),
        None if asked == "albums" => albums(client.entries(&format!("{library}/all?type=9&sort=titleSort"))?),
        None if asked == "genres" => client.tags(&format!("{library}/genre?type=9"))?.iter().filter(|(_, key)| digits(key)).map(|(name, key)| json!({ "kind": "genre", "key": key, "title": name })).collect(),
        None => client.entries(&format!("{library}/all?type=8&sort=titleSort"))?
            .iter()
            .map(|artist| {
                let mut found = row("artist", &artist.key, &artist.title, &artist.detail);
                found["letter"] = json!(letter(&artist.sort));
                found
            })
            .collect(),
    };
    let page = json!({ "rows": rows });
    votes.lists.retain(|_, (when, _)| when.elapsed() < LIST_KEPT);
    votes.lists.insert(asked, (Instant::now(), page.clone()));
    Ok(page)
}

fn search(client: &mut Client, words: &str) -> Result<Value, crate::plexamp::Error> {
    let now = client.timeline()?;
    let queued = queued(client, &now)?;
    // Songs whose names match come first, then the best-known songs of artists whose names match.
    let found = client.search(words, FOUND)?;
    let mut songs: Vec<crate::plexamp::Track> = found.iter().filter_map(|found| found.track.clone()).collect();
    for artist in found.iter().filter(|found| found.kind == 0).take(3) {
        songs.extend(client.top_tracks(&artist.key, 12).unwrap_or_default());
    }
    let mut seen = HashSet::new();
    songs.retain(|track| seen.insert(track.rating_key.clone()));
    let tracks: Vec<Value> = songs
        .into_iter()
        .take(40)
        .map(|track| song(&track, &queued))
        .collect();
    Ok(json!({ "tracks": tracks }))
}

/// Add a song for a guest. It starts with their vote and takes its place by it.
fn add(client: &mut Client, votes: &mut Votes, guest: &str, key: &str) -> Result<(), String> {
    // Only a song the jukebox has shown: never an album, an artist, or a made-up number.
    if !digits(key) || !votes.known.tracks.contains(key) {
        return Err("That list is out of date. Search again, then add it.".into());
    }
    if votes.last_add.get(guest).is_some_and(|last| last.elapsed() < ADD_EVERY) {
        return Err("Give it a few seconds before adding another".into());
    }
    let failed = |error: crate::plexamp::Error| {
        eprintln!("jukebox: could not add a song: {error}");
        "The player could not add that song".to_string()
    };
    let now = client.timeline().map_err(failed)?;
    let Some(queue_id) = now.queue_id.clone().filter(|_| now.rating_key.is_some()) else {
        // Nothing is playing: the first song starts the music.
        votes.added_by(guest);
        return client.play_target(&format!("/library/metadata/{key}"), None, false).map_err(failed);
    };
    let before = client.queue(&queue_id, QUEUE_WINDOW).map_err(failed)?;
    if upcoming(&before, &now).iter().any(|track| track.rating_key == key) {
        return Err("That song is already coming up".into());
    }
    client.enqueue(&queue_id, key, true).map_err(failed)?;
    votes.added_by(guest);
    // The new entry is the one that was not there before.
    let known: HashSet<&str> = before.tracks.iter().map(|track| track.item_id.as_str()).collect();
    let after = client.queue(&queue_id, QUEUE_WINDOW).map_err(failed)?;
    if let Some(new) = upcoming(&after, &now).iter().find(|track| track.rating_key == key && !known.contains(track.item_id.as_str())) {
        votes.by_item.entry(new.item_id.clone()).or_default().insert(guest.to_string(), 1);
        settle(client, votes, &now, &new.item_id);
    }
    Ok(())
}

/// Vote an upcoming song up (1) or down (-1). Voting the same way twice takes
/// the vote back; voting the other way changes it. Returns whether anything changed.
fn vote(client: &mut Client, votes: &mut Votes, guest: &str, item: &str, way: i32) -> Result<bool, String> {
    let now = client.timeline().map_err(|_| "The player is not answering".to_string())?;
    let queue_id = now.queue_id.clone().ok_or("Nothing is playing")?;
    let queue = client.queue(&queue_id, QUEUE_WINDOW).map_err(|_| "The player is not answering".to_string())?;
    if !upcoming(&queue, &now).iter().any(|track| track.item_id == item) {
        return Err("That song is no longer coming up".into());
    }
    let cast = votes.by_item.entry(item.to_string()).or_default();
    if cast.get(guest) == Some(&way) {
        cast.remove(guest);
    } else {
        cast.insert(guest.to_string(), way);
    }
    settle(client, votes, &now, item);
    Ok(true)
}

/// Answer guests until the program ends. `changed` is called after each add or vote.
/// Votes are kept in `store` so that they outlast a restart.
pub fn serve(config: Config, shared: Arc<Shared>, store: PathBuf, changed: impl Fn()) {
    let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("jukebox: could not listen on port {PORT}: {error}");
            return;
        }
    };
    // A few threads read what is asked, each with a time limit; the answers are
    // given one at a time here, where the votes are kept.
    let (sender, requests) = mpsc::sync_channel(WAITING);
    for _ in 0..DOORS {
        if let Ok(listener) = listener.try_clone() {
            let sender = sender.clone();
            std::thread::spawn(move || greet(listener, sender));
        }
    }
    drop(sender);
    let mut client = Client::new(config);
    let mut votes = Votes::load(store, &shared);
    changed();
    for (asked, peer, mut stream) in requests {
        if shared.reset.swap(false, Ordering::Relaxed) {
            votes = Votes { store: votes.store.take(), known: std::mem::take(&mut votes.known), ..Votes::default() };
            votes.save(&shared);
        }
        let reply = answer(&asked, peer, &mut client, &mut votes, &shared, &changed);
        send(&mut stream, &reply);
    }
}

fn answer(asked: &Asked, peer: IpAddr, client: &mut Client, votes: &mut Votes, shared: &Shared, changed: &impl Fn()) -> Reply {
    if !shared.on.load(Ordering::Relaxed) {
        return Reply { status: 503, kind: "text/plain; charset=utf-8", cache: "no-store", body: b"The jukebox is switched off.".to_vec() };
    }
    if asked.host.as_deref().is_some_and(|host| !plain_address(host)) {
        return sorry(403, "Open the jukebox from the code on the player's screen");
    }
    let (get, post) = (asked.method == "GET", asked.method == "POST");
    let path = asked.path.as_str();
    let query = asked.query.as_str();
    if !votes.allowed(peer, path == "/art") {
        return sorry(429, "Slow down a little");
    }
    // Adding and voting only from the jukebox's own page: it sends a header that a
    // page on another site cannot, and its origin is this player.
    let own_page = asked.named && asked.origin.as_deref().is_none_or(|origin| asked.host.as_deref().is_some_and(|host| origin == format!("http://{host}")));
    if post && !own_page {
        return sorry(403, "Open the jukebox from the code on the player's screen");
    }
    // A phone is known by its address, so it cannot vote twice under another name.
    let guest = peer.to_string();
    let unreachable = |error: crate::plexamp::Error| {
        if error.to_string() == STALE {
            return sorry(404, "That list is out of date. Go back and open it again.");
        }
        eprintln!("jukebox: {error}");
        sorry(502, "The player is not answering")
    };
    // Every list handed out is noted, so that what is in it can be asked about.
    let listed = |found: Result<Value, crate::plexamp::Error>, known: &mut Known| match found {
        Ok(body) => {
            known.note(&body);
            reply(200, body)
        }
        Err(error) => unreachable(error),
    };
    match path {
        "/" if get => Reply { status: 200, kind: "text/html; charset=utf-8", cache: "no-cache", body: PAGE.as_bytes().to_vec() },
        "/api/state" if get => {
            let found = state(client, votes, &guest);
            listed(found, &mut votes.known)
        }
        "/api/search" if get => {
            let words: String = param(query, "q").unwrap_or_default().trim().chars().take(60).collect();
            if words.is_empty() {
                return reply(200, json!({ "tracks": [] }));
            }
            listed(search(client, &words), &mut votes.known)
        }
        "/api/related" if get => {
            let found = related(client, votes);
            listed(found, &mut votes.known)
        }
        "/api/browse" if get => {
            let found = browse(client, votes, query);
            listed(found, &mut votes.known)
        }
        "/art" if get => {
            let thumb = param(query, "thumb").unwrap_or_default();
            match (is_cover(&thumb) && votes.known.covers.contains(&thumb)).then(|| client.artwork_file(&thumb, 160)) {
                Some(Ok(picture)) => Reply { status: 200, kind: "image/jpeg", cache: "max-age=86400", body: picture },
                _ => sorry(404, "No picture"),
            }
        }
        "/api/add" if post => match add(client, votes, &guest, &param(query, "key").unwrap_or_default()) {
            Ok(()) => {
                shared.added.fetch_add(1, Ordering::Relaxed);
                votes.save(shared);
                changed();
                reply(200, json!({ "ok": true }))
            }
            Err(words) => sorry(409, &words),
        },
        "/api/vote" if post => match vote(
            client,
            votes,
            &guest,
            &param(query, "id").unwrap_or_default(),
            if param(query, "way").as_deref() == Some("down") { -1 } else { 1 },
        ) {
            Ok(fresh) => {
                if fresh {
                    shared.votes.fetch_add(1, Ordering::Relaxed);
                    votes.save(shared);
                    changed();
                }
                reply(200, json!({ "ok": true }))
            }
            Err(words) => sorry(409, &words),
        },
        _ => sorry(404, "Not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_filed_under_their_first_letter() {
        assert_eq!((letter("beatles"), letter("“…Famous Last Words…”"), letter("10,000 Maniacs"), letter("Édith"), letter("")), ("B".into(), "#".into(), "#".into(), "#".into(), "#".into()));
    }

    #[test]
    fn votes_outlast_a_restart() {
        let store = std::env::temp_dir().join(format!("jukebox-votes-test-{}", std::process::id()));
        let shared = Shared::default();
        shared.added.store(3, Ordering::Relaxed);
        shared.votes.store(5, Ordering::Relaxed);
        let mut votes = Votes { store: Some(store.clone()), ..Votes::default() };
        votes.by_item.entry("70".into()).or_default().insert("ann".into(), 1);
        votes.by_item.entry("70".into()).or_default().insert("bob".into(), 1);
        votes.by_item.entry("71".into()).or_default().insert("ann".into(), -1);
        votes.save(&shared);

        let after = Shared::default();
        let loaded = Votes::load(store.clone(), &after);
        assert_eq!((loaded.score("70"), loaded.score("71"), loaded.mine("71", "ann")), (2, -1, -1));
        assert_eq!((after.added.load(Ordering::Relaxed), after.votes.load(Ordering::Relaxed)), (3, 5));
        // Nothing saved, or something unreadable, starts empty.
        std::fs::write(&store, "not json").unwrap();
        assert_eq!(Votes::load(store.clone(), &after).score("70"), 0);
        let _ = std::fs::remove_file(&store);
    }

    fn next(votes: &[(&str, i32)]) -> Vec<(String, i32)> {
        votes.iter().map(|(id, votes)| (id.to_string(), *votes)).collect()
    }

    #[test]
    fn a_vote_moves_a_song_ahead_of_those_with_fewer() {
        // "d" has one vote: it goes first, straight after the playing song.
        assert_eq!(anchor(&next(&[("a", 0), ("b", 0), ("c", 0), ("d", 1)]), "now", "d"), Some("now".into()));
        // Behind another song with one vote, ahead of the rest.
        assert_eq!(anchor(&next(&[("a", 1), ("b", 0), ("c", 0), ("d", 1)]), "now", "d"), Some("a".into()));
        // Two votes beat one.
        assert_eq!(anchor(&next(&[("a", 1), ("b", 1), ("d", 2)]), "now", "d"), Some("now".into()));
    }

    #[test]
    fn a_song_already_in_its_place_stays() {
        assert_eq!(anchor(&next(&[("a", 2), ("d", 1), ("b", 0)]), "now", "d"), None);
        assert_eq!(anchor(&next(&[("d", 1), ("b", 0)]), "now", "d"), None);
        assert_eq!(anchor(&next(&[("a", 0)]), "now", "missing"), None);
    }

    #[test]
    fn a_song_voted_down_sinks() {
        // Below nothing: behind everything nobody has voted on.
        assert_eq!(anchor(&next(&[("a", 1), ("d", -1), ("b", 0), ("c", 0)]), "now", "d"), Some("c".into()));
        // More disliked songs stay behind less disliked ones.
        assert_eq!(anchor(&next(&[("a", 0), ("b", -1), ("d", -2), ("c", -3)]), "now", "d"), None);
        // Knocked from two to one: behind the song still on two.
        assert_eq!(anchor(&next(&[("d", 1), ("a", 2), ("b", 0)]), "now", "d"), Some("a".into()));
    }

    #[test]
    fn a_song_fought_back_to_nothing_leads_the_unvoted() {
        assert_eq!(anchor(&next(&[("d", 0), ("a", 2), ("b", 1), ("c", 0), ("e", 0)]), "now", "d"), Some("b".into()));
        assert_eq!(anchor(&next(&[("a", 1), ("d", 0), ("c", 0)]), "now", "d"), None);
    }

    #[test]
    fn only_the_local_network_is_answered() {
        let peer = |address: &str| address.parse::<SocketAddr>().ok();
        assert!(local(peer("192.168.1.20:5000").as_ref()));
        assert!(local(peer("10.0.0.7:5000").as_ref()));
        assert!(local(peer("[fe80::1]:5000").as_ref()));
        assert!(local(peer("[::ffff:192.168.1.20]:5000").as_ref()));
        assert!(!local(peer("8.8.8.8:5000").as_ref()));
        assert!(!local(peer("[2001:4860:4860::8888]:5000").as_ref()));
        assert!(!local(None));
    }

    #[test]
    fn a_request_is_read_from_its_first_lines() {
        let asked = parse_head("POST /api/add?key=12 HTTP/1.1\r\nHost: 192.168.1.50:8090\r\nX-Guest: abc123\r\nOrigin: http://192.168.1.50:8090\r\nContent-Length: 18446744073709551615").unwrap();
        assert_eq!((asked.method.as_str(), asked.path.as_str(), asked.query.as_str(), asked.named), ("POST", "/api/add", "key=12", true));
        assert_eq!(asked.host.as_deref(), Some("192.168.1.50:8090"));
        assert!(!parse_head("GET / HTTP/1.1\r\nx-guest: not ok!").unwrap().named);
        assert_eq!(parse_head("GET http://elsewhere/ HTTP/1.1"), None);
        assert_eq!(parse_head("nonsense"), None);
        assert_eq!(parse_head("GET / HTTP/1.1 extra"), None);
    }

    #[test]
    fn only_a_bare_address_is_taken_as_the_host() {
        assert!(plain_address("192.168.1.50:8090"));
        assert!(plain_address("192.168.1.50"));
        assert!(plain_address("[fe80::1]:8090"));
        assert!(!plain_address("evil.example:8090"));
        assert!(!plain_address("192.168.1.50.evil.example"));
    }

    #[test]
    fn only_what_was_shown_is_known() {
        let mut known = Known::default();
        known.note(&json!({ "now": { "art": "/art?thumb=/library/metadata/7/thumb" }, "rows": [
            { "kind": "track", "key": "12", "art": "/art?thumb=/library/metadata/9/thumb" },
            { "kind": "album", "key": "9" }, { "kind": "artist", "key": "3" }, { "kind": "genre", "key": "44" },
            { "kind": "track", "key": "12/../../identity" },
        ] }));
        assert!(known.tracks.contains("12") && known.albums.contains("9") && known.artists.contains("3") && known.genres.contains("44"));
        assert_eq!(known.tracks.len(), 1);
        assert!(known.covers.contains("/library/metadata/7/thumb") && known.covers.contains("/library/metadata/9/thumb"));
        assert!(!known.tracks.contains("9") && !known.albums.contains("12"));
    }

    #[test]
    fn each_phone_gets_only_so_many_answers() {
        let mut votes = Votes::default();
        let (phone, other): (IpAddr, IpAddr) = ("192.168.1.20".parse().unwrap(), "192.168.1.21".parse().unwrap());
        assert!((0..API_LIMIT).all(|_| votes.allowed(phone, false)));
        assert!(!votes.allowed(phone, false));
        // Covers are counted apart, and another phone is not held back.
        assert!(votes.allowed(phone, true));
        assert!(votes.allowed(other, false));
    }

    #[test]
    fn artwork_is_limited_to_library_covers() {
        assert!(!is_cover("/library/metadata/123/art"));
        assert!(!is_cover("/library/metadata/123/children"));
        assert!(!is_cover("/library/metadata/123/thumb/1/2"));
        assert!(!is_cover("/library/metadata//thumb"));
        assert!(is_cover("/library/metadata/123/thumb"));
        assert!(is_cover("/library/metadata/123/thumb/1796164326"));
        assert!(!is_cover("/library/sections/4/all"));
        assert!(!is_cover("/library/metadata/1/thumb?X-Plex-Token=x"));
        assert!(!is_cover("/library/metadata/../../identity"));
    }

    #[test]
    fn reads_query_values() {
        assert_eq!(param("q=dire+straits&x=1", "q").as_deref(), Some("dire straits"));
        assert_eq!(param("q=caf%C3%A9", "q").as_deref(), Some("café"));
        assert_eq!(param("x=1", "q"), None);
    }

    #[test]
    fn makes_a_square_code() {
        let (pixels, width, height) = qr("http://192.168.1.56:8090").unwrap();
        assert_eq!(width, height);
        assert_eq!(pixels.len(), (width * height * 4) as usize);
    }
}
