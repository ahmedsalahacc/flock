//! Playing sounds.
//!
//! A `game.Sound` in Flock only says what to play. A tone is computed while
//! it plays. The samples of a loaded file are kept here, under a number made
//! from the file's contents, so the number is the same in every run.
//!
//! The first sound starts a thread that opens the audio device. It gets the
//! sounds through a channel, so the game never waits for the device. Without
//! a device there is one warning, and the sounds are dropped.

use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::time::Duration;

use rodio::cpal;
use rodio::mixer::Mixer;
use rodio::{ChannelCount, DeviceSinkBuilder, MixerDeviceSink, SampleRate, Source};

use super::decode::{decode, Samples, MAX_FILE};
use crate::interp::pool::blocking;
use crate::interp::stdlib::io_error;
use crate::value::Value;

/// How many sounds play at once. While they do, new ones are dropped.
const MAX_PLAYING: usize = 64;
/// How long `play_one` waits for the device, which can take a second to open.
const MAX_WAIT: Duration = Duration::from_secs(5);

const TONE_RATE: u32 = 48_000;
/// 5 ms: a tone that starts or ends at once clicks.
const FADE: u64 = 240;
/// Half of the loudest: a full sine wave is a lot louder than most sounds.
const TONE_LEVEL: f64 = 0.5;
/// People hear nothing above it, and too high ones would come out lower.
const MAX_PITCH: f64 = 20_000.0;

fn files() -> MutexGuard<'static, BTreeMap<i64, Arc<Samples>>> {
    static FILES: Mutex<BTreeMap<i64, Arc<Samples>>> = Mutex::new(BTreeMap::new());
    FILES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A number for these contents, never 0 (FNV-1a: std's hash may change with
/// the Rust version, and then recorded games would have other sounds).
fn number(file: &[u8]) -> i64 {
    let hash = file.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    });
    ((hash >> 1) as i64).max(1)
}

/// Loads a file: its number and how many seconds it has.
pub fn load(path: &str) -> Result<(i64, f64), String> {
    blocking(|| {
        let mut file = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut file))
            .map_err(|e| io_error(e, path))?;
        load_contents(&file).map_err(|e| format!("{path}: {e}"))
    })
}

fn load_contents(file: &[u8]) -> Result<(i64, f64), String> {
    if file.len() as u64 > MAX_FILE {
        return Err("it's too big: the most is 256 MB".into());
    }
    let id = number(file);
    let known = files().get(&id).cloned();
    let samples = match known {
        Some(samples) => samples,
        None => {
            let samples = Arc::new(decode(file)?);
            files().insert(id, samples.clone());
            samples
        }
    };
    Ok((id, samples.seconds()))
}

/// What to play, from a `game.Sound`.
#[derive(Clone)]
struct Sound {
    what: What,
    volume: f32,
}

#[derive(Clone)]
enum What {
    File(Arc<Samples>),
    /// Its pitch, and how many samples it has.
    Tone(f64, u64),
}

impl Sound {
    /// `None`: there is nothing to hear. Also for a file that this process
    /// didn't load: the value can come from another pod.
    fn read(sound: &Value) -> Result<Option<Sound>, String> {
        let Value::Struct(s) = sound else {
            unreachable!("a game.Sound")
        };
        let [Value::Int(file), pitch, seconds, volume] = s.fields.as_slice() else {
            unreachable!("a game.Sound has 4 fields")
        };
        let number = |name: &str, v: &Value| match v {
            Value::Float(x) if x.is_finite() => Ok(*x),
            other => Err(format!("a sound has {other} as its {name}")),
        };
        let (pitch, seconds) = (number("pitch", pitch)?, number("seconds", seconds)?);
        let volume = number("volume", volume)?.clamp(0.0, 1.0) as f32;
        let what = match file {
            0 => (pitch > 0.0 && pitch <= MAX_PITCH).then(|| Sound::tone(pitch, seconds)),
            id => files().get(id).cloned().map(What::File),
        };
        Ok(what.map(|what| Sound { what, volume }))
    }

