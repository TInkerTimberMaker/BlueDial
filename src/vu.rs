//! The real level of the sound being played, for the needle meters.
//!
//! Plexamp does not report it, but when its output goes through the system's
//! sound server (PipeWire, which also answers to PulseAudio's tools) the sound
//! can be listened to on its way out: every output there has a "monitor".
//! `parec` records that monitor at a low rate and this module measures how
//! loud each channel is, forty milliseconds at a time, and how that loudness
//! is spread from bass to treble, for the row of frequency bars.
//!
//! It only listens while something is actually playing through the sound
//! server. Listening at other times would make the server hold the sound card
//! open, which would stop Plexamp using the card directly.

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Enough to tell frequencies apart up to 16 kHz.
const RATE: usize = 32000;
/// Frames measured at a time: 40 ms.
const FRAMES: usize = RATE / 25;
/// How many frequency bars there are, and the samples each analysis looks at.
pub const BARS: usize = 16;
const SPAN: usize = 1024;
/// The bars run from deep bass to high treble, each a fixed musical interval wide.
const LOWEST_HZ: f32 = 60.0;
const HIGHEST_HZ: f32 = 14000.0;
/// How often to look at whether anything is playing through the sound server.
const LOOK_EVERY: Duration = Duration::from_secs(3);

/// The loudness of each channel, 0 to 1 of full scale, and when sound was last heard.
#[derive(Clone, Copy, Default)]
pub struct Level {
    pub left: f32,
    pub right: f32,
    /// Each channel as it was recorded, before that gain: 0 to 1 of full scale. For the
    /// chart recorder, whose scale is in decibels below full scale.
    pub raw: [f32; 2],
    /// How strong each band of frequencies is, bass first, 0 to 1.
    pub bars: [f32; BARS],
    pub heard: Option<Instant>,
    /// When the recorder last delivered a block at all, silent or not: its sign of life.
    pub arrived: Option<Instant>,
    /// Goes up each time the recorder is started again or the sound goes out another way:
    /// what was heard before then belongs to a different listening.
    pub session: u32,
}

pub type Shared = Arc<Mutex<Level>>;

/// How many of a block's latest frames are kept for the stereo scope: 32 ms.
pub const PAIRS: usize = 1024;
/// How many samples a side trace of the scope shows.
pub const TRACE: usize = 448;

/// The latest stretch of both channels, sample beside sample, for the stereo scope.
#[derive(Default)]
pub struct Scope {
    /// (left, right), each -1 to 1 or so: brought up by the one gain the meters use.
    pub pairs: Vec<[f32; 2]>,
    pub taken: Option<Instant>,
    /// Goes up with each new stretch.
    pub block: u64,
}

pub type SharedScope = Arc<Mutex<Scope>>;

/// The last `keep` frames of interleaved 16-bit stereo, both channels of a frame together
/// and both multiplied by the same `gain`, so their balance and phase stay as recorded.
pub fn paired(bytes: &[u8], gain: f32, keep: usize) -> Vec<[f32; 2]> {
    let frames = bytes.len() / 4;
    bytes[frames.saturating_sub(keep) * 4..frames * 4]
        .chunks_exact(4)
        .map(|frame| [gain * i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.0, gain * i16::from_le_bytes([frame[2], frame[3]]) as f32 / 32768.0])
        .collect()
}

/// Where a `window` of `samples` should start so a repeating wave stands still: at the
/// latest place the wave climbs through zero, having first been below `-threshold`
/// (so noise about zero does not count), that still leaves a whole window after it.
/// With no such place, the latest whole window. `None` when there are too few samples.
pub fn locked(samples: &[f32], window: usize, threshold: f32) -> Option<usize> {
    let last = samples.len().checked_sub(window)?;
    let (mut armed, mut found) = (false, None);
    for index in 1..=last {
        if samples[index - 1] < -threshold {
            armed = true;
        }
        if armed && samples[index - 1] < 0.0 && samples[index] >= 0.0 {
            (armed, found) = (false, Some(index));
        }
    }
    Some(found.unwrap_or(last))
}

/// The last five seconds of the frequency bars, a row every tenth of a second, for the
/// spectrum waterfall. It keeps its own steady clock: a row is due every 100 ms whatever
/// the pace of the caller, a slot nobody filled is a flat row (never the old sound again),
/// and with no sound the rows go flat one by one until nothing is left.
#[derive(Default)]
pub struct Waterfall {
    rows: VecDeque<[f32; BARS]>,
    due: Option<Instant>,
}

impl Waterfall {
    /// Five seconds and now.
    pub const ROWS: usize = 51;
    pub const EVERY: Duration = Duration::from_millis(100);

    /// Take the rows that have fallen due by `now`; the latest of them is `bands`
    /// (`None` when no sound is heard). Whether the picture changed.
    pub fn tick(&mut self, now: Instant, bands: Option<[f32; BARS]>) -> bool {
        let Some(due) = self.due else {
            self.due = Some(now + Self::EVERY);
            return self.push(bands);
        };
        if now < due {
            return false;
        }
        let missed = ((now - due).as_millis() / Self::EVERY.as_millis()).min(Self::ROWS as u128) as u32;
        let mut changed = false;
        for _ in 0..missed {
            changed |= self.push(None);
        }
        changed |= self.push(bands);
        // Far behind (the view was away): start the clock again from here.
        self.due = Some(if missed as usize >= Self::ROWS { now + Self::EVERY } else { due + Self::EVERY * (missed + 1) });
        changed
    }

    fn push(&mut self, bands: Option<[f32; BARS]>) -> bool {
        let row = bands.unwrap_or([0.0; BARS]);
        let flat = |row: &[f32; BARS]| row.iter().all(|value| *value <= 0.0);
        if flat(&row) && self.rows.iter().all(flat) {
            // Drained: nothing is left to scroll.
            let had = !self.rows.is_empty();
            self.rows.clear();
            return had;
        }
        self.rows.push_front(row);
        self.rows.truncate(Self::ROWS);
        true
    }

    /// Forget everything: the sound now comes from somewhere else, or cannot be heard.
    /// Whether there was anything to forget.
    pub fn clear(&mut self) -> bool {
        let had = !self.rows.is_empty();
        self.rows.clear();
        self.due = None;
        had
    }

    /// The rows, newest first.
    pub fn rows(&self) -> impl DoubleEndedIterator<Item = &[f32; BARS]> + ExactSizeIterator {
        self.rows.iter()
    }
}

/// The magic eye: how far each edge of the dark wedge stands from twelve o'clock, in
/// radians, for a level of 0 to 1. Wide open (2.6, the edges at about seven and five) at rest, all but shut (0.075) at full.
pub fn eye_half_gap(level: f32) -> f32 {
    2.6 - 2.525 * level.clamp(0.0, 1.0)
}

/// The dot matrix: 64 columns of 32 cells across the 16 bands.
pub const COLUMNS: usize = 64;
pub const CELLS: usize = 32;
/// Its peak marks, once they have hung, fall this many rows a second: the whole height in
/// 1.6 s, as the LED spectrum's do.
pub const CELL_FALL: f32 = 20.0;

/// How long a peak mark hangs where the level left it before it falls.
pub const PEAK_HANG: f32 = 0.5;

/// A peak mark that goes up with its level at once, hangs for `PEAK_HANG` seconds when the
/// level drops away, then falls `fall` a second until the level meets it. `hang` is the
/// time it still has to hang.
pub fn hung(peak: &mut f32, hang: &mut f32, level: f32, secs: f32, fall: f32) {
    if level >= *peak {
        (*peak, *hang) = (level, PEAK_HANG);
    } else if *hang > 0.0 {
        *hang -= secs;
    } else {
        *peak = level.max(*peak - fall * secs);
    }
}

/// How many cells of a dot-matrix column are lit: the bands are four columns apart with
/// the first centred at column 1.5. The two columns at a band's place show that band
/// alone, so each band can be told from the next; the two between take a quarter of the
/// further neighbour. A little gain fills the top row before a band is quite at full.
pub fn matrix_cells(bands: &[f32; BARS], column: usize) -> usize {
    let along = ((column as f32 - 1.5) / 4.0).clamp(0.0, (BARS - 1) as f32);
    let (band, share) = (along.floor() as usize, ((along.fract() - 0.25) / 0.5).clamp(0.0, 1.0));
    let level = bands[band] * (1.0 - share) + bands[(band + 1).min(BARS - 1)] * share;
    (CELLS as f32 * (1.12 * level).clamp(0.0, 1.0)).round() as usize
}

/// The mechanical spectrum's sixteen pointers: each is drawn to its band by a spring and
/// held back by friction, so it lags, overshoots a little and settles. The sum is done
/// in steps of 50 ms however often it is asked, and what is shown glides between the last
/// two steps, so the motion is the same at any frame rate.
#[derive(Default)]
pub struct Pointers {
    place: [f32; BARS],
    before: [f32; BARS],
    speed: [f32; BARS],
    /// Time passed that has not yet made a whole step.
    owed: f32,
}

impl Pointers {
    pub const STEP: f32 = 0.05;
    const DAMPING: f32 = 0.54;
    const STIFFNESS: f32 = 0.24;

    /// `secs` more have passed with the bands at `bands` (0 to 1).
    pub fn advance(&mut self, secs: f32, bands: &[f32; BARS]) {
        // Away for a while: a second's worth of steps is plenty to settle.
        self.owed = (self.owed + secs.max(0.0)).min(1.0);
        while self.owed >= Self::STEP {
            self.owed -= Self::STEP;
            self.before = self.place;
            for bar in 0..BARS {
                self.speed[bar] = Self::DAMPING * self.speed[bar] + Self::STIFFNESS * (bands[bar].clamp(0.0, 1.0) - self.place[bar]);
                self.place[bar] = (self.place[bar] + self.speed[bar]).clamp(0.0, 1.0);
            }
        }
    }

    /// Where each pointer is now, 0 (the foot of its scale) to 1.
    pub fn shown(&self) -> [f32; BARS] {
        let along = self.owed / Self::STEP;
        std::array::from_fn(|bar| self.before[bar] + (self.place[bar] - self.before[bar]) * along)
    }

    /// All at the foot and still.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The reel-to-reel deck. Its two reels are at (238, 150) and (642, 150) of the instrument
/// area; the tape winds from a full pack (126 px) on the left down to the hub (49 px) while
/// the right fills, passing the heads at a steady 115 px a second.
pub const REEL_CENTRES: [(f32, f32); 2] = [(238.0, 150.0), (642.0, 150.0)];
const REEL_HUB: f64 = 49.0;
const REEL_FULL: f64 = 126.0;
const TAPE_SPEED: f64 = 115.0;
/// The guide roller the tape runs to from each reel, and its radius.
const TAPE_GUIDES: [(f32, f32); 2] = [(93.0, 307.0), (787.0, 307.0)];
const TAPE_GUIDE_RADIUS: f32 = 19.0;

/// One reel: how far out its pack of tape reaches (px), how far it has turned (radians
/// clockwise, 0 to 2π), and the stretch of tape from the pack to its guide: where it
/// leaves the pack (x, y), its length and its direction (radians clockwise from +x).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reel {
    pub radius: f32,
    pub turn: f32,
    pub span: [f32; 4],
}

