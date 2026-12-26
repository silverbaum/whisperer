//! Who is who in a recorded meeting: the names and "You" shown instead of "Speaker N", and what
//! helps to tell the speakers apart. No capture or network code, so the dashboard can use it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::speakers::{self, Gap, words};
use super::store::{ChunkStatus, Meeting, save_meta};
use super::{Chunks, Pair, Side, Sides};
use crate::util::write_atomic;

static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\*\*[^*\n]+\*\* \(\d[\d:]*\)").expect("valid regex"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+").expect("valid regex"));

pub const MAX_NAME: usize = 40;

#[derive(Clone, Debug, PartialEq)]
pub struct Voice {
    /// "Speaker N"
    pub label: String,
    pub seconds: f64,
    pub sides: BTreeSet<Side>,
    /// (offset in the meeting, text)
    pub samples: Vec<(f64, String)>,
}

/// The transcribed chunks.
pub fn segments(meeting: &Meeting) -> Chunks {
    meeting.chunks.iter().filter(|c| c.status == ChunkStatus::Done).map(|c| (c.index, c.segments.clone())).collect()
}

pub fn sides(meeting: &Meeting) -> Sides {
    meeting.chunks.iter().flat_map(|c| c.sides.iter().map(|(&s, &side)| ((c.index, s), side))).collect()
}

pub fn mapping(meeting: &Meeting) -> HashMap<Pair, String> {
    let mut out = HashMap::new();
    for c in meeting.chunks.iter().filter(|c| c.status == ChunkStatus::Done) {
        for seg in &c.segments {
            let who = meeting
                .speaker(c.index, seg.speaker)
                .map_or_else(|| format!("Speaker c{}-{}", c.index, seg.speaker), str::to_owned);
            out.insert((c.index, seg.speaker), who);
        }
    }
    out
}

/// transcript.md (uncleaned) from the chunks in meta and the stored speaker map.
pub fn render(meeting: &Meeting) -> String {
    let offsets = meeting.chunks.iter().map(|c| (c.index, c.offset_s)).collect();
    let gaps: Vec<Gap> = meeting
        .chunks
        .iter()
        .filter(|c| c.status != ChunkStatus::Done)
        .map(|c| Gap { index: c.index, offset_s: c.offset_s, duration_s: c.duration_s })
        .collect();
    speakers::render(&segments(meeting), &mapping(meeting), &offsets, &gaps, meeting.you.as_deref(), &meeting.names)
}

pub fn shown(meeting: &Meeting, label: &str) -> String {
    super::speakers::shown(label, meeting.you.as_deref(), &meeting.names).to_string()
}

/// The numbers in a label, for ordering "Speaker 2" before "Speaker 10".
fn order(label: &str) -> Vec<u64> {
    NUMBER.find_iter(label).map(|m| m.as_str().parse().unwrap_or(u64::MAX)).collect()
}

/// Every speaker with the longest things they said, in the order they were said.
pub fn voices(meeting: &Meeting, samples: usize) -> Vec<Voice> {
    let mut found: Vec<Voice> = vec![];
    for c in meeting.chunks.iter().filter(|c| c.status == ChunkStatus::Done) {
        for seg in &c.segments {
            let Some(who) = meeting.speaker(c.index, seg.speaker).filter(|who| !who.is_empty()) else { continue };
            let at = match found.iter().position(|v| v.label == who) {
                Some(at) => at,
                None => {
                    found.push(Voice { label: who.to_owned(), seconds: 0.0, sides: BTreeSet::new(), samples: vec![] });
                    found.len() - 1
                }
            };
            let v = &mut found[at];
            v.seconds += seg.end - seg.start;
            v.sides.insert(c.sides.get(&seg.speaker).copied().unwrap_or(Side::Unsure));
            v.samples.push((c.offset_s + seg.start, words(&seg.text).collect::<Vec<_>>().join(" ")));
        }
    }
    for v in &mut found {
        v.samples.sort_by_key(|s| std::cmp::Reverse(s.1.chars().count()));
        v.samples.truncate(samples);
        v.samples.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    }
    found.sort_by_key(|v| order(&v.label));
    found
}

