//! The "attractor" screensaver: a Clifford strange attractor that follows the music.
//!
//! One point is moved over and over by
//!     x' = sin(a·y) + c·cos(a·x)
//!     y' = sin(b·x) + d·cos(b·y)
//! and every place it lands is made a little brighter. The four numbers drift
//! slowly, so the figure keeps re-forming. The track's loudness (a curve the
//! Plex server already holds, ten readings a second) sets its size, brightness,
//! how fast it changes and how far its colour leans from the cover's main
//! colour towards its second one. Nothing here listens to the audio itself.

use std::sync::{Arc, Mutex};
use std::time::Instant;

/// What the renderer needs to know about playback, kept current by the player poll.
#[derive(Clone)]
pub struct Music {
    pub track: String,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub playing: bool,
    /// When `position_ms` was read, so the position can be carried forward.
    pub at: Instant,
    /// Two colours taken from the album cover.
    pub palette: [[f32; 3]; 2],
}

pub type Shared = Arc<Mutex<Music>>;

pub const DEFAULT_PALETTE: [[f32; 3]; 2] = [[0.25, 0.80, 0.90], [0.95, 0.45, 0.75]];

impl Default for Music {
    fn default() -> Self {
        Music { track: String::new(), position_ms: 0, duration_ms: 0, playing: false, at: Instant::now(), palette: DEFAULT_PALETTE }
    }
}

/// Starting shapes, each checked (see the tests) to stay a full figure however the drift pushes it. A track always gets the same one.
pub const SHAPES: &[[f32; 4]] = &[
    [-1.4, 1.6, 1.0, 0.7],
    [1.7, 1.7, 0.6, 1.2],
    [-1.3, -1.3, -1.8, -1.9],
    [1.9, 1.2, 1.1, -1.5],
    [1.26, -1.78, -1.98, 1.85],
    [1.88, -1.83, -1.69, 0.93],
    [-1.84, 1.55, 1.79, 0.86],
    [1.68, -1.78, 1.14, 1.72],
    [1.99, 1.80, -1.54, -0.99],
    [-1.81, 1.88, -1.88, -1.08],
];

pub fn shape_for(track: &str) -> [f32; 4] {
    let hash = track.bytes().fold(2166136261u32, |hash, byte| (hash ^ byte as u32).wrapping_mul(16777619));
    SHAPES[hash as usize % SHAPES.len()]
}

/// A track's loudness curve, scaled to this track's own quiet and loud.
#[derive(Default)]
pub struct Levels {
    values: Vec<f32>,
    quiet: f32,
    loud: f32,
}

impl Levels {
    pub fn new(values: Vec<f32>) -> Self {
        let mut sorted = values.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let pick = |fraction: f32| sorted.get((sorted.len() as f32 * fraction) as usize).copied().unwrap_or(0.0);
        let (quiet, loud) = (pick(0.10), pick(0.97));
        Levels { values, quiet, loud }
    }

    /// (loudness 0..1, punch -1..1) at a playback position, or None without a curve.
    /// Punch is how far this moment stands above or below the last two seconds.
    pub fn at(&self, position_ms: i64, duration_ms: i64) -> Option<(f32, f32)> {
        if self.values.len() < 20 || duration_ms <= 0 || self.loud - self.quiet < 0.5 {
            return None;
        }
        let place = (position_ms as f64 / duration_ms as f64).clamp(0.0, 1.0) * (self.values.len() - 1) as f64;
        let index = place as usize;
        let next = (index + 1).min(self.values.len() - 1);
        let now = self.values[index] + (self.values[next] - self.values[index]) * (place.fract() as f32);
        let per_second = self.values.len() as f64 * 1000.0 / duration_ms as f64;
        let back = ((per_second * 2.0) as usize).clamp(1, index.max(1));
        let recent = &self.values[index.saturating_sub(back)..=index];
        let average = recent.iter().sum::<f32>() / recent.len() as f32;
        let level = ((now - self.quiet) / (self.loud - self.quiet)).clamp(0.0, 1.0).powf(1.5);
        Some((level, ((now - average) / 6.0).clamp(-1.0, 1.0)))
    }
}

