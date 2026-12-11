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

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// How strong each band of frequencies is, bass first, 0 to 1.
    pub bars: [f32; BARS],
    pub heard: Option<Instant>,
}

pub type Shared = Arc<Mutex<Level>>;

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

/// Measure the sound while `wanted` is set, until the program ends.
pub fn worker(shared: Shared, wanted: Arc<AtomicBool>) {
    // For looking at the meters and bars where there is no sound server: made-up levels.
    if std::env::var_os("FACEPLATE_VU_DEMO").is_some() {
        let started = Instant::now();
        loop {
            let t = started.elapsed().as_secs_f32();
            let mut level = Level { left: 0.2 + 0.1 * (t * 5.0).sin(), right: 0.2 + 0.1 * (t * 4.0).cos(), heard: Some(Instant::now()), ..Level::default() };
            for (bar, value) in level.bars.iter_mut().enumerate() {
                *value = (0.75 - 0.03 * bar as f32 + 0.25 * (t * 3.0 + bar as f32 * 0.9).sin()).clamp(0.0, 1.0);
            }
            *shared.lock().unwrap() = level;
            thread::sleep(Duration::from_millis(40));
        }
    }
    let mut listening: Option<Child> = None;
    loop {
        let playing = wanted.load(Ordering::Relaxed) && something_playing();
        match (&mut listening, playing) {
            (None, true) => {
                listening = listen();
                if let Some(sound) = listening.as_mut().and_then(|child| child.stdout.take()) {
                    let shared = shared.clone();
                    thread::spawn(move || measure(sound, shared));
                }
            }
            (Some(child), false) => {
                let _ = child.kill();
                let _ = child.wait();
                listening = None;
            }
            // The recorder stopped by itself: start it again next time round.
            (Some(child), true) => {
                if child.try_wait().is_ok_and(|ended| ended.is_some()) {
                    listening = None;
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
fn measure(mut sound: impl Read, shared: Shared) {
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
        let mut level = shared.lock().unwrap();
        level.left = left;
        level.right = right;
        level.bars = bars;
        // Silence is not "heard": with none for a while the meters go back to the stored curve.
        if heard_left.max(heard_right) > 0.0005 {
            level.heard = Some(Instant::now());
        }
    }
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
