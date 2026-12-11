//! The noise between stations: hiss when the dial is off a station, and a sweep
//! of surging hiss while it moves. The noise is made here, from nothing, and short
//! stretches of it are layered at random places, speeds and levels so no moment
//! sounds like the one before. The sound goes to
//! the sound server beside the music, and nothing runs while it is silent.

use std::io::Write;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const RATE: usize = 24_000;
/// Samples written at a time: 20 ms.
const BLOCK: usize = RATE / 50;
/// How long one layer hands over to the next.
const FADE: usize = RATE / 4;

/// How much hiss a dial this far (in MHz) from its nearest station lets through:
/// none when dialled in, all of it from 0.4 away.
pub fn detune(offset: f32) -> f32 {
    let off = ((offset.abs() - 0.05) / 0.35).clamp(0.0, 1.0);
    // Rises quickly at first, as a real set does.
    off.sqrt()
}

/// The handle the rest of the program holds. Levels run from 0 to 1.
#[derive(Clone)]
pub struct Static {
    hiss: Arc<AtomicU32>,
    /// When the dial last moved, in milliseconds since the sound began.
    moved: Arc<AtomicU64>,
    /// Until when the pointer is crossing the dial by itself, on the same clock.
    crossing: Arc<AtomicU64>,
    /// How loud the whole of it is, to follow the player's volume.
    gain: Arc<AtomicU32>,
    began: Instant,
}

impl Static {
    pub fn start() -> Static {
        let handle = Static { hiss: Arc::new(AtomicU32::new(0)), moved: Arc::new(AtomicU64::new(0)), crossing: Arc::new(AtomicU64::new(0)), gain: Arc::new(AtomicU32::new(1.0f32.to_bits())), began: Instant::now() };
        let theirs = handle.clone();
        thread::spawn(move || run(theirs));
        handle
    }