/// The picture being built up: how often the point has landed on each pixel, fading over time.
pub struct Field {
    pub width: usize,
    pub height: usize,
    density: Vec<f32>,
    point: (f32, f32),
    shape: [f32; 4],
    /// Where the slow drift has got to. Counted finely enough to keep moving after weeks on screen.
    phase: f64,
    /// Smoothed loudness and punch.
    energy: f32,
    kick: f32,
    clock: f64,
}

const POINTS_PER_FRAME: usize = 120_000;
/// How much of the previous frame survives; the rest is the newly plotted points.
const FADE: f32 = 0.72;

impl Field {
    pub fn new(width: usize, height: usize) -> Self {
        Field {
            width,
            height,
            density: vec![0.0; width * height],
            point: (0.1, 0.1),
            shape: SHAPES[0],
            phase: 0.0,
            energy: 0.4,
            kick: 0.0,
            clock: 0.0,
        }
    }

    /// Advance by `seconds` and return the picture as RGBA bytes.
    pub fn frame(&mut self, target: [f32; 4], music: Option<(f32, f32)>, palette: [[f32; 3]; 2], seconds: f32) -> Vec<u8> {
        self.clock += seconds as f64;
        // Without a loudness curve, breathe gently instead of sitting still.
        let (level, punch) = music.unwrap_or((0.4 + 0.15 * (self.clock * 0.25).sin() as f32, 0.0));
        // Rise quickly with the music, settle slowly.
        self.energy += (level - self.energy) * if level > self.energy { 0.5 } else { 0.12 };
        self.kick += (punch - self.kick) * 0.4;
        // A new track's shape is eased into rather than jumped to.
        for (now, goal) in self.shape.iter_mut().zip(target) {
            *now += (goal - *now) * 0.04;
        }
        self.phase += (seconds * (0.05 + 0.30 * self.energy)) as f64;

        let lean = self.energy - 0.5;
        let (shape, kick) = (self.shape, self.kick);
        let numbers = |p: f64| {
            let wave = |rate: f64, shift: f64| (p * rate + shift).sin() as f32;
            [
                shape[0] + 0.18 * wave(1.0, 0.0) + 0.10 * kick,
                shape[1] + 0.18 * wave(0.73, 1.3) - 0.06 * kick,
                shape[2] + 0.22 * wave(0.51, 2.1) + 0.25 * lean,
                shape[3] + 0.22 * wave(0.37, 0.7) - 0.25 * lean,
            ]
        };
        // Some combinations make the point settle into a short loop: a few dots
        // instead of a figure. Step the drift on until it is roaming again.
        let mut tries = 0;
        while !roams(numbers(self.phase)) && tries < 40 {
            self.phase += 0.11;
            tries += 1;
        }
        let [a, b, c, d] = numbers(self.phase);

        for value in &mut self.density {
            *value *= FADE;
        }
        // The figure fits inside ±(1+|c|) by ±(1+|d|); louder music fills more of the screen.
        let zoom = 0.70 + 0.28 * self.energy;
        let (half_w, half_h) = (self.width as f32 / 2.0, self.height as f32 / 2.0);
        let (scale_x, scale_y) = (half_w * 0.96 * zoom / (1.0 + c.abs()), half_h * 0.96 * zoom / (1.0 + d.abs()));
        let (mut x, mut y) = self.point;
        if !x.is_finite() || !y.is_finite() {
            (x, y) = (0.1, 0.1);
        }
        for _ in 0..POINTS_PER_FRAME {
            let next_x = (a * y).sin() + c * (a * x).cos();
            let next_y = (b * x).sin() + d * (b * y).cos();
            (x, y) = (next_x, next_y);
            let (px, py) = ((half_w + x * scale_x) as usize, (half_h + y * scale_y) as usize);
            if px < self.width && py < self.height {
                self.density[py * self.width + px] += 1.0;
            }
        }
        self.point = (x, y);

        // Brightness follows the logarithm of the count, so faint threads still show.
        let settled = POINTS_PER_FRAME as f32 / (1.0 - FADE) / self.density.len() as f32;
        let ceiling = (1.0 + settled * 40.0).ln();
        let exposure = 0.55 + 0.75 * self.energy;
        let [first, second] = palette;
        let mut pixels = vec![0u8; self.density.len() * 4];
        for (value, pixel) in self.density.iter().zip(pixels.chunks_exact_mut(4)) {
            pixel[3] = 255;
            if *value < 0.05 {
                continue;
            }
            let v = ((1.0 + value).ln() / ceiling * exposure).min(1.0);
            let glow = (v * 2.2).min(1.0);
            let towards_second = ((v - 0.30) / 0.45 + 0.35 * self.energy).clamp(0.0, 1.0);
            let towards_white = ((v - 0.75) / 0.25).clamp(0.0, 1.0) * 0.85;
            for channel in 0..3 {
                let colour = first[channel] + (second[channel] - first[channel]) * towards_second;
                let colour = colour + (1.0 - colour) * towards_white;
                pixel[channel] = (colour * glow * 255.0) as u8;
            }
        }
        pixels
    }
}

