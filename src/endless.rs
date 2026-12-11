//! Keeps the music going: when the queue is about to run out, songs that go
//! with its last one are added to the end, so there is always something next.
//!
//! Nothing is added to a station (which never ends on its own), while the
//! queue is set to repeat, or when the setting is switched off. Songs are only
//! ever added at the very end; nothing already queued is moved or removed.

use std::collections::{HashSet, VecDeque};
use std::thread;
use std::time::Duration;

use crate::plexamp::{Client, Config, Queue, Track};

/// How often the queue is looked at.
const EVERY: Duration = Duration::from_secs(10);
/// Songs are added when this few, or fewer, are left after the one playing.
const WHEN_LEFT: usize = 1;
/// How many are added at a time.
const ADD: usize = 10;
/// Songs added lately are not picked again until this many others have been.
const REMEMBERED: usize = 150;
const WINDOW: u32 = 80;

/// The song to find more like, if the queue is about to run out: its last.
fn seed<'a>(queue: &'a Queue, current_item: &str, repeat: i32) -> Option<&'a Track> {
    // A station refills itself, and a repeating queue never ends.
    if !queue.can_shuffle || repeat != 0 {
        return None;
    }
    let place = queue.tracks.iter().position(|track| track.item_id == current_item)?;
    (queue.tracks.len() - place - 1 <= WHEN_LEFT).then(|| queue.tracks.last()).flatten()
}

/// The first few of `found` that are neither in the queue nor added lately.
fn pick(found: Vec<Track>, queue: &Queue, lately: &VecDeque<String>) -> Vec<Track> {
    let queued: HashSet<&str> = queue.tracks.iter().map(|track| track.rating_key.as_str()).collect();
    found
        .into_iter()
        .filter(|track| !queued.contains(track.rating_key.as_str()) && !lately.contains(&track.rating_key))
        .take(ADD)
        .collect()
}

/// Watch the queue until the program ends. `on` says whether the setting is switched on.
pub fn worker(config: Config, on: impl Fn() -> bool) {
    let mut client = Client::new(config);
    let mut lately: VecDeque<String> = VecDeque::new();
    loop {
        thread::sleep(EVERY);
        if !on() {
            continue;
        }
        let Ok(now) = client.timeline() else { continue };
        let (Some(queue_id), Some(current), Some(_)) = (&now.queue_id, &now.queue_item_id, &now.rating_key) else { continue };
        let Ok(queue) = client.queue(queue_id, WINDOW) else { continue };
        let Some(last) = seed(&queue, current, now.repeat) else { continue };
        if last.artist_key.is_empty() {
            continue;
        }
        let found = match client.related(&last.artist_key, &last.rating_key) {
            Ok(found) => found,
            Err(error) => {
                eprintln!("endless queue: nothing found to add: {error}");
                continue;
            }
        };
        let mut chosen = pick(found, &queue, &lately);
        if chosen.is_empty() {
            // Everything related has been played lately: allow it again.
            lately.clear();
            continue;
        }
        // Not all of one artist's songs in a row at the join: the last song's own artist goes later.
        chosen.sort_by_key(|track| track.artist_key == last.artist_key);
        let keys: Vec<&str> = chosen.iter().map(|track| track.rating_key.as_str()).collect();
        match client.enqueue_all(queue_id, &keys) {
            Ok(()) => {
                lately.extend(keys.iter().map(|key| key.to_string()));
                while lately.len() > REMEMBERED {
                    lately.pop_front();
                }
            }
            Err(error) => eprintln!("endless queue: songs not added: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(key: &str, item: &str) -> Track {
        Track { rating_key: key.into(), item_id: item.into(), ..Track::default() }
    }

    fn queue(items: &[(&str, &str)]) -> Queue {
        Queue { tracks: items.iter().map(|(key, item)| track(key, item)).collect(), can_shuffle: true, ..Queue::default() }
    }

    #[test]
    fn songs_are_wanted_only_as_the_queue_runs_out() {
        let three = queue(&[("1", "a"), ("2", "b"), ("3", "c")]);
        // Two still to come: leave it.
        assert_eq!(seed(&three, "a", 0), None);
        // One to come, or none: more like the last song.
        assert_eq!(seed(&three, "b", 0).map(|track| track.rating_key.as_str()), Some("3"));
        assert_eq!(seed(&three, "c", 0).map(|track| track.rating_key.as_str()), Some("3"));
        // Not while repeating, in a station, or when the playing song is not in view.
        assert_eq!(seed(&three, "c", 2), None);
        assert_eq!(seed(&Queue { can_shuffle: false, ..three.clone() }, "c", 0), None);
        assert_eq!(seed(&three, "z", 0), None);
    }

    #[test]
    fn songs_queued_or_added_lately_are_passed_over() {
        let playing = queue(&[("1", "a"), ("2", "b")]);
        let lately: VecDeque<String> = ["5".to_string()].into();
        let found = (1..=20).map(|key| track(&key.to_string(), "")).collect();
        let keys: Vec<String> = pick(found, &playing, &lately).into_iter().map(|track| track.rating_key).collect();
        assert_eq!(keys, ["3", "4", "6", "7", "8", "9", "10", "11", "12", "13"]);
    }
}
