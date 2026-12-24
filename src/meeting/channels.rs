//! Which side of a call each diarized speaker is on, from how loud the two channels were.
//!
//! The microphone and the computer's audio are mixed before transcription, but their levels are
//! kept. Someone on the call is always audible in the computer's audio; someone in the room never
//! is. (The other way round proves nothing: loudspeakers leak into the mic.) A side is only named
//! when nearly all of the evidence agrees, else it is "unsure".

use std::collections::{BTreeMap, HashMap};

use super::Side;
use crate::openrouter::Segment;

pub const FRAME_S: f64 = 0.1; // one level per channel per frame
pub const SILENCE_DB: i8 = -127;

const ABOVE_NOISE_DB: f64 = 10.0; // speech is at least this much over the channel's noise floor…
const MIN_SPEECH_DB: f64 = -55.0; // …and over this; a "floor" above -35 is speech
const MAX_FLOOR_DB: f64 = -35.0;
// The call counts as speaking this long before and after its sound: pauses between words,
// and echo that reaches the mic late (reverb, Bluetooth loudspeakers).
const BEFORE: usize = 2; // frames
const AFTER: usize = 4; // frames
// Share of a turn during which the call was audible. In synthetic meetings (Dec 2026) turns from
// the call had 0.78 and up; long turns in the room, with "mm" and "right" from the call, up to 0.55.
const MAX_MIC_SHARE: f64 = 0.4;
const MIN_CALL_SHARE: f64 = 0.75;
const AGREE: f64 = 0.9; // share of the evidence that must point one way
const MIN_SPLIT_S: f64 = 3.0; // evidence each way before a speaker is taken for two people

/// dB per frame of each channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Levels {
    pub mic: Vec<i8>,
    pub system: Vec<i8>,
}