/// Whether the point wanders widely with these numbers, judged by a short trial run:
/// a figure worth drawing visits many parts of the plane, a collapsed one only a few.
fn roams([a, b, c, d]: [f32; 4]) -> bool {
    const GRID: usize = 24;
    let (mut x, mut y) = (0.1f32, 0.1f32);
    let mut visited = [false; GRID * GRID];
    let mut cells = 0;
    for step in 0..2500 {
        (x, y) = ((a * y).sin() + c * (a * x).cos(), (b * x).sin() + d * (b * y).cos());
        if step < 500 {
            continue;
        }
        let column = ((x / (1.0 + c.abs()) * 0.5 + 0.5) * GRID as f32) as usize;
        let row = ((y / (1.0 + d.abs()) * 0.5 + 0.5) * GRID as f32) as usize;
        let cell = row.min(GRID - 1) * GRID + column.min(GRID - 1);
        if !visited[cell] {
            visited[cell] = true;
            cells += 1;
        }
    }
    cells > GRID * GRID / 6
}

/// Two vivid colours from a cover (RGBA bytes): the strongest hue and the strongest one well away from it.
pub fn palette(rgba: &[u8]) -> [[f32; 3]; 2] {
    const BINS: usize = 24;
    let mut weight = [0f32; BINS];
    let mut sum = [[0f32; 3]; BINS];
    // Every 37th pixel is plenty, and the odd stride avoids sampling in columns.
    for pixel in rgba.chunks_exact(4).step_by(37) {
        let rgb = [pixel[0] as f32 / 255.0, pixel[1] as f32 / 255.0, pixel[2] as f32 / 255.0];
        let (hue, saturation, value) = hsv(rgb);
        if saturation < 0.25 || value < 0.25 {
            continue;
        }
        let bin = ((hue / 360.0 * BINS as f32) as usize).min(BINS - 1);
        let w = saturation * value;
        weight[bin] += w;
        for channel in 0..3 {
            sum[bin][channel] += rgb[channel] * w;
        }
    }
    let strongest = |allowed: &dyn Fn(usize) -> bool| {
        (0..BINS).filter(|&bin| allowed(bin) && weight[bin] > 0.0).max_by(|&a, &b| weight[a].total_cmp(&weight[b]))
    };
    // As vivid as the hue allows: full brightness, and never washed out.
    let vivid = |bin: usize| {
        let average = sum[bin].map(|channel| channel / weight[bin]);
        let (hue, saturation, _) = hsv(average);
        rgb(hue, saturation.max(0.55), 1.0)
    };
    let Some(top) = strongest(&|_| true) else { return DEFAULT_PALETTE };
    let apart = |bin: usize| {
        let gap = (bin as i32 - top as i32).rem_euclid(BINS as i32);
        gap.min(BINS as i32 - gap) >= 3
    };
    let first = vivid(top);
    let second = match strongest(&apart) {
        Some(bin) if weight[bin] > weight[top] * 0.12 => vivid(bin),
        // A one-colour cover: use a neighbour of that colour.
        _ => {
            let (hue, saturation, value) = hsv(first);
            rgb((hue + 50.0) % 360.0, saturation, value)
        }
    };
    [first, second]
}