/// Both reels, `position` seconds into a tape `duration` seconds long. The packs share the
/// tape by area and each reel has turned as far as that much tape at that radius takes it,
/// so the tape's speed is the same all the way through. With the length not known
/// (`duration` not above zero) the packs are equal and the reels turn at the speed that goes
/// with it. Before the start and past the end it stays at the start and the end.
pub fn reels(position: f64, duration: f64) -> [Reel; 2] {
    let area = REEL_FULL * REEL_FULL - REEL_HUB * REEL_HUB;
    let known = duration.is_finite() && duration > 0.0;
    let position = if position.is_finite() { position.max(0.0) } else { 0.0 };
    let done = if known { (position / duration).clamp(0.0, 1.0) } else { 0.5 };
    let radius = [(REEL_HUB * REEL_HUB + area * (1.0 - done)).sqrt(), (REEL_HUB * REEL_HUB + area * done).sqrt()];
    let turn = if known {
        [-2.0 * TAPE_SPEED * duration * (REEL_FULL - radius[0]) / area, -2.0 * TAPE_SPEED * duration * (radius[1] - REEL_HUB) / area]
    } else {
        [-TAPE_SPEED * position / radius[0], -TAPE_SPEED * position / radius[1]]
    };
    std::array::from_fn(|side| Reel {
        radius: radius[side] as f32,
        turn: turn[side].rem_euclid(std::f64::consts::TAU) as f32,
        span: tape_span(side, radius[side] as f32),
    })
}

/// The tape between a pack of `radius` and its guide roller: the line touching both on the
/// outside. Where it leaves the pack (x, y), its length, and its direction.
pub fn tape_span(side: usize, radius: f32) -> [f32; 4] {
    let ((x, y), (guide_x, guide_y)) = (REEL_CENTRES[side], TAPE_GUIDES[side]);
    let sign = if side == 0 { -1.0 } else { 1.0 };
    let apart = (guide_y - y).hypot(guide_x - x);
    let lean = (guide_y - y).atan2((guide_x - x).abs()) - ((radius - TAPE_GUIDE_RADIUS) / apart).clamp(-1.0, 1.0).acos();
    let (across, down) = (sign * lean.cos(), lean.sin());
    let (from_x, from_y) = (x + across * radius, y + down * radius);
    let (run_x, run_y) = (guide_x + across * TAPE_GUIDE_RADIUS - from_x, guide_y + down * TAPE_GUIDE_RADIUS - from_y);
    [from_x, from_y, run_x.hypot(run_y), run_y.atan2(run_x)]
}

/// The deck's counter: minutes and seconds of `position` (seconds), a digit to each wheel.
pub fn counter(position: f64) -> [i32; 4] {
    let whole = if position.is_finite() { position.max(0.0) as i64 } else { 0 };
    [(whole / 600 % 10) as i32, (whole / 60 % 10) as i32, (whole / 10 % 6) as i32, (whole % 10) as i32]
}

/// The persistence scope shows this many samples of each channel across its screen (28 ms:
/// twenty divisions of 1.4 ms at the 32 kHz the sound is recorded at), and needs a whole
/// block of pairs so there is room to find the place to start.
pub const SWEEP: usize = 896;
pub const SWEEP_PAIRS: usize = FRAMES;
/// What one division of the persistence scope's screen is, in milliseconds: as its glass says.
#[cfg(test)]
pub const SWEEP_DIVISION_MS: f32 = SWEEP as f32 * 1000.0 / RATE as f32 / 20.0;

/// One channel's sweep for the persistence scope: `SWEEP` samples of `pairs` scaled by
/// `trim` and kept within -1 to 1, starting where the wave climbs through zero (see
/// `locked`). `None` when there are too few samples.
pub fn sweep(pairs: &[[f32; 2]], side: usize, trim: f32, threshold: f32) -> Option<Vec<f32>> {
    let samples: Vec<f32> = pairs.iter().map(|pair| pair[side] * trim).collect();
    let start = locked(&samples, SWEEP, threshold * trim)?;
    Some(samples[start..start + SWEEP].iter().map(|sample| sample.clamp(-1.0, 1.0)).collect())
}

/// One line of the persistence scope as it lies on the picture: for each column of pixels
/// the rows it touches and how much of each (0 to 255), nothing kept for the rest.
struct Stroke {
    first: Vec<u16>,
    start: Vec<u32>,
    cover: Vec<u8>,
}

impl Stroke {
    /// The line through `rows` (a sample to each `Persistence::PITCH` of a pixel, the first
    /// at `Persistence::LEFT`; each the row it is on, within the band), drawn once for each
    /// of `halves`, half a width. How far each pixel is from the line is worked out once
    /// for them all.
    fn all<const WIDTHS: usize>(rows: &[f32], halves: [f32; WIDTHS]) -> [Stroke; WIDTHS] {
        let width = Persistence::SIZE.0;
        let widest = halves.iter().fold(0.0f32, |widest, half| widest.max(*half)) + 0.5;
        let last = rows.len().saturating_sub(1);
        // Each piece of line between two samples: its start, its run, and one over its length squared.
        let pieces: Vec<[f32; 5]> = (0..rows.len())
            .map(|sample| {
                let (x, y) = (Persistence::LEFT + sample as f32 * Persistence::PITCH, rows[sample]);
                let (dx, dy) = if sample < last { (Persistence::PITCH, rows[sample + 1] - y) } else { (0.0, 0.0) };
                [x, y, dx, dy, 1.0 / (dx * dx + dy * dy).max(1e-9)]
            })
            .collect();
        let mut strokes: [Stroke; WIDTHS] = std::array::from_fn(|_| Stroke { first: Vec::with_capacity(width), start: Vec::with_capacity(width + 1), cover: Vec::new() });
        let mut away: Vec<f32> = Vec::with_capacity(Persistence::BAND);
        for column in 0..width {
            let x = column as f32 + 0.5;
            let (from, to) = ((x - widest - Persistence::LEFT) / Persistence::PITCH, (x + widest - Persistence::LEFT) / Persistence::PITCH);
            let mut top = 0;
            away.clear();
            if !rows.is_empty() && to >= 0.0 && from <= last as f32 {
                let (from, to) = (from.floor().max(0.0) as usize, (to.ceil() as usize).min(last));
                let (mut highest, mut lowest) = (f32::MAX, f32::MIN);
                for row in &rows[from..=to] {
                    (highest, lowest) = (highest.min(*row), lowest.max(*row));
                }
                top = (highest - widest).floor().clamp(0.0, Persistence::BAND as f32) as usize;
                let bottom = (lowest + widest).ceil().clamp(0.0, Persistence::BAND as f32) as usize;
                // The pieces of line that pass this column (the last sample alone is a point).
                let near = &pieces[from..to.max(from + 1)];
                for row in top..bottom {
                    let y = row as f32 + 0.5;
                    let mut nearest = f32::MAX;
                    for [ax, ay, dx, dy, over] in near {
                        let along = (((x - ax) * dx + (y - ay) * dy) * over).clamp(0.0, 1.0);
                        let (off_x, off_y) = (x - ax - along * dx, y - ay - along * dy);
                        nearest = nearest.min(off_x * off_x + off_y * off_y);
                    }
                    away.push(nearest.sqrt());
                }
            }
            for (stroke, half) in strokes.iter_mut().zip(halves) {
                // Only the rows this width reaches are kept.
                let reach = half + 0.5;
                let from = away.iter().position(|away| *away < reach).unwrap_or(away.len());
                let to = away.iter().rposition(|away| *away < reach).map_or(from, |row| row + 1);
                stroke.start.push(stroke.cover.len() as u32);
                stroke.first.push((top + from) as u16);
                stroke.cover.extend(away[from..to].iter().map(|away| ((reach - away).clamp(0.0, 1.0) * 255.0) as u8));
            }
        }
        for stroke in &mut strokes {
            stroke.start.push(stroke.cover.len() as u32);
        }
        strokes
    }

    /// Add this line, `weight` strong, to a band's light.
    fn add(&self, light: &mut [u32], weight: u32) {
        let width = Persistence::SIZE.0;
        for column in 0..width {
            let cover = &self.cover[self.start[column] as usize..self.start[column + 1] as usize];
            for (row, cover) in cover.iter().enumerate() {
                light[(self.first[column] as usize + row) * width + column] += *cover as u32 * weight;
            }
        }
    }
}

/// The persistence scope: each channel's sweep now, bright with a soft halo, and the fifteen
/// before it fading behind, a new one every 50 ms by its own count of the time. It makes
/// one picture of the part of the screen the lines can reach, light only: every pixel is
/// to be added to what is behind it (its alpha is 0).
pub struct Persistence {
    /// Each channel's sweep now: sharp, its halo, and thin as it will be once it is past.
    now: [Option<[Stroke; 3]>; 2],
    past: [VecDeque<Stroke>; 2],
    /// Time passed that has not yet made a whole step.
    owed: f32,
    /// How many sweeps in a row have been the level line of no sound.
    level: usize,
    light: Vec<u32>,
    shades: [Vec<[u8; 3]>; 2],
}

impl Persistence {
    pub const STEP: f32 = 0.05;
    /// How many earlier sweeps linger.
    pub const PAST: usize = 15;
    /// Where the picture sits in the 880 by 395 instrument area (ui/app.slint puts it
    /// there), and its size.
    #[cfg(test)]
    pub const AT: (usize, usize) = (56, 39);
    pub const SIZE: (usize, usize) = (768, 312);
    /// Each channel has a band of rows of the picture: its level line (y 118 and 272 of the
    /// instrument area) in the middle, 74 px of swing either way and room for the halo.
    const BAND: usize = 158;
    const TOPS: [usize; 2] = [0, 154];
    const SWING: f32 = 74.0;
    /// The first sample is at x = 60 of the instrument area and the last at 820.
    const LEFT: f32 = 4.0;
    const PITCH: f32 = 760.0 / (SWEEP - 1) as f32;
    /// Left is cyan, right amber.
    const COLOURS: [[f32; 3]; 2] = [[128.0, 239.0, 255.0], [255.0, 189.0, 100.0]];
    /// Half widths and strengths: the sweep now (1.7 px at 0.85), its halo (7 px at 0.09),
    /// and those before it (1.1 px at 0.155, less 0.16 in the exponent for each step past).
    const SHARP: (f32, f32) = (0.85, 0.85);
    const HALO: (f32, f32) = (3.5, 0.09);
    const THIN: (f32, f32) = (0.55, 0.155);
    const FADE: f32 = 0.16;
    /// Light is summed with 1.0 as 2^20 and shown in steps of 1/256, up to 2.55 (every colour full).
    const ONE: f32 = (1u32 << 20) as f32 / 255.0;
    const SHADES: usize = 654;