    /// How much hiss there should be.
    pub fn set(&self, hiss: f32) {
        self.hiss.store(hiss.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Follow the player's volume, 0 to 1, so the noise is never louder than the music was.
    pub fn volume(&self, volume: f32) {
        self.gain.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// The dial moved just now: the sweep sounds for a moment after each move.
    pub fn moved(&self) {
        self.moved.store(self.began.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
    }

    /// The pointer is crossing the dial by itself, to a preset: full noise for this long.
    pub fn crossing(&self, millis: u64) {
        self.crossing.store(self.began.elapsed().as_millis() as u64 + millis, Ordering::Relaxed);
    }

    fn levels(&self) -> (f32, f32) {
        let hiss = f32::from_bits(self.hiss.load(Ordering::Relaxed));
        let now = self.began.elapsed().as_millis() as u64;
        if now < self.crossing.load(Ordering::Relaxed) {
            return (hiss.max(0.8), 0.9);
        }
        let moved = self.moved.load(Ordering::Relaxed);
        let moving = moved > 0 && now < moved + 160;
        (hiss, if moving { hiss.max(0.3) } else { 0.0 })
    }
}

/// Bring a stretch of noise to the common loudness.
fn level(samples: &mut [f32]) {
    let rms = (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len().max(1) as f32).sqrt();
    if rms > 0.0 {
        let gain = 0.12 / rms;
        samples.iter_mut().for_each(|sample| *sample *= gain);
    }
}

/// Hiss made from nothing: band-limited noise that flutters, with the odd crackle.
fn made_hiss(random: &mut Random, seconds: f32) -> Vec<f32> {
    let (mut low, mut high_in, mut high, mut flutter, mut crackle) = (0.0f32, 0.0f32, 0.0f32, 0.85f32, 0.0f32);
    let mut samples: Vec<f32> = (0..(seconds * RATE as f32) as usize)
        .map(|_| {
            let white = random.between(-1.0, 1.0);
            // Nothing much above 5 kHz or below 250 Hz, like a set's own passband.
            low += (white - low) * 0.72;
            high = 0.94 * (high + low - high_in);
            high_in = low;
            flutter = (flutter + random.between(-0.004, 0.004)).clamp(0.6, 1.0);
            if random.next() < 0.00025 {
                crackle = random.between(0.8, 2.5);
            }
            crackle *= 0.985;
            high * flutter + crackle * random.between(-1.0, 1.0)
        })
        .collect();
    level(&mut samples);
    samples
}

/// A dial in motion, the FM way: no whistles, only hiss that surges, thins and
/// drops out for an instant as stations pass under the needle.
fn made_sweep(random: &mut Random, seconds: f32) -> Vec<f32> {
    let hiss = made_hiss(random, seconds);
    let (mut left, mut loud, mut loud_to, mut pace, mut dull, mut dull_to, mut soft) = (0usize, 0.6f32, 1.0f32, 0.01f32, 0.0f32, 0.0f32, 0.0f32);
    let mut samples: Vec<f32> = hiss
        .iter()
        .map(|noise| {
            if left == 0 {
                left = (random.between(0.05, 0.35) * RATE as f32) as usize;
                // Now and then a station almost catches, and the hiss falls away.
                loud_to = if random.next() < 0.25 { random.between(0.05, 0.25) } else { random.between(0.6, 1.0) };
                // Some changes snap and some slide.
                pace = if random.next() < 0.5 { 0.02 } else { 0.002 };
                dull_to = random.between(0.0, 0.8);
            }
            left -= 1;
            loud += (loud_to - loud) * pace;
            dull += (dull_to - dull) * 0.002;
            // A duller copy of the hiss, mixed in by turns, changes its colour.
            soft += (noise - soft) * 0.25;
            (noise * (1.0 - dull) + soft * dull * 1.6) * loud
        })
        .collect();
    level(&mut samples);
    samples
}

struct Random(u64);

impl Random {
    fn new() -> Random {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Random(nanos | 1)
    }

    /// Between 0 and 1.
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }

    fn between(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * self.next()
    }
}

/// One stretch of one recording, played a little fast or slow.
struct Layer {
    clip: usize,
    at: f64,
    speed: f64,
    gain: f32,
    /// Samples still to play before the next layer takes over.
    left: usize,
}

/// Two layers of the same kind of noise, one handing over to the next.
struct Voice {
    clips: Vec<Vec<f32>>,
    now: Layer,
    next: Option<Layer>,
    faded: usize,
}

impl Voice {
    fn new(clips: Vec<Vec<f32>>, random: &mut Random) -> Voice {
        let clips: Vec<Vec<f32>> = clips.into_iter().filter(|clip| clip.len() > RATE).collect();
        let now = Voice::pick(&clips, random, usize::MAX);
        Voice { clips, now, next: None, faded: 0 }
    }

    fn pick(clips: &[Vec<f32>], random: &mut Random, not: usize) -> Layer {
        if clips.is_empty() {
            return Layer { clip: 0, at: 0.0, speed: 1.0, gain: 0.0, left: RATE };
        }
        let mut clip = (random.next() * clips.len() as f32) as usize % clips.len();
        if clip == not && clips.len() > 1 {
            clip = (clip + 1) % clips.len();
        }
        let speed = random.between(0.88, 1.12) as f64;
        // Long enough to leave room for the stretch and the hand-over.
        let left = (random.between(0.6, 2.2) * RATE as f32) as usize;
        let room = clips[clip].len() as f64 - (left + FADE) as f64 * speed - 2.0;
        let left = if room < 0.0 { RATE / 2 } else { left };
        let room = (clips[clip].len() as f64 - (left + FADE) as f64 * speed - 2.0).max(0.0);
        Layer { clip, at: room * random.next() as f64, speed, gain: random.between(0.75, 1.0), left }
    }

    fn sample(clips: &[Vec<f32>], layer: &mut Layer) -> f32 {
        let Some(clip) = clips.get(layer.clip) else { return 0.0 };
        let whole = layer.at as usize;
        let value = match (clip.get(whole), clip.get(whole + 1)) {
            (Some(a), Some(b)) => a + (b - a) * (layer.at - whole as f64) as f32,
            _ => 0.0,
        };
        layer.at += layer.speed;
        value * layer.gain
    }

    fn step(&mut self, random: &mut Random) -> f32 {
        let mut value = Voice::sample(&self.clips, &mut self.now);
        if self.now.left > 0 {
            self.now.left -= 1;
            return value;
        }
        if self.next.is_none() {
            self.next = Some(Voice::pick(&self.clips, random, self.now.clip));
            self.faded = 0;
        }
        let across = self.faded as f32 / FADE as f32;
        if let Some(next) = self.next.as_mut() {
            // Equal power, so the noise does not dip in the middle.
            value = value * (1.0 - across).sqrt() + Voice::sample(&self.clips, next) * across.sqrt();
        }
        self.faded += 1;
        if self.faded >= FADE {
            if let Some(next) = self.next.take() {
                self.now = next;
            }
        }
        value
    }
}

/// Everything the noise is made from, and the levels it has reached.
struct Mixer {
    random: Random,
    hiss: Voice,
    sweep: Voice,
    hiss_level: f32,
    sweep_level: f32,
}

impl Mixer {
    fn new() -> Mixer {
        let mut random = Random::new();
        let hiss = (0..3).map(|_| made_hiss(&mut random, 5.0)).collect();
        let sweep = (0..3).map(|_| made_sweep(&mut random, 4.0)).collect();
        let hiss = Voice::new(hiss, &mut random);
        let sweep = Voice::new(sweep, &mut random);
        Mixer { random, hiss, sweep, hiss_level: 0.0, sweep_level: 0.0 }
    }

    fn silent(&self) -> bool {
        self.hiss_level < 0.001 && self.sweep_level < 0.001
    }

    /// The next block, with the levels easing toward where they were asked to be.
    fn block(&mut self, hiss: f32, sweep: f32) -> Vec<i16> {
        (0..BLOCK)
            .map(|_| {
                // About 40 ms to arrive.
                self.hiss_level += (hiss - self.hiss_level) * 0.001;
                self.sweep_level += (sweep - self.sweep_level) * 0.001;
                let mixed = self.hiss.step(&mut self.random) * self.hiss_level * self.hiss_level * 2.2
                    + self.sweep.step(&mut self.random) * self.sweep_level * 1.6;
                // Loud moments are rounded off, not clipped.
                (mixed.tanh() * 30000.0) as i16
            })
            .collect()
    }
}

fn open() -> Option<Child> {
    crate::vu::tool("pacat")
        .args(["--playback", "--raw", "--rate=24000", "--channels=1", "--format=s16le", "--latency-msec=40"])
        .args(["--client-name=Tuner", "--stream-name=Static between stations"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn close(player: &mut Option<Child>) {
    if let Some(mut child) = player.take() {
        drop(child.stdin.take());
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn run(levels: Static) {
    let mut mixer = Mixer::new();
    let mut player: Option<Child> = None;
    let mut due = Instant::now();
    let mut quiet_since = Instant::now();
    // After a failure to start the player, wait before trying again.
    let mut retry = Instant::now();
    let block = Duration::from_millis(20);
    loop {
        let (hiss, sweep) = levels.levels();
        if hiss <= 0.0 && sweep <= 0.0 && mixer.silent() {
            if player.is_some() && quiet_since.elapsed() > Duration::from_secs(3) {
                close(&mut player);
            }
            thread::sleep(Duration::from_millis(25));
            due = Instant::now();
            continue;
        }
        quiet_since = Instant::now();
        if player.is_none() {
            if Instant::now() < retry {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            player = open();
            due = Instant::now();
            if player.is_none() {
                retry = Instant::now() + Duration::from_secs(5);
                continue;
            }
        }
        let gain = f32::from_bits(levels.gain.load(Ordering::Relaxed));
        let samples = mixer.block(hiss, sweep);
        let bytes: Vec<u8> = samples.iter().flat_map(|sample| ((*sample as f32 * gain) as i16).to_le_bytes()).collect();
        let written = player.as_mut().and_then(|child| child.stdin.as_mut()).map(|pipe| pipe.write_all(&bytes).is_ok());
        if written != Some(true) {
            close(&mut player);
            retry = Instant::now() + Duration::from_secs(2);
            continue;
        }
        // Keep to the clock, so the sound never queues up behind the dial.
        due += block;
        let now = Instant::now();
        if due > now {
            thread::sleep(due - now);
        } else if now - due > Duration::from_millis(120) {
            due = now;
        }
    }
}

/// Turns the music down under the static, and back up. It works on Plexamp's own
/// stream at the sound server, so the volume the listener set is left alone.
#[derive(Clone)]
pub struct Duck(Sender<f32>);

impl Duck {
    pub fn start() -> Duck {
        let (sender, inbox) = mpsc::channel::<f32>();
        thread::spawn(move || {
            // Unknown at first: a stream left turned down by an earlier run is put right.
            let mut now = -1.0f32;
            let mut want = 1.0f32;
            let mut tries = 0;
            loop {
                // It never gives up: with nothing playing there is no stream to set, and the
                // music must not come back turned down. It only asks less often.
                let settled = (now - want).abs() < 0.01;
                let wait = match tries {
                    0 => 60,
                    1..=15 => 2000,
                    _ => 10_000,
                };
                let heard = if settled { inbox.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { inbox.recv_timeout(Duration::from_millis(wait)) };
                match heard {
                    Ok(gain) => {
                        want = gain.clamp(0.0, 1.0);
                        while let Ok(later) = inbox.try_recv() {
                            want = later.clamp(0.0, 1.0);
                        }
                        tries = 0;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if (now - want).abs() < 0.01 {
                    continue;
                }
                // Down at once, up over a few steps.
                let next = if want > now && now >= 0.0 { want.min(now + 0.2) } else { want };
                if apply(next) {
                    now = next;
                    tries = 0;
                } else {
                    tries = (tries + 1).min(100);
                }
            }
        });
        Duck(sender)
    }

    /// 1 for the music at its own level, 0 for none of it.
    pub fn set(&self, gain: f32) {
        let _ = self.0.send(gain);
    }
}

/// The sound server's numbers for Plexamp's streams, from its list of what is playing.
fn plexamp_streams(listing: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut current: Option<String> = None;
    for line in listing.lines() {
        if let Some(number) = line.trim().strip_prefix("Sink Input #") {
            current = Some(number.trim().to_string());
        } else if line.contains("application.process.binary = \"node\"") {
            found.extend(current.take());
        }
    }
    found
}

/// Set the level of every Plexamp stream. False when there is none, or it could not be done.
fn apply(gain: f32) -> bool {
    let Ok(listing) = crate::vu::tool("pactl").args(["list", "sink-inputs"]).output() else { return false };
    let streams = plexamp_streams(&String::from_utf8_lossy(&listing.stdout));
    let level = format!("{}%", (gain * 100.0).round() as i32);
    !streams.is_empty()
        && streams.iter().all(|stream| {
            crate::vu::tool("pactl").args(["set-sink-input-volume", stream, &level]).status().map(|status| status.success()).unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn made_noise_is_level() {
        let mut random = Random::new();
        for clip in [made_hiss(&mut random, 2.0), made_sweep(&mut random, 2.0)] {
            assert_eq!(clip.len(), RATE * 2);
            let rms = (clip.iter().map(|sample| sample * sample).sum::<f32>() / clip.len() as f32).sqrt();
            assert!((rms - 0.12).abs() < 0.01);
        }
    }

    #[test]
    fn plexamp_is_found_among_the_streams() {
        let listing = "Sink Input #12\n\tVolume: x\n\t\tapplication.process.binary = \"pacat\"\nSink Input #4756\n\tDriver: y\n\t\tapplication.process.binary = \"node\"\n";
        assert_eq!(plexamp_streams(listing), vec!["4756".to_string()]);
        assert!(plexamp_streams("").is_empty());
    }

    #[test]
    fn dialled_in_is_quiet_and_halfway_is_all_noise() {
        assert_eq!(detune(0.0), 0.0);
        assert_eq!(detune(-0.04), 0.0);
        assert!(detune(0.2) > 0.5 && detune(0.2) < 0.8);
        assert_eq!(detune(0.4), 1.0);
        assert_eq!(detune(3.0), 1.0);
    }

    #[test]
    fn noise_follows_its_level() {
        let mut mixer = Mixer::new();
        assert!(mixer.block(0.0, 0.0).iter().all(|sample| *sample == 0));
        // Many seconds, across several hand-overs between layers.
        let mut loud = 0i32;
        for _ in 0..600 {
            let block = mixer.block(1.0, 1.0);
            assert!(block.iter().all(|sample| sample.unsigned_abs() <= 30000));
            loud = loud.max(block.iter().map(|sample| sample.unsigned_abs() as i32).max().unwrap_or(0));
        }
        assert!(loud > 3000);
        for _ in 0..50 {
            mixer.block(0.0, 0.0);
        }
        assert!(mixer.silent());
    }
}