/// A name that can stand in a transcript's `**name** (00:00)` line.
pub fn clean_name(name: &str) -> String {
    let one_line = words(&name.replace('*', " ")).collect::<Vec<_>>().join(" ");
    one_line.chars().take(MAX_NAME).collect::<String>().trim_matches(speakers::is_space).to_owned()
}

/// Store who is who and put it in transcript.md, whose cleaned text stays. Ok(false) if that was
/// edited by hand, so its speaker lines no longer match and were left alone. The caller holds the
/// meeting's lock. After an error `meeting` is as it was.
pub fn assign(meeting: &mut Meeting, you: Option<Vec<String>>, names: &BTreeMap<String, String>) -> io::Result<bool> {
    let mut changed = meeting.clone();
    changed.you = you;
    changed.names = names
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), clean_name(v))).filter(|(k, n)| !n.is_empty() && n != k))
        .collect();
    let headers: Vec<String> = HEADER.find_iter(&render(&changed)).map(|m| m.as_str().to_owned()).collect();
    let text = std::fs::read_to_string(changed.transcript_path())?;
    let matches = HEADER.find_iter(&text).count() == headers.len();
    if matches {
        let mut headers = headers.into_iter();
        let swapped = HEADER.replace_all(&text, |_: &Captures| headers.next().unwrap_or_default());
        write_atomic(&changed.transcript_path(), swapped.as_bytes())?;
    }
    if let Err(e) = save_meta(&changed) {
        if matches {
            let _ = write_atomic(&changed.transcript_path(), text.as_bytes());
        }
        return Err(e);
    }
    *meeting = changed;
    Ok(matches)
}

