//! Playback of uploaded audios and live streams.
//!
//! Opening a URL and probing its format is slow, so `open` runs on a worker
//! thread and hands the decoder back to the UI thread, which owns `Player`.

use crate::api::{Api, Result};
use crate::stretch::Stretch;
use rodio::mixer::Mixer;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Source};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub trait Media: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> Media for T {}

pub type Decoded = Decoder<Box<dyn Media>>;

/// An audio file downloading into a temporary file, readable and seekable
/// while it arrives. Reads past what has arrived wait for it.
struct Download {
    file: File,
    /// Bytes written so far, and whether the download has ended.
    progress: Mutex<(u64, bool)>,
    arrived: Condvar,
    cancel: AtomicBool,
}

struct FileMedia {
    download: Arc<Download>,
    position: u64,
}

impl Read for FileMedia {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut progress = self.download.progress.lock().unwrap();
        while progress.0 <= self.position && !progress.1 {
            progress = self.download.arrived.wait(progress).unwrap();
        }
        let available = progress.0.saturating_sub(self.position);
        drop(progress);
        let wanted = buf.len().min(available as usize);
        let read = self
            .download
            .file
            .seek_read(&mut buf[..wanted], self.position)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for FileMedia {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::Current(offset) => self.position as i64 + offset,
            SeekFrom::End(offset) => {
                let mut progress = self.download.progress.lock().unwrap();
                while !progress.1 {
                    progress = self.download.arrived.wait(progress).unwrap();
                }
                progress.0 as i64 + offset
            }
        };
        self.position = target.max(0) as u64;
        Ok(self.position)
    }
}

impl Drop for FileMedia {
    fn drop(&mut self) {
        self.download.cancel.store(true, Ordering::Relaxed);
    }
}

/// A live stream: read straight off the connection, never seekable.
struct LiveMedia(Mutex<reqwest::blocking::Response>);

impl Read for LiveMedia {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.get_mut().unwrap().read(buf)
    }
}

impl Seek for LiveMedia {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a live stream cannot seek",
        ))
    }
}

fn start_download(mut response: reqwest::blocking::Response) -> io::Result<FileMedia> {
    let download = Arc::new(Download {
        file: tempfile::tempfile()?,
        progress: Mutex::new((0, false)),
        arrived: Condvar::new(),
        cancel: AtomicBool::new(false),
    });
    let writer = download.clone();
    std::thread::spawn(move || {
        let mut chunk = vec![0u8; 64 * 1024];
        let mut written = 0u64;
        while !writer.cancel.load(Ordering::Relaxed) {
            let read = match response.read(&mut chunk) {
                Ok(read) if read > 0 => read,
                _ => break,
            };
            if writer.file.seek_write(&chunk[..read], written).is_err() {
                break;
            }
            written += read as u64;
            writer.progress.lock().unwrap().0 = written;
            writer.arrived.notify_all();
        }
        writer.progress.lock().unwrap().1 = true;
        writer.arrived.notify_all();
    });
    Ok(FileMedia {
        download,
        position: 0,
    })
}