fn percentile_linear(vals: &[f64], q: f64) -> f64 {
    let mut sorted = vals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pos = (q / 100.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    sorted[lo] + (pos - lo as f64) * (sorted[hi] - sorted[lo])
}

fn active(db: &[i8]) -> Vec<bool> {
    let vals: Vec<f64> = db.iter().map(|&v| f64::from(v)).collect();
    let floor = percentile_linear(&vals, 10.0).min(MAX_FLOOR_DB);
    let thr = MIN_SPEECH_DB.max(floor + ABOVE_NOISE_DB);
    vals.into_iter().map(|v| v > thr).collect()
}

fn spread(active: &[bool]) -> Vec<bool> {
    let n = active.len();
    let mut out = active.to_vec();
    for d in 1..=AFTER {
        for i in d..n {
            out[i] |= active[i - d];
        }
    }
    for d in 1..=BEFORE {
        for i in 0..n.saturating_sub(d) {
            out[i] |= active[i + d];
        }
    }
    out
}

/// The segments, and the side of every speaker in them. A speaker with clear stretches on both
/// sides is two people the diarizer took for one: the mic part gets a new number.
pub fn attribute(segments: Vec<Segment>, levels: Option<&Levels>) -> (Vec<Segment>, BTreeMap<i64, Side>) {
    // Preserve first-appearance order so split speaker IDs match Python's dict.fromkeys order.
    let mut speakers = Vec::new();
    for seg in &segments {
        if !speakers.contains(&seg.speaker) {
            speakers.push(seg.speaker);
        }
    }
    let Some(levels) = levels.filter(|l| l.mic.len().min(l.system.len()) > AFTER) else {
        let sides = speakers.into_iter().map(|s| (s, Side::Unsure)).collect();
        return (segments, sides);
    };

    let mic = active(&levels.mic);
    let call = spread(&active(&levels.system));
    let n = mic.len().min(call.len());

    #[derive(Default)]
    struct Evidence {
        mic: f64,
        call: f64,
        unsure: f64,
    }
    let mut evidence: HashMap<i64, Evidence> = speakers.iter().map(|&s| (s, Evidence::default())).collect();
    let mut side_of = Vec::with_capacity(segments.len());

    for seg in &segments {
        let a = ((seg.start / FRAME_S).max(0.0) as usize).min(n);
        let b = (((seg.end / FRAME_S).ceil().max(0.0) as usize).max(a + 1)).min(n);
        let mut heard = 0usize;
        let mut call_frames = 0usize;
        for i in a..b {
            if call[i] {
                call_frames += 1;
                heard += 1;
            } else if mic[i] {
                heard += 1;
            }
        }
        let share = if heard > 0 { call_frames as f64 / heard as f64 } else { 0.5 };
        let side = if share <= MAX_MIC_SHARE {
            Side::Mic
        } else if share >= MIN_CALL_SHARE {
            Side::Call
        } else {
            Side::Unsure
        };
        side_of.push(side);
        if let Some(ev) = evidence.get_mut(&seg.speaker) {
            let secs = heard as f64 * FRAME_S;
            match side {
                Side::Mic => ev.mic += secs,
                Side::Call => ev.call += secs,
                Side::Unsure => ev.unsure += secs,
            }
        }
    }

    let max_speaker = speakers.iter().copied().max().unwrap_or(0);
    let mut sides = BTreeMap::new();
    let mut split: HashMap<i64, i64> = HashMap::new();

    for &s in &speakers {
        let e = &evidence[&s];
        if e.mic > 0.0 && e.mic >= AGREE * (e.mic + e.call) && e.mic >= e.unsure {
            sides.insert(s, Side::Mic);
        } else if e.call > 0.0 && e.call >= AGREE * (e.call + e.mic) && e.call >= e.unsure {
            sides.insert(s, Side::Call);
        } else if e.mic.min(e.call) >= MIN_SPLIT_S {
            let new_id = max_speaker + 1 + split.len() as i64;
            split.insert(s, new_id);
            sides.insert(s, Side::Call);
            sides.insert(new_id, Side::Mic);
        } else {
            sides.insert(s, Side::Unsure);
        }
    }

    let out = segments
        .into_iter()
        .zip(side_of)
        .map(|(mut seg, side)| {
            if side == Side::Mic
                && let Some(&new_id) = split.get(&seg.speaker)
            {
                seg.speaker = new_id;
            }
            seg
        })
        .collect();

    (out, sides)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEECH: i8 = -22;
    const LEAK: i8 = -34;
    const ROOM: i8 = -60;
    const SILENT: i8 = -127;

    fn seg(start: f64, end: f64, speaker: i64, text: &str) -> Segment {
        Segment { start, end, speaker, text: text.to_string() }
    }

    fn levels(mic: &[(f64, i8)], system: &[(f64, i8)]) -> Levels {
        let row = |runs: &[(f64, i8)]| -> Vec<i8> {
            runs.iter().flat_map(|&(s, db)| std::iter::repeat_n(db, (s * 10.0) as usize)).collect()
        };
        Levels { mic: row(mic), system: row(system) }
    }

    // 0-10 s: someone in the room; 10-20 s: someone on the call, leaking into the mic; 20-25 s: silence
    fn two() -> Levels {
        levels(&[(10.0, SPEECH), (10.0, LEAK), (5.0, ROOM)], &[(10.0, SILENT), (10.0, SPEECH), (5.0, SILENT)])
    }

    #[test]
    fn sides_from_levels() {
        let segs = vec![seg(0.5, 9.5, 0, "a"), seg(10.5, 19.5, 1, "b")];
        let (out, sides) = attribute(segs.clone(), Some(&two()));
        assert_eq!(out, segs);
        assert_eq!(sides, BTreeMap::from([(0, Side::Mic), (1, Side::Call)]));
    }

    #[test]
    fn talking_over_each_other_is_unsure() {
        let both =
            levels(&[(5.0, SPEECH), (10.0, SPEECH), (10.0, ROOM)], &[(8.0, SILENT), (4.0, SPEECH), (13.0, SILENT)]);
        let (_, sides) = attribute(vec![seg(5.0, 15.0, 0, "a")], Some(&both));
        assert_eq!(sides, BTreeMap::from([(0, Side::Unsure)]));
    }

    #[test]
    fn speaker_the_diarizer_mixed_is_split_by_channel() {
        let segs = vec![seg(0.5, 9.5, 0, "mine"), seg(10.5, 19.5, 0, "theirs")];
        let (out, sides) = attribute(segs, Some(&two()));
        let pairs: Vec<(i64, &str)> = out.iter().map(|s| (s.speaker, s.text.as_str())).collect();
        assert_eq!(pairs, vec![(1, "mine"), (0, "theirs")]);
        assert_eq!(sides, BTreeMap::from([(0, Side::Call), (1, Side::Mic)]));
    }

    #[test]
    fn brief_crosstalk_does_not_split_a_speaker() {
        let lv = levels(&[(30.0, SPEECH), (5.0, ROOM)], &[(28.0, SILENT), (1.0, SPEECH), (6.0, SILENT)]);
        let segs = vec![seg(0.0, 27.0, 0, "long"), seg(28.0, 29.0, 0, "yes")];
        let (out, sides) = attribute(segs.clone(), Some(&lv));
        assert_eq!(out, segs);
        assert_eq!(sides, BTreeMap::from([(0, Side::Mic)]));
    }

    #[test]
    fn constant_line_noise_is_not_speech() {
        let lv = levels(&[(10.0, SPEECH), (10.0, LEAK), (5.0, ROOM)], &[(10.0, -42), (10.0, SPEECH), (5.0, -42)]);
        let (_, sides) = attribute(vec![seg(0.5, 9.5, 0, "a"), seg(10.5, 19.5, 1, "b")], Some(&lv));
        assert_eq!(sides, BTreeMap::from([(0, Side::Mic), (1, Side::Call)]));
    }

    #[test]
    fn without_levels_or_too_short_everyone_is_unsure() {
        let segs = vec![seg(0.0, 1.0, 0, "a"), seg(1.0, 2.0, 3, "b")];
        let (out, sides) = attribute(segs.clone(), None);
        assert_eq!(out, segs);
        assert_eq!(sides, BTreeMap::from([(0, Side::Unsure), (3, Side::Unsure)]));

        let short = Levels { mic: vec![SPEECH; 4], system: vec![SILENT; 4] };
        let (_, sides2) = attribute(segs, Some(&short));
        assert_eq!(sides2, BTreeMap::from([(0, Side::Unsure), (3, Side::Unsure)]));
    }

    #[test]
    fn long_turn_with_backchannels_is_still_on_the_mic() {
        // 20 s of talk with "mm" and "right" from the call over it, 5.8 s of it once spread
        let lv = levels(
            &[(20.0, SPEECH), (5.0, ROOM)],
            &[(5.0, SILENT), (2.0, SPEECH), (6.0, SILENT), (2.0, SPEECH), (10.0, SILENT)],
        );
        let (_, sides) = attribute(vec![seg(0.0, 20.0, 0, "a")], Some(&lv));
        assert_eq!(sides, BTreeMap::from([(0, Side::Mic)]));
    }

    #[test]
    fn empty_segments_and_out_of_bounds_timestamps_do_not_panic() {
        assert_eq!(attribute(vec![], Some(&two())), (vec![], BTreeMap::new()));
        let segs = vec![seg(-1.0, 0.2, 0, "neg"), seg(24.0, 99.0, 1, "past_end")];
        let (out, sides) = attribute(segs.clone(), Some(&two()));
        assert_eq!(out.len(), 2);
        assert_eq!(sides[&0], Side::Mic);
        assert_eq!(sides[&1], Side::Unsure);
    }
}
