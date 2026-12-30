//! Turns any audio Pubseed can play into a FLAC file, for AnyAudio, which
//! takes only MP3 and FLAC uploads. Pubseed's own recordings are WAV.

use flacenc::component::BitRepr;
use flacenc::error::SourceError;
use flacenc::error::Verify;
use flacenc::source::{Fill, Source};
use rodio::Source as _;
use std::path::Path;

/// Whether AnyAudio takes a file as it is, going by its extension, as the
/// site does.
pub fn taken_as_is(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension.to_lowercase().as_str(), "mp3" | "flac"))
}

/// Decoded audio, handed to the encoder a block at a time as 16-bit samples,
/// so a long recording is never all in memory at once.
struct Decoded {
    decoder: rodio::Decoder<std::io::BufReader<std::fs::File>>,
    channels: usize,
    rate: usize,
    block: Vec<i32>,
}

impl Source for Decoded {
    fn channels(&self) -> usize {
        self.channels
    }

    fn bits_per_sample(&self) -> usize {
        16
    }

    fn sample_rate(&self) -> usize {
        self.rate
    }

    fn read_samples<F: Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, SourceError> {
        self.block.clear();
        let wanted = block_size * self.channels;
        self.block.extend(
            self.decoder
                .by_ref()
                .take(wanted)
                .map(|sample| (sample.clamp(-1.0, 1.0) * 32767.0).round() as i32),
        );
        // Only whole frames: a sample over at the very end is dropped.
        self.block
            .truncate(self.block.len() / self.channels * self.channels);
        dest.fill_interleaved(&self.block)?;
        Ok(self.block.len() / self.channels)
    }
}

/// Writes `from` to `to` as FLAC.
pub fn convert(from: &Path, to: &Path) -> Result<(), String> {
    let file = std::fs::File::open(from).map_err(|e| format!("Couldn't open the audio: {e}"))?;
    let decoder = rodio::Decoder::try_from(file)
        .map_err(|_| "Pubseed can't read this kind of audio. Choose an MP3 or FLAC file.")?;
    let channels = usize::from(decoder.channels().get());
    let rate = decoder.sample_rate().get() as usize;
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|_| "Couldn't get the encoder ready".to_string())?;
    let source = Decoded {
        decoder,
        channels,
        rate,
        block: Vec::new(),
    };
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| format!("Couldn't make a FLAC file: {e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| format!("Couldn't make a FLAC file: {e:?}"))?;
    let mut bytes = sink.as_slice().to_vec();
    fix_minimum_block_size(&mut bytes);
    std::fs::write(to, bytes).map_err(|e| format!("Couldn't save the FLAC file: {e}"))
}

/// The encoder gives the shorter last block as the smallest block size, but
/// the format leaves the last block out of it, and some players, rodio's
/// among them, won't open the file. Every block but the last is the same
/// size here, so the smallest is the largest.
fn fix_minimum_block_size(bytes: &mut [u8]) {
    // "fLaC", then STREAMINFO, which always comes first (type 0), whose
    // first two fields are the smallest and largest block sizes.
    if bytes.len() >= 12 && &bytes[..4] == b"fLaC" && bytes[4] & 0x7f == 0 {
        bytes.copy_within(10..12, 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second of a 440 Hz tone as a 16-bit mono WAV.
    fn tone_wav(path: &Path) {
        let rate = 22_050u32;
        let samples: Vec<i16> = (0..rate)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 8000.0) as i16
            })
            .collect();
        let data_len = samples.len() as u32 * 2;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data_len).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2).to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_len.to_le_bytes());
        for sample in samples {
            wav.extend(sample.to_le_bytes());
        }
        std::fs::write(path, wav).unwrap();
    }

    #[test]
    fn a_wav_becomes_a_flac_that_plays() {
        let folder = tempfile::tempdir().unwrap();
        let (wav, flac) = (folder.path().join("a.wav"), folder.path().join("a.flac"));
        tone_wav(&wav);
        assert!(!taken_as_is(&wav));
        convert(&wav, &flac).unwrap();
        assert!(taken_as_is(&flac));
        let decoded = rodio::Decoder::try_from(std::fs::File::open(&flac).unwrap()).unwrap();
        assert_eq!(decoded.sample_rate().get(), 22_050);
        assert_eq!(decoded.channels().get(), 1);
        let samples: Vec<f32> = decoded.collect();
        assert_eq!(samples.len(), 22_050);
        let peak = samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        assert!((0.2..0.3).contains(&peak), "peak {peak}");
    }

    #[test]
    fn something_that_isnt_audio_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let (text, flac) = (folder.path().join("a.wav"), folder.path().join("a.flac"));
        std::fs::write(&text, "not audio").unwrap();
        assert!(convert(&text, &flac).is_err());
    }
}