/// Opens the first of `urls` that can be decoded. Blocks on the network.
pub fn open(api: &Api, urls: &[String], live: bool) -> Result<Decoded> {
    let mut last_error = "Nothing to play".to_string();
    for url in urls {
        let response = match api.open_audio(url) {
            Ok(response) => response,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut builder = Decoder::builder().with_seekable(!live);
        if mime.starts_with("audio/") {
            builder = builder.with_mime_type(&mime);
        }
        if let Some(length) = response.content_length().filter(|_| !live) {
            builder = builder.with_byte_len(length);
        }
        let media: Box<dyn Media> = if live {
            Box::new(LiveMedia(Mutex::new(response)))
        } else {
            match start_download(response) {
                Ok(media) => Box::new(media),
                Err(e) => return Err(format!("Could not create a temporary file: {e}")),
            }
        };
        match builder.with_data(media).build() {
            Ok(decoded) => return Ok(decoded),
            Err(e) => last_error = format!("This audio could not be played: {e}"),
        }
    }
    Err(last_error)
}

/// Plays `source` in place of whatever `sink` was playing.
///
/// Each audio has a sink of its own. rodio works out the sample rate and
/// channels of what it's converting only at the end of a span, and the
/// stretcher has no spans, so in a shared sink every audio after the first
/// would be played at the first one's rate.
fn play_on(sink: &mut Option<rodio::Player>, mixer: &Mixer, source: impl Source + Send + 'static) {
    let (player, output) = rodio::Player::new();
    player.append(source);
    mixer.add(output);
    *sink = Some(player);
}

pub struct Player {
    device: Option<MixerDeviceSink>,
    /// What the audio playing goes through; `None` when nothing is.
    sink: Option<rodio::Player>,
    /// The volume, in percent.
    volume: Cell<u32>,
    /// Bumped by every `begin`, so a decoder that arrives late is dropped.
    generation: u64,
    started: bool,
    pub duration: Option<Duration>,
    /// The speed, shared with the stretcher of whatever is playing.
    speed: Arc<AtomicU32>,
    /// Where the stretcher has reached in the audio, in milliseconds.
    position_ms: Arc<AtomicU64>,
    /// Whether what is playing goes through the stretcher. Live streams do not.
    stretched: bool,
}

impl Player {
    pub fn new(volume: u32, speed: f32) -> Self {
        Self {
            device: DeviceSinkBuilder::open_default_sink().ok(),
            sink: None,
            volume: Cell::new(volume),
            generation: 0,
            started: false,
            duration: None,
            speed: Arc::new(AtomicU32::new(speed.to_bits())),
            position_ms: Arc::new(AtomicU64::new(0)),
            stretched: false,
        }
    }

    /// Stops whatever is playing and returns the ticket for the next `start`.
    pub fn begin(&mut self) -> u64 {
        self.stop();
        self.generation
    }

    /// Plays a decoder opened for `ticket`, unless something newer was begun.
    pub fn start(&mut self, ticket: u64, decoded: Decoded, live: bool) -> Result<bool> {
        if ticket != self.generation {
            return Ok(false);
        }
        let mixer = self
            .device
            .as_ref()
            .ok_or("No audio output device was found")?
            .mixer();
        self.duration = decoded.total_duration();
        self.stretched = !live;
        if live {
            play_on(&mut self.sink, mixer, decoded);
        } else {
            let stretch = Stretch::new(decoded, self.speed.clone(), self.position_ms.clone());
            play_on(&mut self.sink, mixer, stretch);
        }
        self.set_volume(self.volume.get());
        self.started = true;
        Ok(true)
    }

    pub fn is_current(&self, ticket: u64) -> bool {
        ticket == self.generation
    }

    pub fn stop(&mut self) {
        self.generation += 1;
        self.started = false;
        self.duration = None;
        // Dropping a sink stops it.
        self.sink = None;
    }

    pub fn is_loaded(&self) -> bool {
        self.started
    }

    /// True once the audio that was started has played to its end.
    pub fn finished(&self) -> bool {
        self.started && self.sink.as_ref().is_some_and(|sink| sink.empty())
    }

    pub fn is_paused(&self) -> bool {
        self.sink.as_ref().is_none_or(|sink| sink.is_paused())
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some(sink) = &self.sink {
            if paused { sink.pause() } else { sink.play() }
        }
    }

    pub fn set_speed(&self, speed: f32) {
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    pub fn position(&self) -> Duration {
        // Time spent playing is not the place reached once the speed is not 1.
        if self.stretched {
            return Duration::from_millis(self.position_ms.load(Ordering::Relaxed));
        }
        self.sink
            .as_ref()
            .map(|sink| sink.get_pos())
            .unwrap_or_default()
    }

    pub fn seek(&self, to: Duration) {
        let to = self.duration.map_or(to, |duration| to.min(duration));
        if let Some(sink) = &self.sink {
            let _ = sink.try_seek(to);
        }
    }

    pub fn set_volume(&self, percent: u32) {
        self.volume.set(percent);
        if let Some(sink) = &self.sink {
            sink.set_volume(percent.min(100) as f32 / 100.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Source as Feed;
    use rodio::source::SineWave;

    /// A second of a 440 Hz tone, as a speed-changed audio of this format.
    fn tone(channels: u16, rate: u32) -> impl Source + Send + 'static {
        let (channels, rate) = (channels.try_into().unwrap(), rate.try_into().unwrap());
        let tone = SineWave::new(440.0).take_duration(Duration::from_secs(1));
        Stretch::new(
            rodio::source::UniformSourceIterator::new(tone, channels, rate),
            Arc::new(AtomicU32::new(1.0f32.to_bits())),
            Arc::new(AtomicU64::new(0)),
        )
    }

    /// Audios played one after another each keep their own pitch, whatever
    /// the sample rate and channels of the one before.
    #[test]
    fn each_audio_keeps_its_pitch() {
        let (mixer, mut output) = rodio::mixer::mixer(2.try_into().unwrap(), 48_000.try_into().unwrap());
        // Silence underneath, as a mixer with nothing in it ends.
        mixer.add(rodio::source::Zero::new(2.try_into().unwrap(), 48_000.try_into().unwrap()));
        let mut sink = None;
        for (channels, rate) in [(2, 44_100), (2, 48_000), (1, 22_050), (2, 48_000), (1, 44_100)] {
            play_on(&mut sink, &mixer, tone(channels, rate));
            // Half a second, once the tone is under way.
            let left: Vec<f32> = output.by_ref().skip(9_600).step_by(2).take(24_000).collect();
            let cycles = left.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
            assert!((218..=222).contains(&cycles), "{channels} channels at {rate} Hz: {} Hz", cycles * 2);
            sink = None;
            output.by_ref().take(9_600).for_each(drop);
        }
    }

    /// Downloads and decodes the newest audio on the real site.
    /// Run with `cargo test live_site -- --ignored`.
    #[test]
    #[ignore]
    fn live_site_audio_decodes() {
        let api = Api::for_config(&crate::config::Config::default());
        let audio = api.listing(&Feed::Home, 0, 1).unwrap().audios.remove(0);
        let urls = api.audio_urls(&audio);
        let mut decoded = open(&api, &urls, false).unwrap();
        assert!(decoded.sample_rate().get() > 0);
        assert!(decoded.by_ref().take(48_000).count() > 0);
    }

    /// Downloads and decodes the newest audio on AnyAudio, signed out.
    /// Run with `cargo test live_site -- --ignored`.
    #[test]
    #[ignore]
    fn live_site_anyaudio_audio_decodes() {
        let api = Api::AnyAudio(crate::anyaudio::AnyAudio::new("https://anyaud.io", None));
        let audio = api.listing(&Feed::Home, 0, 1).unwrap().audios.remove(0);
        let mut decoded = open(&api, &api.audio_urls(&audio), false).unwrap();
        assert!(decoded.sample_rate().get() > 0);
        assert!(decoded.by_ref().take(48_000).count() > 0);
    }
}
