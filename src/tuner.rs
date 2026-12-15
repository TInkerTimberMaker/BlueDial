//! The tuner: stations at fixed places on an FM dial, each a recipe that picks
//! songs from the library. A station plays to a clock, as a broadcast does: tune
//! away and back and it has moved on by as long as you were gone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use crate::plexamp::{Client, Config};

pub struct Station {
    pub id: &'static str,
    /// The frequency in tenths of a megahertz: 947 is 94.7.
    pub tenths: u16,
    pub name: &'static str,
    /// Album genres, album styles and decades to draw from; a song must match each kind listed.
    genres: &'static [&'static str],
    styles: &'static [&'static str],
    decades: &'static [u16],
    /// On the air in December only.
    pub seasonal: bool,
}

const fn station(
    id: &'static str,
    tenths: u16,
    name: &'static str,
    genres: &'static [&'static str],
    styles: &'static [&'static str],
    decades: &'static [u16],
) -> Station {
    Station { id, tenths, name, genres, styles, decades, seasonal: false }
}

/// The bottom of the dial, a tenth below the printed scale. Only Holiday lives here.
pub const LOW_STOP: f32 = 87.9;
#[cfg(test)]
pub const HIGH_STOP: f32 = 108.0;

/// The dial, from the bottom up. See docs/tuner-stations.md.
pub const STATIONS: &[Station] = &[
    Station { id: "holiday", tenths: 879, name: "Holiday", genres: &["Holiday"], styles: &[], decades: &[], seasonal: true },
    station("classical", 881, "Classical & Screen", &["Classical", "Stage & Screen"], &[], &[]),
    station("jazz", 893, "Jazz", &["Jazz"], &[], &[]),
    station("standards", 905, "Standards", &[], &["Traditional Pop", "Standards", "Vocal Jazz"], &[]),
    station("blues", 917, "Blues", &[], &["Blues-Rock", "British Blues", "Regional Blues"], &[]),
    station("folk", 929, "Folk & Songwriters", &[], &["Singer/Songwriter", "Folk-Rock", "Contemporary Singer/Songwriter"], &[]),
    station("country", 937, "Country", &["Country"], &[], &[]),
    station("classic-rock", 947, "Classic Rock", &[], &["Album Rock", "Arena Rock"], &[1960, 1970, 1980]),
    station("oldies", 955, "Oldies", &[], &[], &[1950, 1960]),
    station("seventies", 963, "Seventies", &[], &[], &[1970]),
    station("soft-rock", 971, "Soft Rock", &[], &["Soft Rock", "Adult Contemporary", "AM Pop"], &[]),
    station("prog", 979, "Prog & Art Rock", &[], &["Prog-Rock", "Art Rock"], &[]),
    station("eighties", 987, "Eighties", &[], &[], &[1980]),
    station("new-wave", 995, "New Wave", &[], &["New Wave", "Punk/New Wave", "Synth Pop", "Dance-Rock", "College Rock"], &[1970, 1980]),
    station("nineties", 1003, "Nineties", &[], &[], &[1990]),
    station("alternative", 1011, "Alternative", &[], &["Alternative/Indie Rock", "Grunge", "Post-Grunge", "Indie Rock"], &[1990, 2000, 2010, 2020]),
    station("hard-rock", 1019, "Hard Rock", &[], &["Hard Rock"], &[]),
    station("metal", 1027, "Metal", &[], &["Heavy Metal", "Alternative Metal", "British Metal", "Pop-Metal", "Industrial Metal"], &[]),
    station("two-thousands", 1035, "The 2000s", &[], &[], &[2000]),
    station("soul", 1043, "Soul & R&B", &["R&B"], &[], &[]),
    station("hip-hop", 1051, "Hip-Hop", &["Rap"], &[], &[]),
    station("dance", 1059, "Dance", &[], &["Dance-Pop", "Club/Dance", "Euro-Pop"], &[]),
    station("world", 1067, "World & Reggae", &["International", "Reggae"], &[], &[]),
    station("new-releases", 1071, "New Releases", &[], &[], &[2010, 2020]),
    station("everything", 1079, "Everything", &[], &[], &[]),
];