    pub fn new() -> Self {
        let shades = Self::COLOURS.map(|colour| (0..Self::SHADES).map(|light| colour.map(|part| (part * light as f32 / 256.0).round().min(255.0) as u8)).collect());
        Persistence { now: [None, None], past: Default::default(), owed: 0.0, level: 0, light: vec![0; Self::SIZE.0 * Self::BAND], shades }
    }

    /// `secs` more have passed: whether a new sweep is due. (After a long time away only one is.)
    pub fn due(&mut self, secs: f32) -> bool {
        self.owed += secs.max(0.0);
        if self.owed < Self::STEP {
            return false;
        }
        self.owed -= Self::STEP;
        if self.owed >= Self::STEP {
            self.owed = 0.0;
        }
        true
    }

    /// Take the next sweep of each channel (-1 to 1; `None` for the level line of no sound);
    /// the one before joins those fading. Whether the picture has changed: once every line
    /// on it is the level line there is nothing new to show.
    pub fn push(&mut self, sweeps: [Option<&[f32]>; 2]) -> bool {
        self.level = if sweeps.iter().all(|sweep| sweep.is_none()) { self.level + 1 } else { 0 };
        if self.level > Self::PAST + 1 {
            self.level = Self::PAST + 2;
            return false;
        }
        for (side, sweep) in sweeps.into_iter().enumerate() {
            let middle = Self::BAND as f32 / 2.0;
            let rows: Vec<f32> = match sweep {
                Some(sweep) => sweep.iter().take(SWEEP).map(|sample| middle - Self::SWING * sample.clamp(-1.0, 1.0)).collect(),
                None => vec![middle; SWEEP],
            };
            if let Some([_, _, thin]) = self.now[side].replace(Stroke::all(&rows, [Self::SHARP.0, Self::HALO.0, Self::THIN.0])) {
                self.past[side].push_front(thin);
                self.past[side].truncate(Self::PAST);
            }
        }
        true
    }

    /// How many earlier sweeps of a channel are still on the screen.
    #[cfg(test)]
    pub fn lingering(&self, side: usize) -> usize {
        self.past[side].len()
    }

    /// Nothing on the screen, as when the scope is first switched on.
    pub fn reset(&mut self) {
        self.now = [None, None];
        self.past = Default::default();
        (self.owed, self.level) = (0.0, 0);
    }

    /// Draw the picture into `out`: `SIZE` pixels of four bytes, light only.
    pub fn render(&mut self, out: &mut [u8]) {
        let width = Self::SIZE.0;
        out.fill(0);
        for side in 0..2 {
            self.light.fill(0);
            for (age, stroke) in self.past[side].iter().enumerate() {
                stroke.add(&mut self.light, (Self::ONE * Self::THIN.1 * (-Self::FADE * (age + 1) as f32).exp()) as u32);
            }
            if let Some([sharp, halo, _]) = &self.now[side] {
                sharp.add(&mut self.light, (Self::ONE * Self::SHARP.1) as u32);
                halo.add(&mut self.light, (Self::ONE * Self::HALO.1) as u32);
            }
            let shades = &self.shades[side];
            let out = &mut out[Self::TOPS[side] * width * 4..(Self::TOPS[side] + Self::BAND) * width * 4];
            for (pixel, light) in out.chunks_exact_mut(4).zip(&self.light) {
                if *light != 0 {
                    let shade = shades[((*light >> 12) as usize).min(Self::SHADES - 1)];
                    for part in 0..3 {
                        pixel[part] = pixel[part].saturating_add(shade[part]);
                    }
                }
            }
        }
    }
}

/// Liquid light: nineteen drops of three dyes drift about and run together where they meet,
/// each swelling with one of the frequency bands. Every drop adds to its dye's field,
/// strongest at its middle; where a field is over about 0.8 there is dye, shaded in rings,
/// with a bright line along its edge. The sum is done in a field 440 by 197 (the size all
/// its lengths are in) and drawn at `LIQUID_SIZE`, to be stretched over the instrument.
pub const LIQUID_SIZE: (usize, usize) = (440, 197);
/// The field's own size: what the drops' places and sizes are measured in.
const LIQUID_FIELD: (f32, f32) = (440.0, 197.0);
const LIQUID_DROPS: usize = 19;
/// How finely the shading is tabulated (see `Liquid::table`).
const LIQUID_STEPS: usize = 4096;

pub struct Liquid {
    width: usize,
    height: usize,
    /// Where each column and row of pixels is in the field.
    across: Vec<f32>,
    down: Vec<f32>,
    /// The darkening toward the edges, a part for the column and a part for the row.
    shade_across: Vec<f32>,
    shade_down: Vec<f32>,
    /// For a field strength f, by 1 / (1 + f) from 0 to 1: the dye's steady shade, the two
    /// parts of its turning rings (to be weighted by the cosine and sine of the time), and
    /// the bright line at its edge.
    table: Vec<[f32; 4]>,
    /// Working room: each drop's squared distance across for every column, each dye's field
    /// along the row in hand, and where in the table that puts each pixel.
    away: Vec<f32>,
    fields: [Vec<f32>; 3],
    places: [Vec<u16>; 3],
}

impl Liquid {
    pub fn new(width: usize, height: usize) -> Self {
        let across: Vec<f32> = (0..width).map(|x| x as f32 * LIQUID_FIELD.0 / width as f32).collect();
        let down: Vec<f32> = (0..height).map(|y| y as f32 * LIQUID_FIELD.1 / height as f32).collect();
        let table = (0..LIQUID_STEPS)
            .map(|step| {
                let share = step as f32 / (LIQUID_STEPS - 1) as f32;
                // share = 1 / (1 + f); at 0 the field is without limit.
                let field = if step == 0 { f32::MAX } else { 1.0 / share - 1.0 };
                let dye = ((field - 0.79) * 14.0).clamp(0.0, 1.0);
                let ring = 10.0 / (field + 0.2);
                [0.13 * (1.0 - share) + dye * (0.45 + 0.4 * share), dye * 0.18 * ring.cos(), dye * 0.18 * ring.sin(), 1.0 / (1.0 + 2400.0 * (field - 0.85) * (field - 0.85))]
            })
            .collect();
        Liquid {
            width,
            height,
            shade_across: across.iter().map(|x| -0.36 * ((x - 220.0) / 220.0).powi(2)).collect(),
            shade_down: down.iter().map(|y| 1.0 - 0.36 * ((y - 98.0) / 98.0).powi(2)).collect(),
            across,
            down,
            table,
            away: vec![0.0; LIQUID_DROPS * width],
            fields: std::array::from_fn(|_| vec![0.0; width]),
            places: std::array::from_fn(|_| vec![0; width]),
        }
    }

    /// The picture at `time` seconds with the bands at `bands` (0 to 1), into `out`: four
    /// bytes a pixel, none of it clear.
    pub fn render(&mut self, time: f32, bands: &[f32; BARS], out: &mut [u8]) {
        const BASE: [f32; 3] = [26.0, 7.0, 38.0];
        const DYES: [[f32; 3]; 3] = [[255.0, 79.0, 12.0], [236.0, 13.0, 99.0], [21.0, 184.0, 185.0]];
        const EDGE: [f32; 3] = [255.0, 185.0, 85.0];
        let width = self.width;
        // Where each drop is (x, y) and its size squared; five large, five middling, nine small.
        let drops: [[f32; 3]; LIQUID_DROPS] = std::array::from_fn(|drop| {
            let i = drop as f32;
            let radius = (if drop < 5 { 43.0 } else if drop < 10 { 29.0 } else { 12.0 }) * (1.0 + 0.3 * bands[drop % BARS].clamp(0.0, 1.0));
            [220.0 + 185.0 * (i * 3.84 + time * (0.16 + i * 0.018)).cos(), 100.0 + 90.0 * (i * 6.97 + time * 0.33).sin(), radius * radius]
        });
        for (drop, away) in drops.iter().zip(self.away.chunks_exact_mut(width)) {
            for (away, x) in away.iter_mut().zip(&self.across) {
                *away = (x - drop[0]) * (x - drop[0]);
            }
        }
        // Each dye's rings turn with the time, a little apart from the others'.
        let turns: [(f32, f32); 3] = std::array::from_fn(|dye| ((time + dye as f32).cos(), (time + dye as f32).sin()));
        let top = (LIQUID_STEPS - 1) as f32;
        for (y, line) in out.chunks_exact_mut(width * 4).take(self.height).enumerate() {
            for field in &mut self.fields {
                field.fill(0.0);
            }
            for (index, (drop, away)) in drops.iter().zip(self.away.chunks_exact(width)).enumerate() {
                let (below, size) = ((self.down[y] - drop[1]) * (self.down[y] - drop[1]) + 2.0, drop[2]);
                for (field, away) in self.fields[index % 3].iter_mut().zip(away) {
                    *field += size / (away + below);
                }
            }
            for (places, field) in self.places.iter_mut().zip(&self.fields) {
                for (place, field) in places.iter_mut().zip(field) {
                    *place = (top / (1.0 + field)) as u16;
                }
            }
            let shade_down = self.shade_down[y];
            for (x, pixel) in line.chunks_exact_mut(4).enumerate() {
                let shade = self.shade_across[x] + shade_down;
                let found = [self.table[self.places[0][x] as usize], self.table[self.places[1][x] as usize], self.table[self.places[2][x] as usize]];
                let ink: [f32; 3] = std::array::from_fn(|dye| found[dye][0] + found[dye][1] * turns[dye].0 - found[dye][2] * turns[dye].1);
                let edge = found[0][3] + found[1][3] + found[2][3];
                for part in 0..3 {
                    let lit = ink[0] * DYES[0][part] + ink[1] * DYES[1][part] + ink[2] * DYES[2][part] + edge * EDGE[part];
                    pixel[part] = (BASE[part] + shade * lit + 0.5) as u8;
                }
                pixel[3] = 255;
            }
        }
    }
}

/// The chart recorder's scale: a level (0 to 1 of full scale) in decibels, kept to the 36
/// the pens can travel.
pub fn chart_db(level: f32) -> f32 {
    (20.0 * level.max(1e-4).log10()).clamp(-36.0, 0.0)
}

/// Where the chart recorder's pens are fixed, and the column of the paper both nibs write on.
const PEN_MOUNTS: [(f32, f32); 2] = [(839.0, 117.0), (839.0, 277.0)];
pub const NIB_X: f32 = 674.0;
/// Each pen is two links this long, hinged at an elbow.
const PEN_LINK: f32 = 91.0;