fn hsv(rgb: [f32; 3]) -> (f32, f32, f32) {
    let [r, g, b] = rgb;
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let spread = max - min;
    let hue = if spread < 1e-5 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / spread).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / spread + 2.0)
    } else {
        60.0 * ((r - g) / spread + 4.0)
    };
    (hue, if max > 0.0 { spread / max } else { 0.0 }, max)
}

fn rgb(hue: f32, saturation: f32, value: f32) -> [f32; 3] {
    let channel = |offset: f32| {
        let k = (offset + hue / 60.0) % 6.0;
        value - value * saturation * k.min(4.0 - k).clamp(0.0, 1.0)
    };
    [channel(5.0), channel(3.0), channel(1.0)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_scale_to_the_track() {
        // Quiet first half, loud second half.
        let values: Vec<f32> = (0..200).map(|i| if i < 100 { -30.0 } else { -8.0 }).collect();
        let levels = Levels::new(values);
        let (quiet, _) = levels.at(10_000, 100_000).unwrap();
        let (loud, _) = levels.at(90_000, 100_000).unwrap();
        assert!(quiet < 0.05 && loud > 0.95, "{quiet} {loud}");
        // Just after the jump, the moment stands out from the last two seconds.
        let (_, punch) = levels.at(50_500, 100_000).unwrap();
        assert!(punch > 0.5, "{punch}");
        assert!(Levels::default().at(0, 1000).is_none());
    }

    #[test]
    fn palette_finds_two_hues() {
        // Mostly red with a block of blue, on grey.
        let mut cover = Vec::new();
        for i in 0..10_000 {
            cover.extend_from_slice(match i % 10 {
                0..=4 => &[220, 30, 30, 255],
                5..=7 => &[30, 40, 210, 255],
                _ => &[128, 128, 128, 255],
            });
        }
        let [first, second] = palette(&cover);
        assert!(first[0] > 0.9 && first[2] < 0.5, "{first:?}");
        assert!(second[2] > 0.9 && second[0] < 0.5, "{second:?}");
        assert_eq!(palette(&[128, 128, 128, 255].repeat(500)), DEFAULT_PALETTE);
    }

    #[test]
    fn every_shape_fills_the_frame() {
        // Quiet, middling and loud, sampled over a minute of drifting.
        let mut worst = 0;
        for shape in SHAPES {
            for level in [0.1, 0.5, 0.9] {
                let mut field = Field::new(256, 150);
                field.shape = *shape;
                let mut thin = 0;
                for frame in 0..600 {
                    let pixels = field.frame(*shape, Some((level, 0.0)), DEFAULT_PALETTE, 0.1);
                    let lit = pixels.chunks_exact(4).filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 24).count();
                    if frame > 20 && lit < 256 * 150 / 40 {
                        thin += 1;
                    }
                }
                println!("shape {shape:?} at {level}: thin in {thin} of 580 frames");
                worst = worst.max(thin);
            }
        }
        assert!(worst < 30, "a shape is nearly empty in {worst} of 580 frames");
    }

    /// Development aid: look for starting shapes that stay full however the drift and loudness push them.
    #[test]
    #[ignore]
    fn search_for_sturdy_shapes() {
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 4000) as f32 / 1000.0 - 2.0
        };
        let mut found = 0;
        while found < 24 {
            let shape = [random(), random(), random(), random()];
            if shape[0].abs() < 1.1 || shape[1].abs() < 1.1 || shape[2].abs() < 0.5 || shape[3].abs() < 0.5 {
                continue;
            }
            let mut sturdy = true;
            'trial: for lean in [-0.45f32, 0.0, 0.45] {
                for step in 0..120 {
                    let p = step as f32 * 0.4;
                    let numbers = [
                        shape[0] + 0.18 * p.sin(),
                        shape[1] + 0.18 * (p * 0.73 + 1.3).sin(),
                        shape[2] + 0.22 * (p * 0.51 + 2.1).sin() + 0.25 * lean,
                        shape[3] + 0.22 * (p * 0.37 + 0.7).sin() - 0.25 * lean,
                    ];
                    if !roams(numbers) {
                        sturdy = false;
                        break 'trial;
                    }
                }
            }
            if sturdy {
                found += 1;
                println!("    [{:.2}, {:.2}, {:.2}, {:.2}],", shape[0], shape[1], shape[2], shape[3]);
            }
        }
    }
}
