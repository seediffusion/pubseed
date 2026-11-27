//! Pubseed's sounds, laid out the way Ramblio's are: app sounds for things
//! that happen anywhere, and short cues for a live stream's room. Each is a
//! file in the `sounds` folder beside the program, under a name such as
//! `app/new-audio.wav`, so anyone can swap one for a sound they like better by
//! saving theirs under the same name. A sound with no file is skipped.

use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Source};
use std::cell::RefCell;
use std::fs::File;
use std::path::PathBuf;

pub struct Sound {
    /// Its file's name without the extension, under the sounds folder.
    pub name: &'static str,
    /// What Settings calls it.
    pub label: &'static str,
    pub on_by_default: bool,
}

pub const SOUNDS: [Sound; 10] = [
    Sound { name: "app/new-notification", label: "New notification", on_by_default: true },
    Sound { name: "app/new-audio", label: "New audio", on_by_default: true },
    Sound { name: "app/live-alert", label: "A stream has gone live", on_by_default: true },
    Sound { name: "live/chat", label: "Chat message", on_by_default: true },
    Sound { name: "live/chat-sent", label: "Your chat message sent", on_by_default: true },
    Sound { name: "live/join", label: "Joined a stream", on_by_default: true },
    Sound { name: "live/leave", label: "Left a stream", on_by_default: true },
    Sound { name: "live/stream-ended", label: "Stream ended", on_by_default: true },
    // A busy stream's count changes all the time, so these start off.
    Sound { name: "live/listener-up", label: "Listener count went up", on_by_default: false },
    Sound { name: "live/listener-down", label: "Listener count went down", on_by_default: false },
];

/// The file types a sound can be.
const EXTENSIONS: [&str; 4] = ["wav", "ogg", "flac", "mp3"];

/// The sound's file, if it has one.
fn file(name: &str) -> Option<PathBuf> {
    let folder = std::env::current_exe().ok()?.with_file_name("sounds");
    EXTENSIONS
        .iter()
        .map(|extension| folder.join(format!("{name}.{extension}")))
        .find(|path| path.is_file())
}

thread_local! {
    /// The sounds' own output, so they don't touch the player's volume or
    /// speed. Opened when the first sound plays; `None` inside if it couldn't be.
    static OUTPUT: RefCell<Option<Option<MixerDeviceSink>>> = const { RefCell::new(None) };
}

/// Plays a sound at `volume` percent, alongside anything else playing.
pub fn play(name: &str, volume: u32) {
    let Some(decoded) = file(name)
        .and_then(|path| File::open(path).ok())
        .and_then(|file| Decoder::try_from(file).ok())
    else {
        return;
    };
    OUTPUT.with(|output| {
        let mut output = output.borrow_mut();
        let device = output.get_or_insert_with(|| DeviceSinkBuilder::open_default_sink().ok());
        if let Some(device) = device {
            device.mixer().add(decoded.amplify(volume as f32 / 100.0));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_in_the_repo_is_one_pubseed_knows() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sounds");
        for folder in std::fs::read_dir(&root).unwrap().flatten() {
            for entry in std::fs::read_dir(folder.path()).unwrap().flatten() {
                let path = entry.path();
                let name = format!(
                    "{}/{}",
                    folder.file_name().to_string_lossy(),
                    path.file_stem().unwrap().to_string_lossy()
                );
                assert!(SOUNDS.iter().any(|sound| sound.name == name), "{name} isn't used");
                assert!(Decoder::try_from(File::open(&path).unwrap()).is_ok(), "{name} won't decode");
            }
        }
    }
}