    fn tone(pitch: f64, seconds: f64) -> What {
        // `as` makes a negative number 0.
        What::Tone(pitch, (seconds * f64::from(TONE_RATE)).round() as u64)
    }
}

/// A sound that plays. Its samples come one by one, as rodio asks for them.
struct Voice {
    sound: Sound,
    at: u64,
    /// How many play, this one too.
    playing: Arc<AtomicUsize>,
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.playing.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Iterator for Voice {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let at = self.at;
        let sample = match &self.sound.what {
            What::File(samples) => f32::from(*samples.data.get(at as usize)?) / 32768.0,
            What::Tone(_, length) if at >= *length => return None,
            What::Tone(pitch, length) => {
                let wave = (TAU * (pitch * at as f64 / f64::from(TONE_RATE)).fract()).sin();
                let fade = FADE.min(length / 2).max(1);
                let edge = at.min(length - 1 - at).min(fade);
                (wave * TONE_LEVEL * edge as f64 / fade as f64) as f32
            }
        };
        self.at += 1;
        Some(sample * self.sound.volume)
    }
}

impl Source for Voice {
    /// `None`: the channels and the rate never change.
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        match &self.sound.what {
            What::File(samples) => samples.channels,
            What::Tone(..) => ChannelCount::MIN,
        }
    }

    fn sample_rate(&self) -> SampleRate {
        match &self.sound.what {
            What::File(samples) => samples.rate,
            What::Tone(..) => const { SampleRate::new(TONE_RATE).unwrap() },
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// Starts a sound, unless enough play already.
fn start(mixer: &Mixer, playing: &Arc<AtomicUsize>, sound: Sound) {
    if playing.load(Ordering::Relaxed) < MAX_PLAYING {
        playing.fetch_add(1, Ordering::Relaxed);
        mixer.add(Voice {
            sound,
            at: 0,
            playing: playing.clone(),
        });
    }
}

/// Starts all of `sounds`, a `[game.Sound]`, and doesn't wait for it.
pub fn play(sounds: &Value) -> Result<(), String> {
    let Value::Array(list) = sounds else {
        unreachable!("sounds are an array")
    };
    let sounds: Vec<_> = list
        .iter()
        .map(|v| Sound::read(&v))
        .collect::<Result<_, _>>()?;
    for sound in sounds.into_iter().flatten() {
        send(sound, None);
    }
    Ok(())
}

/// Plays a `game.Sound`, and waits until it has started.
pub fn play_one(sound: &Value) -> Result<(), String> {
    if let Some(sound) = Sound::read(sound)? {
        let (started, wait) = channel();
        send(sound, Some(started));
        // Nothing is ever sent: waiting ends when `started` is dropped.
        let _ = blocking(|| wait.recv_timeout(MAX_WAIT));
    }
    Ok(())
}

/// A sound for the audio thread, which drops the sender when it has started.
type Request = (Sound, Option<Sender<()>>);

fn send(sound: Sound, started: Option<Sender<()>>) {
    static REQUESTS: OnceLock<SyncSender<Request>> = OnceLock::new();
    let requests = REQUESTS.get_or_init(|| {
        let (requests, receiver) = sync_channel(MAX_PLAYING);
        let thread = std::thread::Builder::new().name("sound".into());
        if let Err(e) = thread.spawn(|| play_requests(receiver)) {
            warn(&e.to_string());
        }
        requests
    });
    // It fails without a device, and when the channel is full (the device
    // is still being opened). Both mean: no sound.
    let _ = requests.try_send((sound, started));
}

fn play_requests(requests: Receiver<Request>) {
    // Only for this thread. ALSA writes several lines when there is no device.
    #[cfg(target_os = "linux")]
    let _messages = alsa::Output::local_error_handler();
    let device = match open() {
        Ok(device) => device,
        Err(e) => return warn(&e),
    };
    let playing = Arc::default();
    for (sound, _started) in requests {
        start(device.mixer(), &playing, sound);
    }
}

fn open() -> Result<MixerDeviceSink, String> {
    let failed = |error: cpal::Error| {
        use cpal::ErrorKind::*;
        // After these it goes on.
        if !matches!(error.kind(), Xrun | DeviceChanged | RealtimeDenied) {
            warn(&error.to_string());
        }
    };
    DeviceSinkBuilder::from_default_device()
        .and_then(|d| d.with_error_callback(failed).open_sink_or_fallback())
        .map_err(|e| match std::error::Error::source(&e) {
            Some(cause) => format!("{e}: {cause}"),
            None => e.to_string(),
        })
}

/// Says once that there is no sound.
fn warn(why: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Not `eprintln`, which panics when stderr is closed.
        let _ = writeln!(std::io::stderr(), "warning: no sound: {why}");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::mixer::mixer;

    fn voice(what: What, volume: f32) -> Voice {
        Voice {
            sound: Sound { what, volume },
            at: 0,
            playing: Arc::new(AtomicUsize::new(1)),
        }
    }

    fn tone(pitch: f64, seconds: f64, volume: f32) -> Vec<f32> {
        voice(Sound::tone(pitch, seconds), volume).collect()
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |most, x| most.max(x.abs()))
    }

    fn test_file(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/sounds/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// From how often the wave goes up through 0.
    fn pitch(samples: &[f32], rate: u32) -> f64 {
        let ups: Vec<usize> = (1..samples.len())
            .filter(|&i| samples[i - 1] < 0.0 && samples[i] >= 0.0)
            .collect();
        let (first, last) = (ups[0], ups[ups.len() - 1]);
        (ups.len() - 1) as f64 * f64::from(rate) / (last - first) as f64
    }

    #[test]
    fn a_tone_has_its_length_and_pitch() {
        for (hz, seconds) in [(440.0, 0.5), (110.0, 1.0), (5000.0, 0.1)] {
            let samples = tone(hz, seconds, 1.0);
            assert_eq!(samples.len(), (seconds * 48_000.0) as usize);
            let got = pitch(&samples, TONE_RATE);
            assert!((got / hz - 1.0).abs() < 0.01, "{got} instead of {hz}");
        }
    }

    #[test]
    fn a_tone_fades_and_does_not_clip() {
        let samples = tone(440.0, 0.2, 1.0);
        assert!((0.49..=0.5).contains(&peak(&samples)));
        let n = samples.len();
        for edge in [&samples[..24], &samples[n - 24..]] {
            assert!(peak(edge) <= 0.05, "{}", peak(edge));
        }
        // No jump is bigger than the wave's own steps.
        let steps: Vec<f32> = samples.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(peak(&steps) < 0.03);
        assert_eq!((samples[0], samples[n - 1]), (0.0, 0.0));
    }

    #[test]
    fn very_short_and_negative_tones() {
        assert_eq!(tone(440.0, 0.0, 1.0).len(), 0);
        assert_eq!(tone(440.0, -1.0, 1.0).len(), 0);
        for length in 1..5 {
            let samples = tone(440.0, f64::from(length) / 48_000.0, 1.0);
            assert_eq!(samples.len(), length as usize);
            assert!(samples.iter().all(|x| x.abs() <= 0.5));
        }
    }

    #[test]
    fn volume() {
        let (loud, quiet) = (tone(440.0, 0.1, 1.0), tone(440.0, 0.1, 0.25));
        assert!(loud.iter().zip(&quiet).all(|(a, b)| a * 0.25 == *b));
        assert_eq!(peak(&tone(440.0, 0.1, 0.0)), 0.0);
    }

    /// Each has a tone of 440 Hz, half as loud as it can be, for 0.25 s.
    #[test]
    fn files_decode() {
        for (name, channels, rate) in [
            ("tone.wav", 1, 22_050),
            ("tone_24bit.wav", 2, 16_000),
            ("tone_float.wav", 1, 16_000),
            ("tone_8bit.wav", 1, 8_000),
            ("tone.ogg", 1, 44_100),
            ("tone_stereo.ogg", 2, 44_100),
            ("tone.mp3", 1, 44_100),
            ("tone_stereo.mp3", 2, 44_100),
        ] {
            let samples = decode(&test_file(name)).unwrap();
            assert_eq!(
                (samples.channels.get(), samples.rate.get()),
                (channels, rate),
                "{name}"
            );
            let seconds = samples.seconds();
            assert!((seconds - 0.25).abs() < 0.001, "{name}: {seconds} s");
            let all: Vec<f32> = voice(What::File(Arc::new(samples)), 1.0).collect();
            for c in 0..usize::from(channels) {
                let one: Vec<f32> = all
                    .iter()
                    .skip(c)
                    .step_by(channels.into())
                    .copied()
                    .collect();
                // Away from the edges, where OGG and MP3 add a little.
                let middle = &one[one.len() / 5..one.len() * 4 / 5];
                let hz = pitch(middle, rate);
                assert!((hz - 440.0).abs() < 5.0, "{name}: {hz} Hz");
                let loud = peak(middle);
                assert!((loud - 0.5).abs() < 0.05, "{name}: {loud}");
            }
        }
    }

    /// Whatever is in a file, loading it ends, and without a panic.
    #[test]
    fn damaged_files() {
        for name in ["tone.wav", "tone_float.wav", "tone.ogg", "tone.mp3"] {
            let good = test_file(name);
            for length in (0..good.len()).step_by(good.len() / 40 + 1) {
                assert!(decode(&good[..length]).is_err(), "{name}, {length} bytes");
            }
            let mut random = 1_u64;
            let mut next = |below: usize| {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                (random >> 33) as usize % below
            };
            for _ in 0..200 {
                let mut bad = good.clone();
                for _ in 0..3 {
                    // Half of them in the headers.
                    let end = [bad.len(), 100][next(2)];
                    bad[next(end)] = next(256) as u8;
                }
                let _ = decode(&bad);
            }
        }
    }

    /// A WAV header for `bytes` bytes of 8-bit samples.
    fn wav(channels: u16, rate: u32, bytes: u32) -> Vec<u8> {
        let mut out = b"RIFF".to_vec();
        out.extend((36 + bytes).to_le_bytes());
        out.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate.wrapping_mul(channels.into())).to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(b"\x08\0data");
        out.extend(bytes.to_le_bytes());
        out.resize(44 + bytes as usize, 128);
        out
    }

    #[test]
    fn what_is_too_big_or_empty() {
        let error = |file: &[u8]| decode(file).unwrap_err();
        assert!(decode(&wav(1, 1_000, 600_000)).is_ok());
        assert_eq!(
            error(&wav(1, 1_000, 600_001)),
            "it's longer than 10 minutes"
        );
        assert!(error(&wav(8, 100_000, 60_000_000)).starts_with("it's too big"));
        assert!(error(&test_file("tone_opus.ogg")).contains("isn't Vorbis"));
        assert!(error(b"fLaC, or text").contains("isn't a WAV, OGG or MP3"));
        assert_eq!(error(&wav(1, 1_000, 0)), "there is no sound in it");
        assert!(error(&wav(9, 1_000, 9)).contains("9 channels"));
        assert!(error(&wav(1, 1, 9)).contains("1 samples per second"));
    }

    #[test]
    fn the_same_contents_have_the_same_number() {
        let (wav, ogg) = (test_file("tone.wav"), test_file("tone.ogg"));
        let first = load_contents(&wav).unwrap();
        let other = load_contents(&ogg).unwrap();
        assert_eq!(first, load_contents(&wav).unwrap());
        assert_ne!(first.0, other.0);
        // In every run and on every computer.
        assert_eq!(number(b""), 0x65f9_4e72_4211_1192);
        assert!(load_contents(b"no sound").is_err());
        assert!(!files().contains_key(&number(b"no sound")));
    }

    /// What the Flock expression gives, after `import std.game`.
    fn value(code: &str) -> Value {
        let mut session = crate::Session::new(Box::new(std::io::sink()), true, false);
        session.run("import std.game").unwrap();
        session.run(code).unwrap().unwrap()
    }

    #[test]
    fn sounds_from_flock() {
        let read = |code: &str| Sound::read(&value(code)).unwrap();
        let sound = read("game.at_volume(game.tone(440.0, 0.5), 0.25)").unwrap();
        assert_eq!(sound.volume, 0.25);
        assert!(matches!(sound.what, What::Tone(440.0, 24_000)));
        // Made by hand, without `at_volume`.
        let loud = "game.Sound { file: 0, pitch: 440.0, seconds: 1.0, volume: 7.0 }";
        assert_eq!(read(loud).unwrap().volume, 1.0);
        for silent in [
            "game.Sound { file: 5, pitch: 0.0, seconds: 1.0, volume: 1.0 }",
            "game.Sound { file: -5, pitch: 0.0, seconds: 1.0, volume: 1.0 }",
            "game.tone(0.0, 1.0)",
            "game.tone(-440.0, 1.0)",
            "game.tone(30000.0, 1.0)",
        ] {
            assert!(read(silent).is_none(), "{silent}");
        }
        for (code, name) in [
            ("game.tone(1.0 / 0.0, 1.0)", "pitch"),
            ("game.tone(440.0, 0.0 / 0.0)", "seconds"),
            ("game.at_volume(game.tone(440.0, 1.0), 0.0 / 0.0)", "volume"),
        ] {
            let e = Sound::read(&value(code)).err().unwrap();
            assert!(e.ends_with(&format!("as its {name}")), "{e}");
        }
    }

    /// The game loop calls this: it must not wait, also not for the device.
    #[test]
    fn playing_a_list() {
        let sounds = value("map(0..500, (i) => game.tone(float(100 + i), 0.0))");
        let clock = std::time::Instant::now();
        play(&sounds).unwrap();
        play(&value("map(0..0, (i) => game.tone(440.0, 1.0))")).unwrap();
        assert!(clock.elapsed() < Duration::from_secs(2));
        // Nothing of a list with a mistake in it is played.
        assert!(play(&value("[game.tone(0.0 / 0.0, 1.0)]")).is_err());
    }

    #[test]
    fn at_most_64_play() {
        let (stereo, rate) = (ChannelCount::new(2).unwrap(), SampleRate::MIN);
        let rate = rate.saturating_add(TONE_RATE - 1);
        let (mixer, mut out) = mixer(stereo, rate);
        let playing = Arc::default();
        let count = |p: &Arc<AtomicUsize>| p.load(Ordering::Relaxed);
        let sound = |seconds| Sound {
            what: Sound::tone(440.0, seconds),
            volume: 1.0,
        };
        for i in 0..100 {
            // The first 64: half of them short.
            start(&mixer, &playing, sound([0.01, 0.1][i % 2]));
        }
        assert_eq!(count(&playing), MAX_PLAYING);
        // They overlap: 64 waves of 0.5 on top of each other.
        let first: Vec<f32> = out.by_ref().take(2 * 480).collect();
        assert!((31.0..=32.1).contains(&peak(&first)), "{}", peak(&first));
        // The short ones have ended, so there's room again.
        out.by_ref().take(20).for_each(drop);
        assert_eq!(count(&playing), 32);
        start(&mixer, &playing, sound(0.01));
        assert_eq!(count(&playing), 33);
        out.by_ref().for_each(drop);
        assert_eq!(count(&playing), 0);
    }
}