/// How far down the instrument area a pen's nib is for a level in decibels: the left
/// (blue) pen writes from y 185 at -36 dB up to 49 at 0, the right (red) from 345 to 209.
pub fn nib_y(side: usize, db: f32) -> f32 {
    [49.0, 209.0][side] - 136.0 * db.clamp(-36.0, 0.0) / 36.0
}

/// One pen of the chart recorder: its nib's y, its elbow (x, y), and the directions of its
/// upper link (elbow to mount) and lower link (nib to elbow), radians clockwise from +x.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pen {
    pub nib: f32,
    pub elbow: (f32, f32),
    pub upper: f32,
    pub lower: f32,
}

/// The pen with its nib at `nib` down the nib column. The elbow is where two links of 91 px
/// from the nib and from the mount meet: of the two such places, the upper for the left pen
/// and the lower for the right.
pub fn pen(side: usize, nib: f32) -> Pen {
    let (mount_x, mount_y) = PEN_MOUNTS[side];
    let (dx, dy) = (mount_x - NIB_X, mount_y - nib);
    let sign = if side == 0 { -1.0 } else { 1.0 };
    let out = sign * (PEN_LINK * PEN_LINK / (dx * dx + dy * dy) - 0.25).max(0.0).sqrt();
    let elbow = (NIB_X + dx / 2.0 - dy * out, nib + dy / 2.0 + dx * out);
    Pen { nib, elbow, upper: (mount_y - elbow.1).atan2(mount_x - elbow.0), lower: (elbow.1 - nib).atan2(elbow.0 - NIB_X) }
}

/// The place in the song (seconds) as the tape deck and the chart keep it: a clock of
/// their own that runs evenly while the song plays and never runs back. The player's word
/// (`said`) comes a second or so early or late and in whole seconds, so it is only leaned
/// towards, by at most a twelfth of the speed; a difference of more than three seconds
/// means the song was moved through or begun again, and then the player is believed at
/// once. Gives the place, and whether it was such a move.
pub fn steady(held: f64, said: f64, passed: f64, playing: bool) -> (f64, bool) {
    let off = said - held - if playing { passed } else { 0.0 };
    if off.abs() > 3.0 {
        (said, true)
    } else if playing {
        (held + passed * (1.0 + (off * 0.2).clamp(-0.08, 0.08)), false)
    } else {
        (held, false)
    }
}

/// The chart recorder's paper and what is written on it. The paper is fed 40 px for each
/// second of playing, by the time that is counted out to it, and stands still otherwise;
/// each mark is both channels' levels (decibels) at the place on the paper that was under
/// the nibs. Only what is still in the window is kept.
#[derive(Default)]
pub struct Chart {
    fed: f64,
    marks: VecDeque<(f64, [f32; 2])>,
}

impl Chart {
    pub const SPEED: f64 = 40.0;
    /// From the nibs back to the roller the paper leaves by: 16 seconds' worth.
    pub const WINDOW: f64 = 639.0;

    /// `secs` more of playing have passed.
    pub fn feed(&mut self, secs: f64) {
        self.fed += Self::SPEED * secs.max(0.0);
    }

    /// How much paper has been fed since it was last cleared, in px.
    pub fn fed(&self) -> f64 {
        self.fed
    }

    /// Both pens write their levels where the paper is now. (With the paper standing still
    /// the last mark is written over, not added to.)
    pub fn mark(&mut self, levels: [f32; 2]) {
        match self.marks.front_mut() {
            Some((place, written)) if *place >= self.fed => *written = levels,
            _ => self.marks.push_front((self.fed, levels)),
        }
        // One mark past the edge is kept, so the line runs off the paper rather than stopping short.
        while self.marks.len() > 2 && self.fed - self.marks[self.marks.len() - 2].0 >= Self::WINDOW {
            self.marks.pop_back();
        }
    }

    /// What is written, newest first: how far back from the nibs (px) and both levels.
    pub fn marks(&self) -> impl ExactSizeIterator<Item = (f32, [f32; 2])> + '_ {
        self.marks.iter().map(|(place, levels)| ((self.fed - place) as f32, *levels))
    }

    /// The levels last written, if anything is.
    pub fn latest(&self) -> Option<[f32; 2]> {
        self.marks.front().map(|(_, levels)| *levels)
    }

    /// Fresh paper: what was written belongs to something else. Whether there was anything.
    pub fn clear(&mut self) -> bool {
        let had = !self.marks.is_empty() || self.fed != 0.0;
        self.marks.clear();
        self.fed = 0.0;
        had
    }
}

/// Root-mean-square level of each channel of interleaved 16-bit stereo samples.
pub fn rms(bytes: &[u8]) -> (f32, f32) {
    let (mut left, mut right, mut frames) = (0.0f64, 0.0f64, 0usize);
    for frame in bytes.chunks_exact(4) {
        let l = i16::from_le_bytes([frame[0], frame[1]]) as f64 / 32768.0;
        let r = i16::from_le_bytes([frame[2], frame[3]]) as f64 / 32768.0;
        left += l * l;
        right += r * r;
        frames += 1;
    }
    if frames == 0 {
        return (0.0, 0.0);
    }
    ((left / frames as f64).sqrt() as f32, (right / frames as f64).sqrt() as f32)
}

/// Where a needle should point for a level, 0 (at rest) to 1 (the end of the scale).
///
/// A VU meter's scale is even in voltage, and so is this: half the level is half
/// the sweep. The scale ends at +3 dB and 0 dB is 0.708 of the way along it. The
/// level the music is brought up to (`Levelling::AIM`) reads +1 dB, so the loudest
/// moments reach into the red and most of the music sits a little under 0.
pub fn needle(level: f32) -> f32 {
    const PLUS_ONE: f32 = 0.794;
    (level * PLUS_ONE / Levelling::AIM).clamp(0.0, 1.0)
}

/// In-place fast Fourier transform of `SPAN` points (a power of two).
fn transform(real: &mut [f32], imaginary: &mut [f32]) {
    let size = real.len();
    let mut swap = 0;
    for index in 1..size {
        let mut bit = size >> 1;
        while swap & bit != 0 {
            swap ^= bit;
            bit >>= 1;
        }
        swap |= bit;
        if index < swap {
            real.swap(index, swap);
            imaginary.swap(index, swap);
        }
    }
    let mut width = 2;
    while width <= size {
        let turn = -2.0 * std::f32::consts::PI / width as f32;
        for start in (0..size).step_by(width) {
            for step in 0..width / 2 {
                let (sin, cos) = (turn * step as f32).sin_cos();
                let (a, b) = (start + step, start + step + width / 2);
                let (re, im) = (real[b] * cos - imaginary[b] * sin, real[b] * sin + imaginary[b] * cos);
                real[b] = real[a] - re;
                imaginary[b] = imaginary[a] - im;
                real[a] += re;
                imaginary[a] += im;
            }
        }
        width *= 2;
    }
}

/// How strong each band of frequencies is in `SPAN` samples (-1 to 1), bass first, 0 to 1.
pub fn spectrum(samples: &[f32]) -> [f32; BARS] {
    let mut real: Vec<f32> = samples
        .iter()
        .take(SPAN)
        .enumerate()
        // Fade the ends in and out, so the cut-off edges are not heard as frequencies.
        .map(|(index, sample)| sample * (0.5 - 0.5 * (2.0 * std::f32::consts::PI * index as f32 / SPAN as f32).cos()))
        .collect();
    real.resize(SPAN, 0.0);
    let mut imaginary = vec![0.0; SPAN];
    transform(&mut real, &mut imaginary);
    let edge = |bar: usize| LOWEST_HZ * (HIGHEST_HZ / LOWEST_HZ).powf(bar as f32 / BARS as f32) * SPAN as f32 / RATE as f32;
    let mut bars = [0.0; BARS];
    for (bar, value) in bars.iter_mut().enumerate() {
        let from = edge(bar).floor() as usize;
        let to = (edge(bar + 1).ceil() as usize).max(from + 1).min(SPAN / 2);
        let peak = (from..to).map(|bin| real[bin].hypot(imaginary[bin])).fold(0.0f32, f32::max) / (SPAN as f32 / 4.0);
        // Music has far less treble than bass: lift each bar a little more than the one before,
        // then show 54 dB of range.
        let decibels = 20.0 * peak.max(1e-6).log10() + 1.2 * bar as f32;
        *value = ((decibels + 60.0) / 54.0).clamp(0.0, 1.0);
    }
    bars
}

/// One of the sound server's tools, told where the server is. A program started as a
/// system service is not told, so the usual place for this user's server is given.
pub(crate) fn tool(name: &str) -> Command {
    let mut command = Command::new(name);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() && std::env::var_os("PULSE_SERVER").is_none() {
        use std::os::unix::fs::MetadataExt;
        if let Ok(me) = std::fs::metadata("/proc/self") {
            command.env("PULSE_SERVER", format!("unix:/run/user/{}/pulse/native", me.uid()));
        }
    }
    command
}

/// Whether anything is playing through the sound server right now.
/// How long the recorder is kept listening after the last sound stream has gone.
const LINGER: Duration = Duration::from_secs(20);

fn something_playing() -> bool {
    tool("pactl")
        .args(["list", "short", "sink-inputs"])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|found| found.status.success() && found.stdout.iter().any(|byte| !byte.is_ascii_whitespace()))
}

