//! Start/stop/error sounds, played with afplay so they never touch our audio streams.
//!
//! The start sound is a two-note rising chime generated here (macOS's Tink is a 100 ms click that
//! is easy to miss). Bluetooth headphones that have gone idle drop the first few hundred
//! milliseconds of new audio while the link wakes up, which swallowed Tink completely. So when the
//! default output is a Bluetooth device that isn't already playing something, the chime gets a
//! lead-in of inaudible noise (digital silence may not keep a headset's own gate open).

use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::devices::{SYSTEM_OBJECT, fourcc, property_u32};
use crate::util::write_atomic;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    Start,
    Stop,
    Error,
}

const RATE: u32 = 44_100;
/// Seconds; a typical idle Bluetooth wake-up clips 0.1-0.3 s.
const BT_LEAD_IN: f64 = 0.3;
/// Bump when the generated sound changes, so the cached file is rebuilt.
const VERSION: u32 = 1;

/// Play a sound without waiting for it. Problems are ignored: a sound must never break a dictation.
pub fn play(cache_dir: &Path, sound: Sound) {
    let path = match sound {
        Sound::Start => match cached_chime(cache_dir, idle_bluetooth_output()) {
            Ok(path) => path,
            Err(_) => return,
        },
        Sound::Stop => "/System/Library/Sounds/Pop.aiff".into(),
        Sound::Error => "/System/Library/Sounds/Basso.aiff".into(),
    };
    let player =
        Command::new("afplay").arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Ok(mut child) = player {
        // Someone has to wait for it, or it stays around as a zombie.
        let _ = std::thread::Builder::new().name("whisperer-sound".into()).spawn(move || child.wait());
    }
}

fn cached_chime(cache_dir: &Path, bluetooth: bool) -> std::io::Result<PathBuf> {
    let name = format!("start-v{VERSION}{}.wav", if bluetooth { "-bt" } else { "" });
    let path = cache_dir.join("sounds").join(name);
    if !path.exists() {
        let samples = start_chime(if bluetooth { BT_LEAD_IN } else { 0.0 });
        write_atomic(&path, &crate::audio::encode_wav(&samples, RATE))?;
    }
    Ok(path)
}

/// Two short rising notes (G5 then D6), ~0.4 s.
fn start_chime(lead_in: f64) -> Vec<i16> {
    let rate = f64::from(RATE);
    let note = |freq: f64, length: f64, decay: f64| {
        (0..(rate * length) as usize).map(move |i| {
            let t = i as f64 / rate;
            let tone = (TAU * freq * t).sin() + 0.25 * (2.0 * TAU * freq * t).sin();
            tone * (t / 0.004).min(1.0) * (-t / decay).exp()
        })
    };
    let gap = (rate * 0.09) as usize;
    let mut out = vec![0.0; gap + (rate * 0.32) as usize];
    out.iter_mut().zip(note(784.0, 0.12, 0.05)).for_each(|(o, s)| *o += s);
    out[gap..].iter_mut().zip(note(1175.0, 0.32, 0.09)).for_each(|(o, s)| *o += s);
    let peak = out.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    let gain = 10f64.powf(-4.0 / 20.0) / peak; // peak -4 dBFS
    // -66 dBFS noise from a small generator (xorshift): it only has to be inaudible and not silent.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let noise = (0..(rate * lead_in) as usize).map(|_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state as f64 / u64::MAX as f64 * 2.0 - 1.0) * 10f64.powf(-66.0 / 20.0)
    });
    noise.chain(out.iter().map(|s| s * gain)).map(|s| (s * 32767.0) as i16).collect()
}

/// Whether the default output is Bluetooth and nothing is playing on it.
fn idle_bluetooth_output() -> bool {
    let Some(device) = property_u32(SYSTEM_OBJECT, fourcc(b"dOut")).filter(|&d| d != 0) else { return false };
    let bluetooth = property_u32(device, fourcc(b"tran")).is_some_and(|t| t == fourcc(b"blue") || t == fourcc(b"blea"));
    bluetooth && property_u32(device, fourcc(b"gone")).unwrap_or(0) == 0 // "is running somewhere"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chime_is_audible_and_the_lead_in_is_not() {
        let peak = |s: &[i16]| s.iter().map(|v| v.unsigned_abs()).max().unwrap();
        let plain = start_chime(0.0);
        assert!((0.3..0.6).contains(&(plain.len() as f64 / f64::from(RATE))));
        assert!((20_000..21_000).contains(&peak(&plain)), "-4 dBFS: {}", peak(&plain));
        let bt = start_chime(BT_LEAD_IN);
        let lead = bt.len() - plain.len();
        assert_eq!(lead, (f64::from(RATE) * BT_LEAD_IN) as usize);
        assert!((1..=17).contains(&peak(&bt[..lead])), "quiet but not digital silence");
        assert_eq!(bt[lead..], plain);
    }

    #[test]
    fn cached_chime_writes_reuses_and_separates_bluetooth_variant() {
        let dir = tempfile::tempdir().unwrap();
        let plain_path = cached_chime(dir.path(), false).unwrap();
        assert_eq!(plain_path, dir.path().join("sounds").join(format!("start-v{VERSION}.wav")));
        let wav = std::fs::read(&plain_path).unwrap();
        let (samples, rate) = crate::audio::decode_wav(&wav).unwrap();
        assert_eq!(rate, RATE);
        assert_eq!(samples, start_chime(0.0));

        // Second call reuses the existing cached file without overwriting it.
        std::fs::write(&plain_path, b"sentinel").unwrap();
        assert_eq!(cached_chime(dir.path(), false).unwrap(), plain_path);
        assert_eq!(std::fs::read(&plain_path).unwrap(), b"sentinel");

        // Bluetooth variant uses a separate file with the lead-in.
        let bt_path = cached_chime(dir.path(), true).unwrap();
        assert_eq!(bt_path, dir.path().join("sounds").join(format!("start-v{VERSION}-bt.wav")));
        assert_ne!(bt_path, plain_path);
        let (bt_samples, bt_rate) = crate::audio::decode_wav(&std::fs::read(&bt_path).unwrap()).unwrap();
        assert_eq!(bt_rate, RATE);
        assert_eq!(bt_samples, start_chime(BT_LEAD_IN));
    }
}