/// After the speakers were numbered again: the user's names and "You" follow the (chunk, speaker)
/// pairs they were given to. `before` is the old `meeting.speakers`.
pub fn carry_over(meeting: &mut Meeting, before: &[(String, String)]) {
    let after: HashMap<&str, &str> = meeting.speakers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let you = meeting.you.as_ref().map(|you| {
        let carried: BTreeSet<&str> = before
            .iter()
            .filter(|(_, who)| you.contains(who))
            .filter_map(|(pair, _)| after.get(pair.as_str()).copied())
            .collect();
        carried.into_iter().map(str::to_owned).collect::<Vec<String>>()
    });
    let mut names = BTreeMap::new();
    for (pair, who) in before {
        if let (Some(name), Some(now)) = (meeting.names.get(who), after.get(pair.as_str())) {
            names.entry((*now).to_owned()).or_insert_with(|| name.clone());
        }
    }
    meeting.you = you;
    meeting.names = names;
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::NaiveDate;

    use super::*;
    use crate::config::Config;
    use crate::meeting::store::{self, ChunkMeta};
    use crate::openrouter::Segment;

    fn seg(start: f64, end: f64, speaker: i64, text: &str) -> Segment {
        Segment { start, end, speaker, text: text.into() }
    }

    fn chunk(
        index: i64,
        offset_s: f64,
        status: ChunkStatus,
        segments: Vec<Segment>,
        sides: &[(i64, Side)],
    ) -> ChunkMeta {
        ChunkMeta {
            index,
            offset_s,
            duration_s: 60.0,
            status,
            error: None,
            segments,
            sides: sides.iter().copied().collect(),
        }
    }

    fn meeting(dir: &tempfile::TempDir, chunks: Vec<ChunkMeta>, speakers: &[(&str, &str)]) -> Meeting {
        let paths = Config::for_test(dir.path()).paths;
        let at = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap().and_hms_opt(10, 0, 0).unwrap();
        let mut m = store::create(&paths, at, None, "m", "s").unwrap();
        m.chunks = chunks;
        m.speakers = speakers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        m
    }

    fn two_speakers(dir: &tempfile::TempDir) -> Meeting {
        let chunks = vec![
            chunk(
                1,
                0.0,
                ChunkStatus::Done,
                vec![seg(0.0, 5.0, 0, "hello"), seg(5.0, 8.0, 1, "hi there")],
                &[(0, Side::Mic), (1, Side::Call)],
            ),
            chunk(2, 60.0, ChunkStatus::Failed, vec![], &[]),
            chunk(3, 120.0, ChunkStatus::Done, vec![seg(1.0, 4.0, 0, "bye")], &[]),
        ];
        meeting(dir, chunks, &[("c1:0", "Speaker 1"), ("c1:1", "Speaker 2"), ("c3:0", "Speaker 1")])
    }

    #[test]
    fn only_done_chunks_have_segments_and_every_stored_side_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let m = two_speakers(&dir);
        assert_eq!(segments(&m).keys().copied().collect::<Vec<_>>(), [1, 3]);
        assert_eq!(sides(&m), Sides::from([((1, 0), Side::Mic), ((1, 1), Side::Call)]));
    }

    #[test]
    fn a_pair_without_a_stored_speaker_gets_its_own_label() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        m.speakers.retain(|(k, _)| k != "c3:0");
        let got = mapping(&m);
        assert_eq!((got[&(1, 1)].as_str(), got[&(3, 0)].as_str()), ("Speaker 2", "Speaker c3-0"));
    }

    #[test]
    fn render_uses_the_speaker_map_names_you_and_marks_unfinished_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        m.you = Some(vec!["Speaker 1".into()]);
        m.names.insert("Speaker 2".into(), "Anna".into());
        assert_eq!(
            render(&m),
            "# Meeting transcript\n\n**You** (00:00) hello\n**Anna** (00:05) hi there\n\n\
             *[01:00–02:00 not transcribed — run `whisperer meetings finalize N`]*\n\n**You** (02:01) bye\n"
        );
        assert_eq!(shown(&m, "Speaker 1"), "You");
        assert_eq!(shown(&m, "Speaker 2"), "Anna");
    }

    #[test]
    fn voices_keep_the_longest_things_in_the_order_said_and_sort_by_number() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = vec![chunk(
            1,
            100.0,
            ChunkStatus::Done,
            vec![
                seg(0.0, 2.0, 0, "short"),
                seg(3.0, 6.0, 0, "  a  much\n longer thing "),
                seg(7.0, 9.0, 0, "the longest thing of all three"),
                seg(10.0, 12.0, 1, "x"),
                seg(13.0, 14.0, 2, "nobody labelled me"),
            ],
            &[(0, Side::Mic)],
        )];
        let m = meeting(&dir, chunks, &[("c1:0", "Speaker 10"), ("c1:1", "Speaker 2")]);
        let got = voices(&m, 2);
        assert_eq!(got.iter().map(|v| v.label.as_str()).collect::<Vec<_>>(), ["Speaker 2", "Speaker 10"]);
        let ten = &got[1];
        assert_eq!(ten.seconds, 7.0);
        assert_eq!(ten.sides, BTreeSet::from([Side::Mic]));
        assert_eq!(
            ten.samples,
            [(103.0, "a much longer thing".to_string()), (107.0, "the longest thing of all three".to_string())]
        );
        assert_eq!(got[0].sides, BTreeSet::from([Side::Unsure])); // no side was stored for it
    }

    #[test]
    fn a_name_fits_on_a_header_line() {
        assert_eq!(clean_name("  **Anna**\n  Virtanen "), "Anna Virtanen");
        assert_eq!(clean_name("***"), "");
        assert_eq!(clean_name(&"ä".repeat(60)).chars().count(), MAX_NAME);
        assert_eq!(clean_name(&format!("{} x", "a".repeat(39))), "a".repeat(39)); // the cut leaves a space, which goes
    }

    const CLEANED: &str = "# Meeting transcript\n\n**Speaker 1** (00:00) Hello.\n**Speaker 2** (00:05) Hi there!\n\n\
                           *[01:00–02:00 not transcribed — run `whisperer meetings finalize N`]*\n\n**Speaker 1** (02:01) Bye.\n";

    #[test]
    fn assign_renames_the_headers_and_keeps_the_cleaned_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        fs::write(m.transcript_path(), CLEANED).unwrap();
        let names = BTreeMap::from([
            ("Speaker 2".to_string(), " **Anna** ".to_string()),
            ("Speaker 1".to_string(), "Speaker 1".to_string()), // the same as its label
            ("Speaker 3".to_string(), "   ".to_string()),
        ]);
        assert!(assign(&mut m, Some(vec!["Speaker 1".into()]), &names).unwrap());
        assert_eq!(
            fs::read_to_string(m.transcript_path()).unwrap(),
            CLEANED.replace("**Speaker 1**", "**You**").replace("**Speaker 2**", "**Anna**")
        );
        assert_eq!(m.names, BTreeMap::from([("Speaker 2".to_string(), "Anna".to_string())]));
        let again = store::load_meta(&m.path).unwrap();
        assert_eq!((again.you, again.names), (Some(vec!["Speaker 1".to_string()]), m.names.clone()));
        // And back to the labels.
        assert!(assign(&mut m, None, &BTreeMap::new()).unwrap());
        assert_eq!(fs::read_to_string(m.transcript_path()).unwrap(), CLEANED);
    }

    #[test]
    fn a_transcript_edited_by_hand_is_left_alone_but_the_choice_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        let edited = CLEANED.replace("**Speaker 2** (00:05) Hi there!\n", "");
        fs::write(m.transcript_path(), &edited).unwrap();
        let names = BTreeMap::from([("Speaker 2".to_string(), "Anna".to_string())]);
        assert!(!assign(&mut m, Some(vec![]), &names).unwrap());
        assert_eq!(fs::read_to_string(m.transcript_path()).unwrap(), edited);
        let again = store::load_meta(&m.path).unwrap();
        assert_eq!((again.you, again.names["Speaker 2"].as_str()), (Some(vec![]), "Anna"));
    }

    #[test]
    fn assign_that_fails_changes_nothing_in_the_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        m.you = Some(vec!["Speaker 2".into()]);
        m.names = BTreeMap::from([("Speaker 1".to_string(), "Anna".to_string())]);
        let before = m.clone();
        let names = BTreeMap::from([("Speaker 2".to_string(), "Ben".to_string())]);
        // No transcript.md.
        assert!(assign(&mut m, Some(vec!["Speaker 1".into()]), &names).is_err());
        assert_eq!(m, before);
        // A meta.json that can't be replaced.
        fs::write(m.transcript_path(), CLEANED).unwrap();
        fs::remove_file(m.path.join("meta.json")).unwrap();
        fs::create_dir_all(m.path.join("meta.json").join("not empty")).unwrap();
        assert!(assign(&mut m, Some(vec!["Speaker 1".into()]), &names).is_err());
        assert_eq!(m, before);
        assert_eq!(fs::read_to_string(m.transcript_path()).unwrap(), CLEANED);
    }

    #[test]
    fn names_and_you_follow_their_pairs_when_the_speakers_are_numbered_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = two_speakers(&dir);
        m.you = Some(vec!["Speaker 2".into()]);
        m.names = BTreeMap::from([
            ("Speaker 1".to_string(), "Anna".to_string()),
            ("Speaker 3".to_string(), "Gone".to_string()),
        ]);
        let before = vec![
            ("c1:0".to_string(), "Speaker 1".to_string()),
            ("c1:1".to_string(), "Speaker 2".to_string()),
            ("c3:0".to_string(), "Speaker 1".to_string()),
            ("c4:0".to_string(), "Speaker 3".to_string()), // its chunk is no longer there
        ];
        // Now the people are numbered the other way round, and "Speaker 10" sorts before "Speaker 2".
        m.speakers = vec![
            ("c1:0".into(), "Speaker 2".into()),
            ("c1:1".into(), "Speaker 10".into()),
            ("c3:0".into(), "Speaker 2".into()),
        ];
        carry_over(&mut m, &before);
        assert_eq!(m.you, Some(vec!["Speaker 10".to_string()]));
        assert_eq!(m.names, BTreeMap::from([("Speaker 2".to_string(), "Anna".to_string())]));
        // Nobody known stays nobody known; "none of them" stays none.
        m.you = None;
        carry_over(&mut m, &before);
        assert_eq!(m.you, None);
        m.you = Some(vec![]);
        carry_over(&mut m, &before);
        assert_eq!(m.you, Some(vec![]));
    }
}