fn listen() -> Option<Child> {
    tool("parec")
        .args(["--raw", "--format=s16le", "--channels=2", "--latency-msec=40", "--client-name=faceplate-meters"])
        .arg(format!("--rate={RATE}"))
        .arg("--device=@DEFAULT_MONITOR@")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Which way the sound goes out just now, by the server's name for it.
fn output() -> Option<String> {
    let found = tool("pactl").arg("get-default-sink").stderr(Stdio::null()).output().ok().filter(|found| found.status.success())?;
    Some(String::from_utf8_lossy(&found.stdout).trim().to_string()).filter(|name| !name.is_empty())
}

/// Measure the sound while `wanted` is set, until the program ends. The paired samples
/// for the scopes are only kept while `scope_wanted` says how many of a block's latest
/// frames to keep (`PAIRS` for the stereo scope, `SWEEP_PAIRS` for the persistence scope).
pub fn worker(shared: Shared, scope: SharedScope, wanted: Arc<AtomicBool>, scope_wanted: Arc<AtomicUsize>) {
    // For looking at the meters and bars where there is no sound server: made-up levels.
    if std::env::var_os("FACEPLATE_VU_DEMO").is_some() {
        let started = Instant::now();
        loop {
            let t = started.elapsed().as_secs_f32();
            let mut level = Level { left: 0.2 + 0.1 * (t * 5.0).sin(), right: 0.2 + 0.1 * (t * 4.0).cos(), heard: Some(Instant::now()), arrived: Some(Instant::now()), ..Level::default() };
            // For the chart recorder: about -16 dB, wandering a few decibels either way.
            level.raw = std::array::from_fn(|side| {
                let i = side as f32;
                10f32.powf((-16.0 + 7.0 * (t * 3.0 + i * 1.6).sin() + 4.0 * (t * 7.0 - i).cos() + 2.0 * (t * 17.0 + i).sin() + 1.4 * (t * 29.0 + i).sin()) / 20.0)
            });
            for (bar, value) in level.bars.iter_mut().enumerate() {
                *value = (0.75 - 0.03 * bar as f32 + 0.25 * (t * 3.0 + bar as f32 * 0.9).sin()).clamp(0.0, 1.0);
            }
            *shared.lock().unwrap() = level;
            // Demonstration only: a made-up stereo wave for the scope, never mixed with real sound.
            let keep = scope_wanted.load(Ordering::Relaxed);
            if keep > 0 {
                let mut scope = scope.lock().unwrap();
                scope.pairs = demo_pairs(t, keep);
                scope.taken = Some(Instant::now());
                scope.block += 1;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
    let mut listening: Option<Child> = None;
    let mut going_to: Option<String> = None;
    let mut quiet: Option<Instant> = None;
    loop {
        let playing = wanted.load(Ordering::Relaxed) && something_playing();
        match (&mut listening, playing) {
            (None, true) => {
                listening = listen();
                going_to = output();
                if let Some(sound) = listening.as_mut().and_then(|child| child.stdout.take()) {
                    shared.lock().unwrap().session += 1;
                    let (shared, scope, scope_wanted) = (shared.clone(), scope.clone(), scope_wanted.clone());
                    thread::spawn(move || measure(sound, shared, scope, scope_wanted));
                }
            }
            // Nothing plays: between two songs that is a moment, and the recorder is kept so
            // that what the waterfall and the chart hold carries on into the next song. It
            // is only stopped when the quiet has lasted (or it is not wanted at all).
            (Some(child), false) => {
                let since = *quiet.get_or_insert_with(Instant::now);
                if !wanted.load(Ordering::Relaxed) || since.elapsed() >= LINGER {
                    let _ = child.kill();
                    let _ = child.wait();
                    listening = None;
                    quiet = None;
                }
            }
            // The recorder stopped by itself: start it again next time round.
            (Some(child), true) => {
                quiet = None;
                if child.try_wait().is_ok_and(|ended| ended.is_some()) {
                    listening = None;
                } else if let Some(now) = output().filter(|now| going_to.as_ref() != Some(now)) {
                    // The sound goes out another way now: what was heard so far is of the old one.
                    going_to = Some(now);
                    shared.lock().unwrap().session += 1;
                }
            }
            (None, false) => {}
        }
        thread::sleep(LOOK_EVERY);
    }
}

/// The sound is measured after Plexamp's volume control, so turned down it would
/// hardly move the needles. `Levelling` follows the loudest the music has been
/// lately and gives the gain that brings that up to a good reading, the way an
/// amplifier's meters read the music rather than the volume knob.
struct Levelling {
    loudest: f32,
}

impl Levelling {
    /// The loudest recent level reads as this much of full scale.
    const AIM: f32 = 0.4;
    /// The loudest level is let go slowly: by half in about half a minute.
    const KEEP: f32 = 0.999;
    /// Never amplify the faintest sounds without limit.
    const FLOOR: f32 = 0.004;

    fn gain(&mut self, level: f32) -> f32 {
        self.loudest = (self.loudest * Self::KEEP).max(level).max(Self::FLOOR);
        Self::AIM / self.loudest
    }
}

/// Read the recorder's sound until it ends, keeping the latest level.
fn measure(mut sound: impl Read, shared: Shared, scope: SharedScope, scope_wanted: Arc<AtomicUsize>) {
    let mut block = [0u8; FRAMES * 4];
    let mut levelling = Levelling { loudest: 0.0 };
    while sound.read_exact(&mut block).is_ok() {
        let (heard_left, heard_right) = rms(&block);
        let gain = levelling.gain(heard_left.max(heard_right));
        let (left, right) = (heard_left * gain, heard_right * gain);
        // The two channels together, the latest stretch of them.
        let mixed: Vec<f32> = block[(FRAMES - SPAN) * 4..]
            .chunks_exact(4)
            .map(|frame| gain * (i16::from_le_bytes([frame[0], frame[1]]) as f32 + i16::from_le_bytes([frame[2], frame[3]]) as f32) / 65536.0)
            .collect();
        let bars = spectrum(&mixed);
        // For the scope, the two channels as they are, side by side, with the same one gain.
        let keep = scope_wanted.load(Ordering::Relaxed);
        if keep > 0 {
            let pairs = paired(&block, gain, keep);
            let mut scope = scope.lock().unwrap();
            scope.pairs = pairs;
            scope.taken = Some(Instant::now());
            scope.block += 1;
        }
        let mut level = shared.lock().unwrap();
        level.arrived = Some(Instant::now());
        level.left = left;
        level.right = right;
        level.raw = [heard_left, heard_right];
        level.bars = bars;
        // Silence is not "heard": with none for a while the meters go back to the stored curve.
        if heard_left.max(heard_right) > 0.0005 {
            level.heard = Some(Instant::now());
        }
    }
}

/// A made-up stereo wave for looking at the scope where there is no sound server:
/// a slow wave with harmonics that drift, different in the middle and at the sides.
fn demo_pairs(t: f32, count: usize) -> Vec<[f32; 2]> {
    (0..count)
        .map(|index| {
            let p = index as f32 * 0.024 + t * 7.3;
            let middle = 94.0 * p.sin() + 35.0 * (3.0 * p + t).sin() + 14.0 * (8.0 * p + 2.0 * t).sin();
            let side = 52.0 * (2.0 * p + 0.8 * t).cos() + 26.0 * (5.0 * p + 1.4 * t).sin() + 11.0 * (11.0 * p + t).cos();
            [(middle + side) / 137.5, (middle - side) / 137.5]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(left: i16, right: i16, frames: usize) -> Vec<u8> {
        (0..frames).flat_map(|i| {
            // A square wave: the level is the amplitude itself.
            let sign = if i % 2 == 0 { 1 } else { -1 };
            [(left * sign).to_le_bytes(), (right * sign).to_le_bytes()].concat()
        }).collect()
    }

    #[test]
    fn each_channel_is_measured_on_its_own() {
        let (left, right) = rms(&stereo(16384, 0, 320));
        assert!((left - 0.5).abs() < 0.001 && right == 0.0);
        assert_eq!(rms(&[]), (0.0, 0.0));
    }

    #[test]
    fn the_scope_gets_both_channels_of_the_latest_frames_with_one_gain() {
        let mut bytes = stereo(8192, -4096, 6);
        bytes.extend(stereo(16384, 8192, 2));
        // Only the last two frames are kept; a trailing half frame is ignored.
        bytes.extend([1, 2]);
        assert_eq!(paired(&bytes, 2.0, 2), vec![[1.0, 0.5], [-1.0, -0.5]]);
        // Fewer frames than asked for: all of them.
        assert_eq!(paired(&stereo(16384, 16384, 3), 1.0, PAIRS).len(), 3);
        assert!(paired(&[], 1.0, PAIRS).is_empty());
    }

    #[test]
    fn a_side_trace_starts_where_the_wave_climbs_through_zero() {
        let wave = |phase: f32| -> Vec<f32> { (0..PAIRS).map(|i| 0.5 * (2.0 * std::f32::consts::PI * i as f32 / 100.0 + phase).sin()).collect() };
        // Wherever the wave happens to be in the block, the window starts at the same point of it.
        for phase in [0.0, 1.0, 2.5, 4.0] {
            let samples = wave(phase);
            let start = locked(&samples, TRACE, 0.02).unwrap();
            assert!(start <= PAIRS - TRACE && start > PAIRS - TRACE - 100, "{start}");
            assert!(samples[start - 1] < 0.0 && samples[start] >= 0.0 && samples[start] < 0.04, "{phase}");
        }
        // Noise about zero is no crossing, nor is silence or a wave that only falls: the latest window.
        let hiss: Vec<f32> = (0..PAIRS).map(|i| if i % 2 == 0 { 0.01 } else { -0.01 }).collect();
        assert_eq!(locked(&hiss, TRACE, 0.02), Some(PAIRS - TRACE));
        assert_eq!(locked(&vec![0.0; PAIRS], TRACE, 0.02), Some(PAIRS - TRACE));
        let falling: Vec<f32> = (0..PAIRS).map(|i| 0.5 - i as f32 / PAIRS as f32).collect();
        assert_eq!(locked(&falling, TRACE, 0.02), Some(PAIRS - TRACE));
        // A crossing too late to leave a whole window is passed over for an earlier one.
        let mut late = vec![0.3; PAIRS];
        (late[99], late[100], late[899], late[900]) = (-0.3, 0.3, -0.3, 0.3);
        assert_eq!(locked(&late, TRACE, 0.02), Some(100));
        // Too few samples for a window at all.
        assert_eq!(locked(&[0.0; 10], TRACE, 0.02), None);
        assert_eq!(locked(&vec![0.0; TRACE], TRACE, 0.02), Some(0));
    }

    #[test]
    fn the_waterfall_keeps_five_seconds_on_its_own_clock_and_drains_when_quiet() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let row = |value: f32| Some([value; BARS]);
        let newest = |falls: &Waterfall| falls.rows().map(|row| row[0]).collect::<Vec<f32>>();
        let mut falls = Waterfall::default();
        // Nothing heard, nothing kept.
        assert!(!falls.tick(at(0), None) && falls.rows().len() == 0);
        // A row every 100 ms, however often it is asked.
        assert!(!falls.tick(at(40), row(0.1)));
        assert!(falls.tick(at(100), row(0.2)));
        assert!(!falls.tick(at(140), row(0.3)) && !falls.tick(at(180), row(0.4)));
        assert!(falls.tick(at(220), row(0.5)));
        assert!(falls.tick(at(300), row(0.6)));
        assert_eq!(newest(&falls), [0.6, 0.5, 0.2]);
        // Slots that went by unfilled are flat rows, not the old sound again.
        assert!(falls.tick(at(650), row(0.7)));
        assert_eq!(newest(&falls), [0.7, 0.0, 0.0, 0.6, 0.5, 0.2]);
        // Never more than five seconds and now, newest first.
        for tick in 0..100 {
            falls.tick(at(700 + tick * 100), row(0.8));
        }
        assert_eq!(falls.rows().len(), Waterfall::ROWS);
        assert!(falls.rows().all(|row| row[0] == 0.8));
        // Paused: flat rows push the sound out over five seconds, and it resumes from what remains.
        for tick in 0..20 {
            assert!(falls.tick(at(10_700 + tick * 100), None));
        }
        assert_eq!(falls.rows().filter(|row| row[0] > 0.0).count(), Waterfall::ROWS - 20);
        assert!(falls.tick(at(12_700), row(0.9)));
        assert_eq!(falls.rows().next().unwrap()[0], 0.9);
        assert_eq!(falls.rows().len(), Waterfall::ROWS);
        // Left quiet, it empties altogether and then has nothing more to say.
        for tick in 0..Waterfall::ROWS as u64 {
            assert!(falls.tick(at(12_800 + tick * 100), None), "{tick}");
        }
        assert!(falls.rows().all(|row| row[0] == 0.0));
        assert!(falls.tick(at(17_900), None) && falls.rows().len() == 0);
        assert!(!falls.tick(at(18_000), None) && !falls.tick(at(30_000), None));
        // Away for longer than it remembers: only flat rows and the new one are left.
        falls.tick(at(30_100), row(0.5));
        falls.tick(at(30_200), row(0.5));
        assert!(falls.tick(at(40_000), row(0.4)));
        assert_eq!(falls.rows().filter(|row| row[0] > 0.0).count(), 1);
        assert!(falls.tick(at(40_100), row(0.4)) && !falls.tick(at(40_150), row(0.4)));
        // Cleared (another output, the recorder started again): empty at once.
        assert!(falls.clear() && falls.rows().len() == 0 && !falls.clear());
    }

    #[test]
    fn the_magic_eye_is_open_at_rest_and_nearly_shut_at_full() {
        assert!((eye_half_gap(0.0) - 2.6).abs() < 1e-6);
        assert!((eye_half_gap(1.0) - 0.075).abs() < 1e-6);
        assert!((eye_half_gap(0.5) - 1.3375).abs() < 1e-6);
        // Never past either end, and never closed altogether.
        assert_eq!(eye_half_gap(-3.0), eye_half_gap(0.0));
        assert_eq!(eye_half_gap(7.0), eye_half_gap(1.0));
        assert!(eye_half_gap(1.0) > 0.0);
    }

    #[test]
    fn a_peak_mark_hangs_for_half_a_second_then_falls() {
        let (mut peak, mut hang) = (0.0f32, 0.0f32);
        hung(&mut peak, &mut hang, 0.8, 0.04, 0.625);
        assert_eq!((peak, hang), (0.8, PEAK_HANG));
        // The level drops away: for half a second the mark stays.
        for _ in 0..12 {
            hung(&mut peak, &mut hang, 0.1, 0.04, 0.625);
            assert_eq!(peak, 0.8);
        }
        // Then it falls, at the given rate, and stops on the level.
        for _ in 0..3 {
            hung(&mut peak, &mut hang, 0.1, 0.04, 0.625);
        }
        assert!(peak < 0.8 && peak > 0.7, "{peak}");
        for _ in 0..40 {
            hung(&mut peak, &mut hang, 0.1, 0.04, 0.625);
        }
        assert_eq!(peak, 0.1);
        // A louder level takes it straight up again.
        hung(&mut peak, &mut hang, 0.5, 0.04, 0.625);
        assert_eq!(peak, 0.5);
    }

    #[test]
    fn the_dot_matrix_spreads_sixteen_bands_over_sixty_four_columns() {
        let mut bands = [0.0; BARS];
        assert!((0..COLUMNS).all(|column| matrix_cells(&bands, column) == 0));
        // Full, or anything over 1/1.12 of full, lights the whole column; never more.
        assert!((0..COLUMNS).all(|column| matrix_cells(&[1.0; BARS], column) == CELLS));
        assert!((0..COLUMNS).all(|column| matrix_cells(&[0.9; BARS], column) == CELLS));
        assert!((0..COLUMNS).all(|column| matrix_cells(&[5.0; BARS], column) == CELLS));
        // 32 x 1.12 x 0.5 = 17.92: eighteen cells.
        assert_eq!(matrix_cells(&[0.5; BARS], 20), 18);
        // One band alone: full strength two columns in a row at its place, two columns of
        // ramp either side, and nothing beyond.
        bands[3] = 0.5;
        let lit: Vec<usize> = (0..COLUMNS).map(|column| matrix_cells(&bands, column)).collect();
        // Band 3 sits at column 13.5; columns 13 and 14 are its own, 12 and 15 mostly its.
        assert_eq!(&lit[9..19], &[0, 0, 4, 13, 18, 18, 13, 4, 0, 0]);
        assert!(lit[..9].iter().chain(&lit[19..]).all(|cells| *cells == 0));
        // The ends hold the first and last band flat.
        bands = [0.0; BARS];
        (bands[0], bands[15]) = (0.25, 0.75);
        assert_eq!((matrix_cells(&bands, 0), matrix_cells(&bands, 1)), (9, 9));
        assert_eq!((matrix_cells(&bands, 62), matrix_cells(&bands, 63)), (27, 27));
    }

    #[test]
    fn the_pointers_are_damped_in_fifty_millisecond_steps_whatever_the_frame_rate() {
        // The first steps by hand: v = 0.54 v + 0.24 (band - x), x += v.
        let bands = [1.0; BARS];
        let mut pointers = Pointers::default();
        assert_eq!(pointers.shown(), [0.0; BARS]);
        // What is shown glides from the place before the last step to the place after it.
        pointers.advance(0.06, &bands);
        assert!((pointers.shown()[0] - 0.24 * 0.2).abs() < 1e-4, "{}", pointers.shown()[0]);
        pointers.advance(0.05, &bands);
        let second = 0.24 + 0.54 * 0.24 + 0.24 * (1.0 - 0.24);
        assert!((pointers.shown()[0] - (0.24 + (second - 0.24) * 0.2)).abs() < 1e-4);
        // A frame that makes no whole step only glides further; one that makes two takes both.
        pointers.advance(0.02, &bands);
        assert!((pointers.shown()[0] - (0.24 + (second - 0.24) * 0.6)).abs() < 1e-4);
        pointers.advance(0.1, &bands);
        let third = second + 0.54 * (second - 0.24) + 0.24 * (1.0 - second);
        let fourth = (third + 0.54 * (third - second) + 0.24 * (1.0 - third)).min(1.0);
        assert!((pointers.shown()[0] - (third + (fourth - third) * 0.6)).abs() < 1e-4);
        // The same two seconds in 40 ms frames, 16 ms frames and one long stall end in the same place.
        let run = |frame: f32, frames: usize| {
            let mut pointers = Pointers::default();
            let mut bands = [0.0; BARS];
            bands[5] = 0.6;
            for _ in 0..frames {
                pointers.advance(frame, &bands);
            }
            pointers.shown()
        };
        let (slow, fast) = (run(0.04, 50), run(0.016, 125));
        assert!((slow[5] - 0.6).abs() < 0.01 && (fast[5] - slow[5]).abs() < 0.01, "{} {}", slow[5], fast[5]);
        assert!(slow.iter().enumerate().all(|(bar, place)| bar == 5 || *place == 0.0));
        // It overshoots a little on the way, as a sprung pointer does, and never leaves its scale.
        let mut pointers = Pointers::default();
        let mut highest = 0.0f32;
        for _ in 0..60 {
            pointers.advance(0.05, &[0.6; BARS]);
            highest = highest.max(pointers.shown()[0]);
        }
        assert!(highest > 0.6 && highest < 0.75, "{highest}");
        for _ in 0..60 {
            pointers.advance(0.05, &[4.0; BARS]);
            assert!(pointers.shown()[0] <= 1.0);
        }
        // With the sound gone it comes back to the foot; a reset puts it there at once.
        for _ in 0..80 {
            pointers.advance(0.05, &[0.0; BARS]);
        }
        assert!(pointers.shown()[0] < 0.001);
        pointers.advance(0.05, &bands);
        pointers.reset();
        assert_eq!(pointers.shown(), [0.0; BARS]);
    }

    #[test]
    fn the_reels_share_the_tape_by_area_and_turn_at_the_tapes_speed() {
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        // A full pack on the left and a bare hub on the right to begin with; the other way at the end.
        let [left, right] = reels(0.0, 254.0);
        assert!(near(left.radius, 126.0) && near(right.radius, 49.0) && left.turn == 0.0 && right.turn == 0.0);
        let [left, right] = reels(254.0, 254.0);
        assert!(near(left.radius, 49.0) && near(right.radius, 126.0));
        // Halfway the packs are equal, and all the way the tape on the two is the same in all.
        let [left, right] = reels(127.0, 254.0);
        assert!(near(left.radius, right.radius) && near(left.radius, 95.598));
        for position in [0.0, 30.0, 111.0, 226.0, 254.0] {
            let [left, right] = reels(position, 254.0);
            assert!((left.radius.powi(2) + right.radius.powi(2) - (126f32.powi(2) + 49f32.powi(2))).abs() < 1.0);
            // Each reel turns anticlockwise at 115 px a second of tape: 115 / radius radians a second.
            let [later_left, later_right] = reels(position + 0.01, 254.0);
            if position < 254.0 {
                let turned = |before: f32, after: f32| (after - before + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
                assert!((turned(left.turn, later_left.turn) + 1.15 / left.radius).abs() < 2e-4, "{position}");
                assert!((turned(right.turn, later_right.turn) + 1.15 / right.radius).abs() < 2e-4, "{position}");
            }
            assert!((0.0..std::f32::consts::TAU + 1e-4).contains(&left.turn) && (0.0..std::f32::consts::TAU + 1e-4).contains(&right.turn));
        }
        // The supply reel is quickest when it is nearly empty: 115 / 49 radians a second.
        assert!(near(115.0 / 49.0, 2.3469) && near(115.0 / 126.0, 0.9127));
        // Before the start and past the end it stays put.
        assert_eq!(reels(-5.0, 254.0), reels(0.0, 254.0));
        assert_eq!(reels(900.0, 254.0), reels(254.0, 254.0));
        assert_eq!(reels(f64::NAN, 254.0), reels(0.0, 254.0));
        // The length not known: equal packs, turning together at the speed that goes with them.
        for duration in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let [left, right] = reels(10.0, duration);
            assert!(near(left.radius, 95.598) && near(right.radius, 95.598), "{duration}");
            assert!(near(left.turn, (-1150.0f32 / 95.598).rem_euclid(std::f32::consts::TAU)) && left.turn == right.turn);
            assert!(left.span.iter().chain(&right.span).all(|part| part.is_finite()));
        }
        assert_eq!(reels(0.0, 0.0)[0].turn, 0.0);
    }

    #[test]
    fn the_tape_runs_from_each_pack_to_its_guide_touching_both() {
        for (radius, length) in [(126.0f32, 185.0f32), (49.0, 211.5987), (95.6, 199.5)] {
            let [left, right] = [tape_span(0, radius), tape_span(1, radius)];
            assert!((left[2] - length).abs() < 0.05 && (right[2] - length).abs() < 0.05, "{radius}: {}", left[2]);
            for (side, span) in [left, right].iter().enumerate() {
                let [x, y, length, angle] = *span;
                let (end_x, end_y) = (x + length * angle.cos(), y + length * angle.sin());
                // It leaves the pack at its rim and meets the guide roller at its own, square to both.
                let (centre, guide) = (REEL_CENTRES[side], TAPE_GUIDES[side]);
                assert!(((x - centre.0).hypot(y - centre.1) - radius).abs() < 0.01);
                assert!(((end_x - guide.0).hypot(end_y - guide.1) - TAPE_GUIDE_RADIUS).abs() < 0.01);
                assert!(((x - centre.0) * angle.cos() + (y - centre.1) * angle.sin()).abs() < 0.01);
            }
            // The two sides are each other's mirror about x = 440.
            assert!((left[0] + right[0] - 880.0).abs() < 0.01 && (left[1] - right[1]).abs() < 0.01);
            assert!((left[3] + right[3] - std::f32::consts::PI).abs() < 1e-4);
        }
    }

    #[test]
    fn the_counter_reads_minutes_and_seconds() {
        assert_eq!(counter(0.0), [0, 0, 0, 0]);
        assert_eq!(counter(226.9), [0, 3, 4, 6]);
        assert_eq!(counter(3599.0), [5, 9, 5, 9]);
        // A hundred minutes goes round to nothing again.
        assert_eq!(counter(6000.0), [0, 0, 0, 0]);
        assert_eq!(counter(-3.0), [0, 0, 0, 0]);
        assert_eq!(counter(f64::NAN), [0, 0, 0, 0]);
    }

    #[test]
    fn a_sweep_starts_at_a_rising_edge_and_stays_on_the_screen() {
        // 896 samples at 32 kHz across twenty divisions: 1.4 ms to each.
        assert!((SWEEP_DIVISION_MS - 1.4).abs() < 1e-5);
        let wave = |phase: f32| -> Vec<[f32; 2]> {
            (0..SWEEP_PAIRS).map(|i| [0.5 * (std::f32::consts::TAU * i as f32 / 100.0 + phase).sin(), 3.0 * (std::f32::consts::TAU * i as f32 / 70.0).cos()]).collect()
        };
        let first = sweep(&wave(0.3), 0, 1.0, 0.02).unwrap();
        // Wherever the wave is in the block the sweep looks the same.
        for phase in [1.0, 2.5, 4.0] {
            let again = sweep(&wave(phase), 0, 1.0, 0.02).unwrap();
            assert_eq!(again.len(), SWEEP);
            assert!(again[0] >= 0.0 && again[0] < 0.04);
            assert!(first.iter().zip(&again).all(|(a, b)| (a - b).abs() < 0.04));
        }
        // Each channel starts at its own edge; what is over full scale is held to it; the trim scales it.
        let loud = sweep(&wave(0.0), 1, 1.0, 0.02).unwrap();
        assert!(loud.iter().all(|sample| sample.abs() <= 1.0) && loud.iter().any(|sample| *sample == 1.0));
        assert!(sweep(&wave(0.0), 0, 0.5, 0.02).unwrap().iter().all(|sample| sample.abs() <= 0.25));
        // Too few samples to fill the screen (the stereo scope's shorter stretch, or none): no sweep.
        assert!(sweep(&wave(0.0)[..SWEEP - 1], 0, 1.0, 0.02).is_none());
        assert!(sweep(&[], 0, 1.0, 0.02).is_none());
        assert_eq!(sweep(&wave(0.0)[..SWEEP], 0, 1.0, 0.02).unwrap().len(), SWEEP);
    }

    #[test]
    fn the_persistence_scope_keeps_fifteen_sweeps_behind_the_one_now() {
        let mut scope = Persistence::new();
        // A sweep falls due every 50 ms however often it is asked, and only one after a long time away.
        assert!(!scope.due(0.04) && scope.due(0.04) && !scope.due(0.0) && scope.due(0.04) && scope.due(0.04) && !scope.due(0.03));
        assert!(scope.due(3.0) && !scope.due(0.0) && !scope.due(0.04) && scope.due(0.04));
        let wave: Vec<f32> = (0..SWEEP).map(|i| 0.6 * (i as f32 / 30.0).sin()).collect();
        assert_eq!((scope.lingering(0), scope.lingering(1)), (0, 0));
        for pushed in 0..40 {
            assert!(scope.push([Some(&wave), None]));
            assert_eq!(scope.lingering(0), pushed.min(Persistence::PAST));
            assert_eq!(scope.lingering(1), pushed.min(Persistence::PAST));
        }
        let size = Persistence::SIZE.0 * Persistence::SIZE.1;
        let mut picture = vec![9u8; size * 4];
        scope.render(&mut picture);
        // Light only, to be added to what is behind it.
        assert!(picture.chunks_exact(4).all(|pixel| pixel[3] == 0));
        let at = |picture: &[u8], x: usize, y: usize| -> [u8; 3] { std::array::from_fn(|part| picture[(y * Persistence::SIZE.0 + x) * 4 + part]) };
        // The right channel's level line: sixteen of them one on another, amber and full.
        let level = 272 - Persistence::AT.1;
        // (The line lies between two rows of pixels and lights both alike.)
        let line = at(&picture, 300, level);
        assert!(line[0] == 255 && line[1] > 200 && line[2] > 100 && line[2] < line[1], "{line:?}");
        assert_eq!(at(&picture, 300, level - 1), line);
        assert_eq!(at(&picture, 300, level - 30), [0, 0, 0]);
        // Left of the first sample and right of the last (x 60 and 820 of the instrument
        // area) there is only the rounded end of the halo.
        assert!(at(&picture, 0, level)[0] < 16 && at(&picture, Persistence::SIZE.0 - 1, level)[0] < 16);
        assert!(at(&picture, 3, level)[0] > 16 && at(&picture, Persistence::SIZE.0 - 5, level)[0] == 255);
        // The left channel's wave is cyan, where the wave is: it starts on its level line, y 118.
        let start = at(&picture, 4, 118 - Persistence::AT.1 - 1);
        assert!(start[2] == 255 && start[0] >= 128 && start[0] <= start[1], "{start:?}");
        assert_eq!(at(&picture, 300, 118 - Persistence::AT.1 + 70), [0, 0, 0]);
        // With no sound the waves fade out behind level lines; once all are level nothing changes.
        for _ in 0..=Persistence::PAST {
            assert!(scope.push([None, None]));
        }
        assert!(!scope.push([None, None]) && !scope.push([None, None]));
        scope.render(&mut picture);
        assert_eq!(at(&picture, 5, 118 - Persistence::AT.1 - 20), [0, 0, 0]);
        let line = at(&picture, 300, 118 - Persistence::AT.1);
        assert!(line[0] > 128 && line[1] == 255 && line[2] == 255, "{line:?}");
        // Sound again is shown at once; a reset leaves a dark screen.
        assert!(scope.push([Some(&wave), Some(&wave)]));
        scope.reset();
        assert_eq!((scope.lingering(0), scope.lingering(1)), (0, 0));
        scope.render(&mut picture);
        assert!(picture.iter().all(|byte| *byte == 0));
        // One sweep alone: a bright core and a halo that fades to nothing 4 px away.
        assert!(scope.push([None, None]));
        scope.render(&mut picture);
        let core = at(&picture, 300, level);
        assert!(core[0] > 200 && core[0] < 255 && core[2] > 60, "{core:?}");
        let halo = at(&picture, 300, level + 2);
        assert!(halo[0] > 10 && halo[0] < 40, "{halo:?}");
        assert_eq!(at(&picture, 300, level + 5), [0, 0, 0]);
    }

    /// The study's sum for one pixel of the liquid light, done the long way.
    fn liquid_pixel(x: f32, y: f32, time: f32, bands: &[f32; BARS]) -> [f32; 3] {
        let mut fields = [0.0f32; 3];
        for drop in 0..19 {
            let i = drop as f32;
            let radius = (if drop < 5 { 43.0 } else if drop < 10 { 29.0 } else { 12.0 }) * (1.0 + bands[drop % 16] * 0.3);
            let (a, b) = (x - (220.0 + 185.0 * (i * 3.84 + time * (0.16 + i * 0.018)).cos()), y - (100.0 + 90.0 * (i * 6.97 + time * 0.33).sin()));
            fields[drop % 3] += radius * radius / (a * a + b * b + 2.0);
        }
        let shade = 1.0 - 0.36 * (((x - 220.0) / 220.0).powi(2) + ((y - 98.0) / 98.0).powi(2));
        let dyes = [[255.0, 79.0, 12.0], [236.0, 13.0, 99.0], [21.0, 184.0, 185.0]];
        let mut colour = [26.0, 7.0, 38.0];
        for dye in 0..3 {
            let field = fields[dye];
            let edge = 1.0 / (1.0 + 2400.0 * (field - 0.85) * (field - 0.85));
            let ink = 0.13 * field / (1.0 + field) + ((field - 0.79) * 14.0).clamp(0.0, 1.0) * (0.45 + 0.4 / (1.0 + field) + 0.18 * (10.0 / (field + 0.2) + time + dye as f32).cos());
            for part in 0..3 {
                colour[part] += shade * (ink * dyes[dye][part] + edge * [255.0, 185.0, 85.0][part]);
            }
        }
        colour.map(|part: f32| part.min(255.0))
    }

    #[test]
    fn the_liquid_light_is_the_studys_field() {
        let bands: [f32; BARS] = std::array::from_fn(|band| 0.5 + 0.4 * (band as f32).sin());
        let mut liquid = Liquid::new(LIQUID_SIZE.0, LIQUID_SIZE.1);
        let mut picture = vec![0u8; LIQUID_SIZE.0 * LIQUID_SIZE.1 * 4];
        for time in [1.3f32, 47.0] {
            liquid.render(time, &bands, &mut picture);
            assert!(picture.chunks_exact(4).all(|pixel| pixel[3] == 255));
            // Every pixel is within a few levels of the long sum, but for the hairline at a
            // drop's edge, which the table draws a shade differently.
            let (mut far, mut worst) = (0usize, 0.0f32);
            for y in 0..LIQUID_SIZE.1 {
                for x in 0..LIQUID_SIZE.0 {
                    let want = liquid_pixel(x as f32, y as f32, time, &bands);
                    let got = &picture[(y * LIQUID_SIZE.0 + x) * 4..][..3];
                    let off = (0..3).map(|part| (want[part] - got[part] as f32).abs()).fold(0.0, f32::max);
                    worst = worst.max(off);
                    far += (off > 4.0) as usize;
                }
            }
            assert!(far * 200 < LIQUID_SIZE.0 * LIQUID_SIZE.1 && worst < 48.0, "{far} pixels off, the worst by {worst}");
        }
        // Dye, and dark between: the picture is not all one thing.
        assert!(picture.chunks_exact(4).any(|pixel| pixel[0] > 200) && picture.chunks_exact(4).any(|pixel| pixel[0] < 60));
        // At half the size it is the same picture, coarser.
        let mut small = Liquid::new(220, 98);
        let mut coarse = vec![0u8; 220 * 98 * 4];
        small.render(47.0, &bands, &mut coarse);
        let want = liquid_pixel(100.0 * 2.0, 40.0 * 197.0 / 98.0, 47.0, &bands);
        let got = &coarse[(40 * 220 + 100) * 4..][..3];
        assert!((0..3).all(|part| (want[part] - got[part] as f32).abs() < 6.0), "{want:?} {got:?}");
    }

    /// Run on the player itself to see what the liquid light costs there:
    /// `cargo test --release liquid_light_benchmark -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn liquid_light_benchmark() {
        let mut liquid = Liquid::new(LIQUID_SIZE.0, LIQUID_SIZE.1);
        let mut picture = vec![0u8; LIQUID_SIZE.0 * LIQUID_SIZE.1 * 4];
        let started = Instant::now();
        let mut sum = 0u64;
        for frame in 0..100 {
            let time = 1.3 + frame as f32 * 0.04;
            let bands: [f32; BARS] = std::array::from_fn(|band| 0.5 + 0.4 * (time * 3.0 + band as f32).sin());
            liquid.render(time, &bands, &mut picture);
            sum += picture[frame * 997] as u64;
        }
        let each = started.elapsed().as_secs_f64() * 10.0;
        println!("liquid light {} x {}: {each:.2} ms a frame ({sum})", LIQUID_SIZE.0, LIQUID_SIZE.1);
    }

    /// What the persistence scope costs for each new sweep of both channels, picture and all.
    #[test]
    #[ignore]
    fn persistence_scope_benchmark() {
        let mut scope = Persistence::new();
        let mut picture = vec![0u8; Persistence::SIZE.0 * Persistence::SIZE.1 * 4];
        let started = Instant::now();
        for frame in 0..100 {
            let wave: Vec<f32> = (0..SWEEP).map(|i| 0.5 * (i as f32 * 0.035 + frame as f32).sin() + 0.3 * (i as f32 * 0.4).sin()).collect();
            scope.push([Some(&wave), Some(&wave)]);
            scope.render(&mut picture);
        }
        println!("persistence scope: {:.2} ms a sweep", started.elapsed().as_secs_f64() * 10.0);
    }

    #[test]
    fn the_chart_pens_follow_decibels_on_two_links() {
        // Full scale is 0 dB at the top of a pen's travel; 36 dB down, or silence, is the foot.
        assert_eq!(chart_db(1.0), 0.0);
        assert!((chart_db(0.1) + 20.0).abs() < 1e-4 && (chart_db(0.5) + 6.0206).abs() < 1e-3);
        assert_eq!((chart_db(0.0), chart_db(0.001), chart_db(4.0), chart_db(-1.0)), (-36.0, -36.0, 0.0, -36.0));
        assert_eq!((nib_y(0, 0.0), nib_y(0, -36.0), nib_y(1, 0.0), nib_y(1, -36.0)), (49.0, 185.0, 209.0, 345.0));
        assert_eq!((nib_y(0, -18.0), nib_y(1, 12.0), nib_y(0, -90.0)), (117.0, 209.0, 185.0));
        for side in 0..2 {
            let (mount_x, mount_y) = PEN_MOUNTS[side];
            for step in 0..=100 {
                let nib = nib_y(side, -36.0 * step as f32 / 100.0);
                let pen = pen(side, nib);
                // Both links stay 91 px long wherever the nib is.
                assert!(((mount_x - pen.elbow.0).hypot(mount_y - pen.elbow.1) - 91.0).abs() < 0.01, "{side} {step}");
                assert!(((pen.elbow.0 - NIB_X).hypot(pen.elbow.1 - nib) - 91.0).abs() < 0.01, "{side} {step}");
                // Each link points along the line to its far end.
                assert!((pen.elbow.0 + 91.0 * pen.upper.cos() - mount_x).abs() < 0.01 && (pen.elbow.1 + 91.0 * pen.upper.sin() - mount_y).abs() < 0.01);
                assert!((NIB_X + 91.0 * pen.lower.cos() - pen.elbow.0).abs() < 0.01 && (nib + 91.0 * pen.lower.sin() - pen.elbow.1).abs() < 0.01);
                // The left pen's elbow is above the line from nib to mount, the right pen's below.
                let middle = (nib + mount_y) / 2.0;
                assert!(if side == 0 { pen.elbow.1 < middle } else { pen.elbow.1 > middle });
            }
        }
        // The middle of the left pen's travel, by hand: nib level with its mount, 165 px away.
        let level = pen(0, 117.0);
        assert!((level.elbow.0 - 756.5).abs() < 0.01 && (level.elbow.1 - (117.0 - (91.0f32 * 91.0 - 82.5 * 82.5).sqrt())).abs() < 0.01);
    }

    #[test]
    fn the_chart_paper_is_fed_by_playing_time_and_keeps_only_its_window() {
        let mut chart = Chart::default();
        assert!(chart.latest().is_none() && chart.marks().len() == 0 && !chart.clear());
        chart.mark([-10.0, -20.0]);
        // 40 px a second: a tile of the paper (320 px) every eight seconds.
        chart.feed(0.04);
        assert!((chart.fed() - 1.6).abs() < 1e-9);
        chart.feed(7.96);
        assert!((chart.fed() - 320.0).abs() < 1e-9);
        // Time is never taken back.
        chart.feed(-3.0);
        assert!((chart.fed() - 320.0).abs() < 1e-9);
        chart.mark([-12.0, -22.0]);
        assert_eq!(chart.marks().collect::<Vec<_>>(), [(0.0, [-12.0, -22.0]), (320.0, [-10.0, -20.0])]);
        // Paused, the paper stands still and the pens write over their last mark.
        chart.mark([-30.0, -31.0]);
        assert_eq!(chart.marks().len(), 2);
        assert_eq!(chart.latest(), Some([-30.0, -31.0]));
        // A long play: only the window from the nibs back to the roller is kept, and one mark beyond it.
        for block in 0..5000 {
            chart.feed(0.04);
            chart.mark([-(block % 36) as f32, 0.0]);
        }
        let kept: Vec<(f32, [f32; 2])> = chart.marks().collect();
        assert_eq!(kept.len(), (Chart::WINDOW / 1.6).ceil() as usize + 1);
        assert!(kept[0].0 == 0.0 && kept.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(kept[kept.len() - 2].0 < Chart::WINDOW as f32 && kept[kept.len() - 1].0 >= Chart::WINDOW as f32);
        // One long stall leaves the last mark before it and the first after it, a line between.
        chart.feed(60.0);
        chart.mark([-5.0, -5.0]);
        assert_eq!(chart.marks().len(), 2);
        // Fresh paper.
        assert!(chart.clear() && chart.marks().len() == 0 && chart.fed() == 0.0 && chart.latest().is_none());
    }

    #[test]
    fn the_tape_clock_runs_evenly_and_only_leaps_for_a_real_move() {
        // The player's word wobbling by a second either way: the clock never runs back
        // and never leaps, and stays within a twelfth of true speed.
        let (mut held, mut truth) = (10.0f64, 10.0f64);
        for step in 0..2000 {
            truth += 0.04;
            let said = (truth + if (step / 25) % 2 == 0 { 0.9 } else { -0.9 }).floor();
            let (next, leapt) = steady(held, said, 0.04, true);
            assert!(!leapt && next > held && next - held < 0.04 * 1.09, "{step}: {held} -> {next}");
            held = next;
        }
        assert!((held - truth).abs() < 1.5, "{held} against {truth}");
        // Paused, it stands still.
        assert_eq!(steady(10.0, 10.4, 5.0, false), (10.0, false));
        // Moved forward or back, or the next song begun: believed at once.
        assert_eq!(steady(10.0, 40.0, 0.04, true), (40.0, true));
        assert_eq!(steady(200.0, 0.0, 0.04, true), (0.0, true));
        assert_eq!(steady(10.0, 15.0, 0.04, false), (15.0, true));
        // A long time between looks, all of it played: no move.
        assert!(!steady(10.0, 70.0, 60.0, true).1);
    }

    #[test]
    fn a_tone_lights_the_bar_for_its_pitch() {
        let tone = |hz: f32| -> Vec<f32> { (0..SPAN).map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / RATE as f32).sin()).collect() };
        let tallest = |bars: [f32; BARS]| (0..BARS).max_by(|a, b| bars[*a].total_cmp(&bars[*b])).unwrap();
        let (bass, middle, treble) = (tallest(spectrum(&tone(80.0))), tallest(spectrum(&tone(1000.0))), tallest(spectrum(&tone(9000.0))));
        // The lowest bars are only a note or two wide, so a bass tone spills across neighbours.
        assert!(bass <= 2 && (7..=9).contains(&middle) && treble >= 13, "{bass} {middle} {treble}");
        // A loud tone fills its bar; silence leaves them all empty.
        assert!(spectrum(&tone(1000.0))[middle] > 0.9);
        assert_eq!(spectrum(&vec![0.0; SPAN]), [0.0; BARS]);
    }

    #[test]
    fn quiet_playback_reads_like_loud_playback() {
        // The same music at full volume and turned well down: the loudest moment reads the same.
        for volume in [1.0, 0.1] {
            let mut levelling = Levelling { loudest: 0.0 };
            let read: Vec<f32> = [0.1, 0.3, 0.2].iter().map(|level| level * volume * levelling.gain(level * volume)).collect();
            assert!((read[1] - 0.4).abs() < 0.001 && read[2] < read[1], "{read:?}");
        }
        // Near-silence is not blown up without limit.
        assert!(Levelling { loudest: 0.0 }.gain(0.0001) <= 100.0);
    }

    #[test]
    fn the_needle_rests_at_silence_and_stops_at_full_scale() {
        assert_eq!(needle(0.0), 0.0);
        assert_eq!(needle(1.0), 1.0);
        // The level music is brought up to reads +1 dB; 1 dB less than that reads 0 dB.
        assert!((needle(Levelling::AIM) - 0.794).abs() < 0.001);
        assert!((needle(Levelling::AIM / 1.122) - 0.708).abs() < 0.002);
        // Half the voltage (6 dB down) is half the sweep.
        assert!((needle(0.1) * 2.0 - needle(0.2)).abs() < 0.001);
    }
}
