//! Reads the samples of a WAV, OGG Vorbis or MP3 file.

use std::io::Cursor;

use hound::{SampleFormat, WavReader};
use lewton::inside_ogg::OggStreamReader;
use nanomp3::SliceReader;
use rodio::{ChannelCount, SampleRate};

const MAX_SECONDS: usize = 600;
/// 10 minutes of stereo at 48,000 Hz, which are 115 MB.
const MAX_SAMPLES: usize = MAX_SECONDS * 48_000 * 2;
/// The biggest file worth reading: `MAX_SAMPLES` of 32 bits, and some tags.
pub const MAX_FILE: u64 = 256 << 20;

/// A whole sound.
#[derive(Debug)]
pub struct Samples {
    pub channels: ChannelCount,
    /// For each channel, per second.
    pub rate: SampleRate,
    /// One for each channel, then the next ones.
    pub data: Vec<i16>,
}

impl Samples {
    fn new(channels: u16, rate: u32) -> Result<Samples, String> {
        let (Some(c), 1..=8) = (ChannelCount::new(channels), channels) else {
            return Err(format!("it has {channels} channels, and not 1 to 8"));
        };
        let (Some(r), 1_000..=384_000) = (SampleRate::new(rate), rate) else {
            return Err(format!(
                "it has {rate} samples per second, and not 1,000 to 384,000"
            ));
        };
        Ok(Samples {
            channels: c,
            rate: r,
            data: Vec::new(),
        })
    }

    /// Checked while decoding, so that a small file can't fill the memory.
    fn add(&mut self, more: &[i16]) -> Result<(), String> {
        self.data.extend_from_slice(more);
        self.check_size(self.data.len())
    }

    fn check_size(&self, samples: usize) -> Result<(), String> {
        let most = MAX_SECONDS * self.rate.get() as usize * usize::from(self.channels.get());
        if samples > most {
            Err("it's longer than 10 minutes".into())
        } else if samples > MAX_SAMPLES {
            Err("it's too big: the most is 10 minutes of stereo at 48,000 Hz".into())
        } else {
            Ok(())
        }
    }

    pub fn seconds(&self) -> f64 {
        let each = self.data.len() / usize::from(self.channels.get());
        each as f64 / f64::from(self.rate.get())
    }
}

/// `file`: its contents, which say what kind it is.
pub fn decode(file: &[u8]) -> Result<Samples, String> {
    let samples = if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WAVE") {
        wav(file)
    } else if file.starts_with(b"OggS") {
        ogg(file)
    } else if nanomp3::detect(file) {
        mp3(file)
    } else {
        Err("it isn't a WAV, OGG or MP3 file".into())
    }?;
    if samples.data.is_empty() {
        return Err("there is no sound in it".into());
    }
    Ok(samples)
}

fn wav(file: &[u8]) -> Result<Samples, String> {
    let bad = |e: hound::Error| match e {
        hound::Error::IoError(_) => "this WAV file ends too early".to_string(),
        hound::Error::Unsupported => "this kind of WAV file isn't supported".to_string(),
        e => format!("this WAV file is damaged: {e}"),
    };
    let reader = WavReader::new(file).map_err(bad)?;
    let spec = reader.spec();
    let mut out = Samples::new(spec.channels, spec.sample_rate)?;
    out.check_size(reader.len() as usize)?;
    match spec.sample_format {
        SampleFormat::Float => {
            for x in reader.into_samples::<f32>() {
                // `as` keeps it in range, and makes NaN 0.
                out.data.push((x.map_err(bad)? * 32767.0).round() as i16);
            }
        }
        SampleFormat::Int => {
            let bits = u32::from(spec.bits_per_sample);
            for x in reader.into_samples::<i32>() {
                let x = x.map_err(bad)?;
                out.data.push(match bits {
                    0..16 => x << (16 - bits),
                    _ => x >> (bits - 16).min(31),
                } as i16);
            }
        }
    }
    Ok(out)
}

fn ogg(file: &[u8]) -> Result<Samples, String> {
    let bad = |e: lewton::VorbisError| match e {
        lewton::VorbisError::BadHeader(lewton::header::HeaderReadError::NotVorbisHeader) => {
            "the sound in this OGG file isn't Vorbis".to_string()
        }
        e => format!("this OGG file is damaged: {e}"),
    };
    let mut reader = OggStreamReader::new(Cursor::new(file)).map_err(bad)?;
    let format = |r: &OggStreamReader<_>| {
        let header = &r.ident_hdr;
        (u16::from(header.audio_channels), header.audio_sample_rate)
    };
    let (first, serial) = (format(&reader), reader.stream_serial());
    let mut out = Samples::new(first.0, first.1)?;
    while let Some(packet) = reader.read_dec_packet_itl().map_err(bad)? {
        if format(&reader) != first {
            return Err("its channels or samples per second change in the middle".into());
        }
        out.add(&packet)?;
    }
    // The last block is padded, and the end of the file says where the sound
    // ends. lewton looks at it only in files of several pages (about 1 s).
    if let (Some(end), true) = (reader.get_last_absgp(), reader.stream_serial() == serial) {
        let end = end.saturating_mul(first.0.into());
        out.data
            .truncate(usize::try_from(end).unwrap_or(usize::MAX));
    }
    Ok(out)
}

fn mp3(file: &[u8]) -> Result<Samples, String> {
    let mut reader = SliceReader::<i16>::new(file);
    let Some(channels) = reader.channels() else {
        return Err("there is no sound in it".into());
    };
    let mut out = Samples::new(u16::from(channels.num()), reader.sample_rate())?;
    let wanted = reader.total_samples().unwrap_or(0);
    while let Some(frame) = reader
        .read_frame()
        .map_err(|e| format!("this MP3 file is damaged: {e}"))?
    {
        out.add(frame)?;
    }
    // The start of the file usually says how long it is.
    if ((out.data.len() / usize::from(channels.num())) as u64) < wanted {
        return Err("this MP3 file ends too early".into());
    }
    Ok(out)
}