impl Station {
    pub fn mhz(&self) -> f32 {
        self.tenths as f32 / 10.0
    }

    /// "94.7"
    pub fn frequency(&self) -> String {
        format!("{}.{}", self.tenths / 10, self.tenths % 10)
    }

    /// Whether the station can be tuned in: not known to be empty, and in season.
    pub fn on_air(&self, december: bool, empty: &HashSet<String>) -> bool {
        (december || !self.seasonal) && !empty.contains(self.id)
    }
}

pub fn find(id: &str) -> Option<&'static Station> {
    STATIONS.iter().find(|station| station.id == id)
}

/// The stations that can be tuned in.
pub fn on_air(december: bool, empty: &HashSet<String>) -> Vec<&'static Station> {
    STATIONS.iter().filter(|station| station.on_air(december, empty)).collect()
}

/// The station closest to a place on the dial, and how far off it is. Two equally
/// close go to the one in the direction the dial was travelling.
pub fn nearest(dial: f32, direction: i32, stations: &[&'static Station]) -> Option<(&'static Station, f32)> {
    let mut best: Option<(&'static Station, f32)> = None;
    for station in stations {
        let offset = (dial - station.mhz()).abs();
        let better = match best {
            None => true,
            Some((_, least)) if (offset - least).abs() < 0.005 => direction > 0,
            Some((_, least)) => offset < least,
        };
        if better {
            best = Some((station, offset));
        }
    }
    best
}

/// The next station up (1) or down (-1) the dial from here, going round at the ends.
pub fn step(dial: f32, direction: i32, stations: &[&'static Station]) -> Option<&'static Station> {
    if direction > 0 {
        stations.iter().find(|station| station.mhz() > dial + 0.05).or(stations.first()).copied()
    } else {
        stations.iter().rev().find(|station| station.mhz() < dial - 0.05).or(stations.last()).copied()
    }
}

/// How many of the five signal lamps light this far from a station.
pub fn signal(offset: f32) -> i32 {
    (5.0 * (1.0 - offset.abs() / 0.3).clamp(0.0, 1.0)).round() as i32
}

/// Where a programme stands after running this long: which entry, and how far into it.
pub fn position(durations: &[i64], elapsed_ms: i64) -> Option<(usize, i64)> {
    let total: i64 = durations.iter().sum();
    if total <= 0 {
        return None;
    }
    let mut into = elapsed_ms.rem_euclid(total);
    for (index, duration) in durations.iter().enumerate() {
        if into < *duration {
            return Some((index, into));
        }
        into -= duration;
    }
    None
}

/// A station's programme: its songs in order, and when the first of them began.
#[derive(Clone, Debug, PartialEq)]
pub struct Lineup {
    pub epoch_ms: i64,
    /// (song's id, length in milliseconds)
    pub tracks: Vec<(String, i64)>,
}

impl Lineup {
    pub fn total(&self) -> i64 {
        self.tracks.iter().map(|track| track.1).sum()
    }

    pub fn to_text(&self) -> String {
        let mut text = format!("{}\n", self.epoch_ms);
        for (id, duration) in &self.tracks {
            text.push_str(&format!("{id}\t{duration}\n"));
        }
        text
    }

    pub fn parse(text: &str) -> Option<Lineup> {
        let mut lines = text.lines();
        let epoch_ms = lines.next()?.trim().parse().ok()?;
        let tracks: Vec<(String, i64)> = lines
            .filter_map(|line| {
                let (id, duration) = line.split_once('\t')?;
                let duration: i64 = duration.trim().parse().ok()?;
                (!id.is_empty() && duration > 0).then(|| (id.to_string(), duration))
            })
            .collect();
        (!tracks.is_empty()).then_some(Lineup { epoch_ms, tracks })
    }

    /// The songs to queue from this moment on, and how far into the first to start.
    /// A song with only moments left is passed over for the one after it.
    pub fn from_now(&self, now_ms: i64) -> Option<(Vec<String>, i64)> {
        let durations: Vec<i64> = self.tracks.iter().map(|track| track.1).collect();
        let (mut index, mut offset) = position(&durations, now_ms - self.epoch_ms)?;
        if durations[index] - offset < 5_000 {
            index = (index + 1) % durations.len();
            offset = 0;
        }
        let keys = self.tracks.iter().cycle().skip(index).take(self.tracks.len()).map(|track| track.0.clone()).collect();
        Some((keys, offset))
    }
}

/// The server's filter for a station, given the ids it knows genres and styles by
/// (names in lower case). None when the server has none of the tags the station asks for.
pub fn filter(station: &Station, genres: &HashMap<String, String>, styles: &HashMap<String, String>) -> Option<String> {
    let ids = |names: &[&str], known: &HashMap<String, String>| -> Vec<String> {
        names.iter().filter_map(|name| known.get(&name.to_lowercase()).cloned()).collect()
    };
    let mut parts = Vec::new();
    for (field, names, known) in [("album.genre", station.genres, genres), ("album.style", station.styles, styles)] {
        if !names.is_empty() {
            let found = ids(names, known);
            if found.is_empty() {
                return None;
            }
            parts.push(format!("{field}={}", found.join(",")));
        }
    }
    if !station.decades.is_empty() {
        parts.push(format!("album.decade={}", station.decades.iter().map(|decade| decade.to_string()).collect::<Vec<_>>().join(",")));
    }
    Some(parts.join("&"))
}

pub struct Tune {
    pub station: &'static Station,
    /// Goes up with every tune; only the latest may start anything playing.
    pub generation: u64,
}

pub enum Failure {
    /// The library has nothing for this station.
    Empty,
    /// Another tune was asked for meanwhile.
    Stale,
    Other(String),
}

/// How many songs a programme holds before a fresh one is drawn: half a day or so.
const PROGRAMME: usize = 200;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

struct Tuner {
    client: Client,
    folder: PathBuf,
    tags: Option<(HashMap<String, String>, HashMap<String, String>)>,
}

impl Tuner {
    fn saved(&self, station: &Station) -> Option<Lineup> {
        Lineup::parse(&std::fs::read_to_string(self.folder.join(station.id)).ok()?)
    }

    /// The station's programme: the one in progress, or a new one when that has run out.
    fn lineup(&mut self, station: &Station, now: i64) -> Result<Lineup, Failure> {
        let old = self.saved(station);
        if let Some(lineup) = &old {
            if now - lineup.epoch_ms < lineup.total() && now >= lineup.epoch_ms {
                return Ok(lineup.clone());
            }
        }
        if self.tags.is_none() {
            let other = |error: crate::plexamp::Error| Failure::Other(error.to_string());
            let found = (self.client.tag_ids("genre").map_err(other)?, self.client.tag_ids("style").map_err(other)?);
            // A server that is busy scanning can answer with nothing; that is not kept.
            if found.0.is_empty() && found.1.is_empty() {
                return Err(Failure::Other("the server listed no genres or styles".into()));
            }
            self.tags = Some(found);
        }
        let (genres, styles) = self.tags.as_ref().expect("just loaded");
        let wanted = filter(station, genres, styles).ok_or(Failure::Empty)?;
        let found = self.client.random_tracks(&wanted, PROGRAMME).map_err(|error| Failure::Other(error.to_string()))?;
        let mut seen = HashSet::new();
        let tracks: Vec<(String, i64)> = found
            .into_iter()
            .filter(|track| track.duration_ms > 0 && seen.insert(track.rating_key.clone()))
            .map(|track| (track.rating_key, track.duration_ms))
            .collect();
        let total: i64 = tracks.iter().map(|track| track.1).sum();
        if total <= 0 {
            return Err(Failure::Empty);
        }
        let epoch_ms = match old.filter(|lineup| now >= lineup.epoch_ms) {
            // The new programme starts where the old one ended, whenever that was.
            Some(lineup) => lineup.epoch_ms + (now - lineup.epoch_ms) / lineup.total() * lineup.total(),
            // A station heard for the first time is found mid-programme.
            None => now - (now.rem_euclid(9_973) * 7_919).rem_euclid(total),
        };
        // If more than one new programme's worth has gone by, start counting from now.
        let epoch_ms = if now - epoch_ms >= total { now - (now - epoch_ms) % total } else { epoch_ms };
        let lineup = Lineup { epoch_ms, tracks };
        if let Err(error) = crate::write_whole(&self.folder.join(station.id), &lineup.to_text()) {
            eprintln!("station programme not saved: {error}");
        }
        Ok(lineup)
    }

    /// Start the station playing where its clock says it is. Gives the queue's id
    /// and how long the programme has left to run, in milliseconds.
    fn tune(&mut self, tune: &Tune, latest: &AtomicU64) -> Result<(String, i64), Failure> {
        let lineup = self.lineup(tune.station, now_ms())?;
        if latest.load(Ordering::SeqCst) != tune.generation {
            return Err(Failure::Stale);
        }
        // The clock is read as late as possible, after the slow part.
        let now = now_ms();
        let (keys, offset) = lineup.from_now(now).ok_or(Failure::Empty)?;
        // Asked again once the queue is made: a tune given up on meanwhile starts nothing.
        let queue = self
            .client
            .play_tracks(&keys, offset, || latest.load(Ordering::SeqCst) == tune.generation)
            .map_err(|error| Failure::Other(error.to_string()))?
            .ok_or(Failure::Stale)?;
        Ok((queue, lineup.epoch_ms + lineup.total() - now))
    }
}

/// How long the programme saved for a station has left to run, in milliseconds.
pub fn programme_left(folder: &Path, station: &Station) -> Option<i64> {
    let lineup = Lineup::parse(&std::fs::read_to_string(folder.join(station.id)).ok()?)?;
    Some(lineup.epoch_ms + lineup.total() - now_ms())
}

/// Tunes stations as asked, and reports each result with the tune's generation.
pub fn worker(config: Config, folder: &Path, inbox: Receiver<Tune>, latest: Arc<AtomicU64>, done: impl Fn(u64, Result<(String, i64), Failure>)) {
    let mut tuner = Tuner { client: Client::new(config), folder: folder.to_path_buf(), tags: None };
    while let Ok(mut tune) = inbox.recv() {
        // Only the last of several waiting matters.
        while let Ok(later) = inbox.try_recv() {
            tune = later;
        }
        let result = tuner.tune(&tune, &latest);
        done(tune.generation, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dial_is_in_order_and_inside_its_stops() {
        assert!(STATIONS.windows(2).all(|pair| pair[0].tenths < pair[1].tenths));
        assert!(STATIONS.iter().all(|station| station.mhz() >= LOW_STOP - 0.01 && station.mhz() <= HIGH_STOP));
        let ids: HashSet<&str> = STATIONS.iter().map(|station| station.id).collect();
        assert_eq!(ids.len(), STATIONS.len());
        assert_eq!(find("classic-rock").map(Station::frequency).as_deref(), Some("94.7"));
        assert_eq!(find("everything").map(Station::frequency).as_deref(), Some("107.9"));
    }

    #[test]
    fn holiday_is_only_there_in_december() {
        let none = HashSet::new();
        assert_eq!(on_air(false, &none).len(), STATIONS.len() - 1);
        assert_eq!(on_air(true, &none)[0].id, "holiday");
        let empty: HashSet<String> = ["jazz".to_string()].into();
        assert!(on_air(true, &empty).iter().all(|station| station.id != "jazz"));
    }

    #[test]
    fn the_nearest_station_wins_and_ties_follow_the_hand() {
        let stations = on_air(false, &HashSet::new());
        let (found, offset) = nearest(99.7, 1, &stations).unwrap();
        assert_eq!(found.id, "new-wave");
        assert!((offset - 0.2).abs() < 0.001);
        // 94.2 is half way between Country (93.7) and Classic Rock (94.7).
        assert_eq!(nearest(94.2, 1, &stations).unwrap().0.id, "classic-rock");
        assert_eq!(nearest(94.2, -1, &stations).unwrap().0.id, "country");
        assert_eq!(nearest(108.0, 0, &stations).unwrap().0.id, "everything");
        assert!(nearest(95.0, 0, &[]).is_none());
    }

    #[test]
    fn stepping_goes_station_to_station_and_round_the_ends() {
        let stations = on_air(false, &HashSet::new());
        assert_eq!(step(94.7, 1, &stations).unwrap().id, "oldies");
        assert_eq!(step(94.7, -1, &stations).unwrap().id, "country");
        // From beside a station, the step up is to that station.
        assert_eq!(step(100.2, 1, &stations).unwrap().id, "nineties");
        assert_eq!(step(107.9, 1, &stations).unwrap().id, "classical");
        assert_eq!(step(88.1, -1, &stations).unwrap().id, "everything");
        assert!(step(95.0, 1, &[]).is_none());
    }

    #[test]
    fn lamps_fall_away_from_a_station() {
        assert_eq!(signal(0.0), 5);
        assert_eq!(signal(0.1), 3);
        assert_eq!(signal(-0.2), 2);
        assert_eq!(signal(0.3), 0);
        assert_eq!(signal(2.0), 0);
    }

    #[test]
    fn the_programme_keeps_time() {
        let durations = [100, 200, 300];
        assert_eq!(position(&durations, 0), Some((0, 0)));
        assert_eq!(position(&durations, 150), Some((1, 50)));
        assert_eq!(position(&durations, 599), Some((2, 299)));
        // Round again from the top.
        assert_eq!(position(&durations, 650), Some((0, 50)));
        assert_eq!(position(&[], 10), None);
    }

    #[test]
    fn tuning_back_finds_the_station_further_on() {
        let lineup = Lineup { epoch_ms: 1_000, tracks: vec![("a".into(), 60_000), ("b".into(), 30_000), ("c".into(), 90_000)] };
        assert_eq!(Lineup::parse(&lineup.to_text()), Some(lineup.clone()));
        let (keys, offset) = lineup.from_now(1_000 + 20_000).unwrap();
        assert_eq!((keys, offset), (vec!["a".to_string(), "b".into(), "c".into()], 20_000));
        // Forty seconds later the first song has ended and the second is ten seconds in.
        let (keys, offset) = lineup.from_now(1_000 + 70_000).unwrap();
        assert_eq!((keys, offset), (vec!["b".to_string(), "c".into(), "a".into()], 10_000));
        // With two seconds of a song left, the next one starts from its top.
        let (keys, offset) = lineup.from_now(1_000 + 88_000).unwrap();
        assert_eq!((keys[0].as_str(), offset), ("c", 0));
        assert_eq!(Lineup::parse("12\nx\t0\n"), None);
    }

    #[test]
    fn recipes_become_filters() {
        let genres: HashMap<String, String> = [("jazz".to_string(), "5".to_string())].into();
        let styles: HashMap<String, String> = [("album rock".to_string(), "7".to_string()), ("arena rock".to_string(), "8".to_string())].into();
        assert_eq!(filter(find("jazz").unwrap(), &genres, &styles).as_deref(), Some("album.genre=5"));
        assert_eq!(filter(find("classic-rock").unwrap(), &genres, &styles).as_deref(), Some("album.style=7,8&album.decade=1960,1970,1980"));
        assert_eq!(filter(find("everything").unwrap(), &genres, &styles).as_deref(), Some(""));
        // A station whose tags the server has never heard of has nothing to play.
        assert_eq!(filter(find("country").unwrap(), &genres, &styles), None);
    }
}
