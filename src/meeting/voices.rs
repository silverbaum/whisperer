//! Recognise the same person across chunks by voice.
//!
//! Every chunk is diarized on its own, so its speaker numbers mean nothing elsewhere. For a "roll
//! call", short clips of every (chunk, local speaker) are put into one recording and that is
//! diarized: clips that get the same number are the same voice. Its cost hardly depends on the
//! length of the meeting, and it works where the words give nothing away.
//!
//! One roll call sometimes takes two similar voices for one, so there are several, in different
//! orders, and what the chunks themselves say has the last word: two people the diarizer told
//! apart within a chunk are never merged.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{Chunks, Pair, Side, Sides};
use crate::audio;
use crate::openrouter::{ApiError, DiarizeRequest, Remote, Segment, Usage};

const RATE: u32 = 16000;
const RATE_F: f64 = 16000.0;
const ROLL_CALLS: usize = 3;
const CLIP_S: f64 = 4.0; // the longest clip
const PER_SPEAKER_S: f64 = 8.0; // the most of one local speaker
const MAX_TOTAL_S: f64 = 600.0; // with very many local speakers, everyone gets less
const MIN_CLIP_S: f64 = 0.25;
const GAP_S: f64 = 0.6;
const SAME: f64 = 0.35; // clips heard as one voice at least this often are one person
const APART_S: f64 = 5.0; // someone who spoke less may be a stray piece of another speaker of the chunk

type CallShares = HashMap<Pair, HashMap<i64, f64>>;

/// Same formula as `openrouter::usage_cost` (kept local while `openrouter.rs` is a skeleton).
fn usage_cost(usage: &Usage) -> f64 {
    let Some(c) = usage.get("cost").and_then(|v| v.as_f64()) else {
        return 0.0;
    };
    let byok = usage.get("is_byok").and_then(|v| v.as_bool()).unwrap_or(false);
    let upstream = if byok {
        usage.get("cost_details").and_then(|d| d.get("upstream_inference_cost")).and_then(|v| v.as_f64()).unwrap_or(0.0)
    } else {
        0.0
    };
    c + upstream
}

/// Deterministic Fisher-Yates shuffle (SplitMix64): different order per roll call.
fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for i in (1..items.len()).rev() {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        items.swap(i, (z as usize) % (i + 1));
    }
}

/// The middle of each speaker's longest turns, away from where others may talk over them.
fn extract_clips(chunks: &Chunks, pairs: &[Pair], load: &dyn Fn(i64) -> Option<Vec<f32>>) -> Vec<(Pair, Vec<f32>)> {
    let mut turns: HashMap<Pair, Vec<&Segment>> = HashMap::new();
    for (&c, segs) in chunks {
        for s in segs {
            turns.entry((c, s.speaker)).or_default().push(s);
        }
    }
    let each = PER_SPEAKER_S.min(MAX_TOTAL_S / turns.len().max(1) as f64);
    let mut clips = Vec::new();
    for &c in chunks.keys() {
        let Some(samples) = load(c) else {
            continue;
        };
        for &pair in pairs.iter().filter(|p| p.0 == c) {
            let Some(pair_turns) = turns.get(&pair) else {
                continue;
            };
            let mut sorted = pair_turns.clone();
            sorted.sort_by(|a, b| (a.start - a.end).total_cmp(&(b.start - b.end)));
            let mut left = each;
            for s in sorted {
                let length = (s.end - s.start).min(CLIP_S).min(left);
                if length < MIN_CLIP_S && left < each {
                    break;
                }
                let middle = (s.start + s.end) / 2.0;
                let a = (((middle - length / 2.0).max(0.0)) * RATE_F) as usize;
                let b = (((middle + length / 2.0).max(0.0)) * RATE_F) as usize;
                let a = a.min(samples.len());
                let b = b.min(samples.len()).max(a);
                if b > a {
                    clips.push((pair, samples[a..b].to_vec()));
                    left -= length;
                }
            }
        }
    }
    clips
}

/// ({pair: {voice: share of its clips}}, cost).
fn roll_call(
    clips: &[(Pair, Vec<f32>)],
    remote: &dyn Remote,
    request: &DiarizeRequest,
) -> Result<(CallShares, f64), ApiError> {
    let gap_len = (GAP_S * RATE_F) as usize;
    let total_len: usize = clips.iter().map(|(_, c)| c.len() + gap_len).sum();
    let mut recording = Vec::with_capacity(total_len);
    for (_, clip) in clips {
        recording.extend(audio::to_i16(clip));
        recording.resize(recording.len() + gap_len, 0);
    }
    let flac = audio::encode(&recording, RATE, "flac").map_err(|e| ApiError::new(e.to_string()))?;
    let result = remote.transcribe_diarized(&flac, request)?;

    let mut heard: HashMap<Pair, HashMap<i64, f64>> = HashMap::new();
    let mut at = 0.0;
    for (pair, clip) in clips {
        let end = at + clip.len() as f64 / RATE_F;
        for s in &result.segments {
            let shared = end.min(s.end) - at.max(s.start);
            if shared > 0.0 {
                *heard.entry(*pair).or_default().entry(s.speaker).or_insert(0.0) += shared;
            }
        }
        at = end + GAP_S;
    }
    let shares = heard
        .into_iter()
        .map(|(p, votes)| {
            let total: f64 = votes.values().sum();
            let norm = votes.into_iter().map(|(v, x)| (v, x / total)).collect();
            (p, norm)
        })
        .collect();
    Ok((shares, usage_cost(&result.usage)))
}

/// Merge the most alike groups first (average linkage) until none are alike enough.
fn cluster(pairs: &[Pair], talk: &HashMap<Pair, f64>, sides: &Sides, calls: &[CallShares]) -> Vec<Vec<Pair>> {
    let n = pairs.len();
    let mut alike = vec![vec![0.0; n]; n];
    let mut seen = vec![vec![0.0; n]; n];

    for call in calls {
        for (i, pi) in pairs.iter().enumerate() {
            let Some(si) = call.get(pi) else {
                continue;
            };
            for (j, pj) in pairs.iter().enumerate() {
                let Some(sj) = call.get(pj) else {
                    continue;
                };
                let dot: f64 = si.iter().map(|(v, &w)| w * sj.get(v).copied().unwrap_or(0.0)).sum();
                alike[i][j] += dot;
                seen[i][j] += 1.0;
            }
        }
    }

    let spoke: Vec<f64> = pairs.iter().map(|p| talk[p].min(PER_SPEAKER_S)).collect();
    let mut weight = vec![vec![0.0; n]; n];
    let mut total = vec![vec![0.0; n]; n];
    let mut apart = vec![vec![false; n]; n];

    for i in 0..n {
        for j in 0..n {
            if seen[i][j] > 0.0 {
                let a = alike[i][j] / seen[i][j];
                let w = spoke[i].min(spoke[j]);
                weight[i][j] = w;
                total[i][j] = a * w;
            }
            if i != j {
                let (p, q) = (pairs[i], pairs[j]);
                let opposite_sides = matches!(
                    (sides.get(&p), sides.get(&q)),
                    (Some(Side::Mic), Some(Side::Call)) | (Some(Side::Call), Some(Side::Mic))
                );
                let same_chunk_distinct = p.0 == q.0 && talk[&p].min(talk[&q]) >= APART_S;
                apart[i][j] = opposite_sides || same_chunk_distinct;
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<Pair>> = pairs.iter().enumerate().map(|(i, &p)| (i, vec![p])).collect();
    while groups.len() > 1 {
        let ids: Vec<usize> = groups.keys().copied().collect();
        let mut best_score = 0.0;
        let mut best: Option<(usize, usize)> = None;
        for &i in &ids {
            for &j in &ids {
                if i == j || apart[i][j] || weight[i][j] <= 0.0 {
                    continue;
                }
                let score = total[i][j] / weight[i][j];
                if score > best_score {
                    best_score = score;
                    best = Some((i, j));
                }
            }
        }
        let Some((i, j)) = best.filter(|_| best_score >= SAME) else {
            break;
        };
        if let Some(gj) = groups.remove(&j)
            && let Some(gi) = groups.get_mut(&i)
        {
            gi.extend(gj);
        }
        for k in 0..n {
            total[i][k] += total[j][k];
            weight[i][k] += weight[j][k];
            apart[i][k] |= apart[j][k];
        }
        for k in 0..n {
            total[k][i] += total[k][j];
            weight[k][i] += weight[k][j];
            apart[k][i] |= apart[k][j];
        }
    }

    // Too short to be heard in any roll call: the one person not yet in that chunk, if there is one.
    let heard_any = |p: &Pair| calls.iter().any(|c| c.contains_key(p));
    let unheard: Vec<usize> =
        groups.iter().filter(|(_, g)| g.len() == 1 && !heard_any(&g[0])).map(|(&i, _)| i).collect();
    for i in unheard {
        let Some(g) = groups.get(&i) else {
            continue;
        };
        let pair = g[0];
        let left: Vec<usize> = groups
            .iter()
            .filter(|&(&k, gk)| k != i && gk.iter().all(|p| p.0 != pair.0) && !apart[i][k] && gk.iter().any(heard_any))
            .map(|(&k, _)| k)
            .collect();
        if left.len() == 1
            && let Some(gi) = groups.remove(&i)
            && let Some(target) = groups.get_mut(&left[0])
        {
            target.extend(gi);
        }
    }

    groups.into_values().collect()
}

/// Each (chunk, speaker)'s voice as a group number, and the cost. `load` gives a chunk's 16 kHz
/// samples. Err if no roll call succeeded.
pub fn match_voices(
    chunks: &Chunks,
    load: &dyn Fn(i64) -> Option<Vec<f32>>,
    sides: &Sides,
    remote: &dyn Remote,
    request: &DiarizeRequest,
) -> Result<(HashMap<Pair, usize>, f64), ApiError> {
    let mut talk: HashMap<Pair, f64> = HashMap::new();
    let mut pairs = Vec::new();
    for (&c, segs) in chunks {
        for s in segs {
            let pair = (c, s.speaker);
            if let Some(dur) = talk.get_mut(&pair) {
                *dur += s.end - s.start;
            } else {
                talk.insert(pair, s.end - s.start);
                pairs.push(pair);
            }
        }
    }
    let distinct_chunks: HashSet<i64> = pairs.iter().map(|&(c, _)| c).collect();
    if distinct_chunks.len() < 2 {
        // Numbered together already.
        return Ok((pairs.into_iter().enumerate().map(|(i, p)| (p, i)).collect(), 0.0));
    }

    let clips = extract_clips(chunks, &pairs, load);
    if clips.is_empty() {
        return Err(ApiError::new("the meeting's audio is missing"));
    }

    let mut calls = Vec::new();
    let mut cost = 0.0;
    let mut last_error: Option<ApiError> = None;
    for i in 0..ROLL_CALLS {
        let mut order = clips.clone();
        shuffle(&mut order, i as u64); // a voice must not be recognised by its neighbours
        match roll_call(&order, remote, request) {
            Ok((call, paid)) => {
                calls.push(call);
                cost += paid;
            }
            Err(e) => last_error = Some(e),
        }
    }
    if calls.is_empty() {
        return Err(last_error.unwrap_or_else(|| ApiError::new("no roll call succeeded")));
    }

    let mapping = cluster(&pairs, &talk, sides, &calls)
        .into_iter()
        .enumerate()
        .flat_map(|(i, group)| group.into_iter().map(move |p| (p, i)))
        .collect();
    Ok((mapping, cost))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::Diarized;
    use serde_json::json;
    use std::sync::Mutex;

    const A: f32 = 0.1;
    const B: f32 = 0.2;
    const C: f32 = 0.3;

    /// Each chunk: [(local speaker, voice amplitude, seconds), …] -> (chunks, audio by chunk).
    fn meeting(spec: &[&[(i64, f32, f64)]]) -> (Chunks, HashMap<i64, Vec<f32>>) {
        let mut segs = Chunks::new();
        let mut sound = HashMap::new();
        for (idx, turns) in spec.iter().enumerate() {
            let c = (idx + 1) as i64;
            let mut at = 0.0;
            let mut parts = Vec::new();
            let mut c_segs = Vec::new();
            for &(speaker, voice, seconds) in *turns {
                c_segs.push(Segment { start: at, end: at + seconds, speaker, text: "text".into() });
                parts.resize(parts.len() + (seconds * RATE_F) as usize, voice);
                at += seconds;
            }
            segs.insert(c, c_segs);
            sound.insert(c, parts);
        }
        (segs, sound)
    }

    struct FakeDiarizer<F> {
        name: F,
        min_dur_s: f64,
        fail_until: usize,
        always_fail: bool,
        requests: Mutex<Vec<DiarizeRequest>>,
        durations: Mutex<Vec<f64>>,
        orders: Mutex<Vec<Vec<i64>>>,
    }

    impl<F> FakeDiarizer<F>
    where
        F: Fn(f64, usize) -> Option<i64> + Send + Sync,
    {
        fn new(name: F) -> Self {
            FakeDiarizer {
                name,
                min_dur_s: 0.0,
                fail_until: 0,
                always_fail: false,
                requests: Mutex::new(Vec::new()),
                durations: Mutex::new(Vec::new()),
                orders: Mutex::new(Vec::new()),
            }
        }
    }

    impl<F> Remote for FakeDiarizer<F>
    where
        F: Fn(f64, usize) -> Option<i64> + Send + Sync,
    {
        fn transcribe_diarized(&self, flac: &[u8], req: &DiarizeRequest) -> Result<Diarized, ApiError> {
            let call_num = {
                let mut r = self.requests.lock().unwrap();
                r.push(req.clone());
                r.len()
            };
            if self.always_fail || call_num < self.fail_until {
                return Err(ApiError::http(500, "HTTP 500"));
            }
            let (x, rate) = audio::decode_flac(flac).unwrap();
            self.durations.lock().unwrap().push(x.len() as f64 / f64::from(rate));

            // Find contiguous runs where |x| > 0.05 (the clips separated by silent gaps).
            let mut segments = Vec::new();
            let mut order = Vec::new();
            let mut i = 0;
            while i < x.len() {
                if x[i].abs() > 0.05 {
                    let a = i;
                    while i < x.len() && x[i].abs() > 0.05 {
                        i += 1;
                    }
                    let b = i;
                    let dur = (b - a) as f64 / f64::from(rate);
                    let mean = x[a..b].iter().map(|&v| f64::from(v)).sum::<f64>() / (b - a) as f64;
                    order.push((mean * 10.0).round() as i64);
                    if dur > self.min_dur_s
                        && let Some(speaker) = (self.name)(mean, call_num)
                    {
                        segments.push(Segment {
                            start: a as f64 / f64::from(rate),
                            end: b as f64 / f64::from(rate),
                            speaker,
                            text: "text".into(),
                        });
                    }
                } else {
                    i += 1;
                }
            }
            self.orders.lock().unwrap().push(order);

            let mut usage = Usage::new();
            usage.insert("cost".into(), json!(0.001));
            Ok(Diarized { segments, usage, keyterms_dropped: false })
        }
    }

    fn default_name(level: f64, _call: usize) -> Option<i64> {
        Some((level * 10.0).round() as i64)
    }

    fn groups(found: &HashMap<Pair, usize>) -> Vec<Vec<Pair>> {
        let mut by: BTreeMap<usize, Vec<Pair>> = BTreeMap::new();
        for (&pair, &voice) in found {
            by.entry(voice).or_default().push(pair);
        }
        let mut out: Vec<Vec<Pair>> = by
            .into_values()
            .map(|mut g| {
                g.sort();
                g
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn same_voice_in_every_chunk_and_deterministic_distinct_orders() {
        let (segs, sound) =
            meeting(&[&[(0, A, 9.0), (1, B, 9.0)], &[(0, B, 9.0), (1, A, 9.0)], &[(0, A, 6.0), (1, C, 6.0)]]);
        let req = DiarizeRequest::new("m", "zdr");
        let diarizer = FakeDiarizer::new(default_name);
        let (found, cost) = match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &diarizer, &req).unwrap();
        assert_eq!(groups(&found), vec![vec![(1, 0), (2, 1), (3, 0)], vec![(1, 1), (2, 0)], vec![(3, 1)]]);
        let reqs = diarizer.requests.lock().unwrap();
        assert_eq!(reqs.len(), ROLL_CALLS);
        assert!((cost - 0.001 * ROLL_CALLS as f64).abs() < 1e-12);
        assert_eq!(reqs[0], req);

        // Roll calls use different orders and are deterministic across runs.
        let orders1 = diarizer.orders.lock().unwrap().clone();
        assert!(orders1.iter().collect::<HashSet<_>>().len() > 1, "expected different orders: {orders1:?}");
        let diarizer2 = FakeDiarizer::new(default_name);
        match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &diarizer2, &req).unwrap();
        assert_eq!(*diarizer2.orders.lock().unwrap(), orders1);
    }

    #[test]
    fn two_people_of_one_chunk_are_never_merged() {
        let (segs, sound) = meeting(&[&[(0, A, 9.0), (1, B, 9.0)], &[(0, A, 9.0), (1, B, 9.0)]]);
        // Two of the three roll calls can't tell A and B apart.
        let confused =
            FakeDiarizer::new(|level, call| if call < 3 { Some(1) } else { Some((level * 10.0).round() as i64) });
        let (found, _) = match_voices(
            &segs,
            &|c| sound.get(&c).cloned(),
            &Sides::new(),
            &confused,
            &DiarizeRequest::new("m", "zdr"),
        )
        .unwrap();
        assert_eq!(groups(&found), vec![vec![(1, 0), (2, 0)], vec![(1, 1), (2, 1)]]);
    }

    #[test]
    fn mic_and_call_voices_are_never_merged() {
        let (segs, sound) = meeting(&[&[(0, A, 9.0)], &[(0, A, 9.0)]]);
        let sides = Sides::from([((1, 0), Side::Mic), ((2, 0), Side::Call)]);
        let (found, _) = match_voices(
            &segs,
            &|c| sound.get(&c).cloned(),
            &sides,
            &FakeDiarizer::new(default_name),
            &DiarizeRequest::new("m", "zdr"),
        )
        .unwrap();
        assert_eq!(groups(&found).len(), 2);
    }

    #[test]
    fn brief_word_can_join_someone_already_in_the_chunk() {
        // Speaker 2 in chunk 2 spoke only 1 s (< APART_S): split off by mistake, joins (2, 0).
        let (segs, sound) = meeting(&[&[(0, A, 9.0), (1, B, 9.0)], &[(0, B, 9.0), (1, A, 1.0), (2, B, 1.0)]]);
        let (found, _) = match_voices(
            &segs,
            &|c| sound.get(&c).cloned(),
            &Sides::new(),
            &FakeDiarizer::new(default_name),
            &DiarizeRequest::new("m", "zdr"),
        )
        .unwrap();
        assert_eq!(groups(&found), vec![vec![(1, 0), (2, 1)], vec![(1, 1), (2, 0), (2, 2)]]);
    }

    #[test]
    fn unheard_voice_is_the_one_person_left() {
        let (segs, sound) = meeting(&[&[(0, A, 9.0), (1, B, 9.0)], &[(0, B, 9.0), (1, A, 0.3)]]);
        let mut deaf = FakeDiarizer::new(default_name);
        deaf.min_dur_s = 0.5;
        let (found, _) =
            match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &deaf, &DiarizeRequest::new("m", "zdr"))
                .unwrap();
        assert_eq!(groups(&found), vec![vec![(1, 0), (2, 1)], vec![(1, 1), (2, 0)]]);
    }

    #[test]
    fn one_chunk_needs_no_roll_call_and_missing_audio_errors() {
        let (segs, sound) = meeting(&[&[(0, A, 9.0), (1, B, 9.0)]]);
        let mut dead = FakeDiarizer::new(default_name);
        dead.always_fail = true;
        let (found, cost) =
            match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &dead, &DiarizeRequest::new("m", "zdr"))
                .unwrap();
        assert_eq!(groups(&found).len(), 2);
        assert_eq!(cost, 0.0);

        let (segs2, _) = meeting(&[&[(0, A, 9.0)], &[(0, B, 9.0)]]);
        let err = match_voices(&segs2, &|_| None, &Sides::new(), &dead, &DiarizeRequest::new("m", "zdr")).unwrap_err();
        assert_eq!(err.message, "the meeting's audio is missing");
    }

    #[test]
    fn failed_requests_are_survived_until_none_are_left() {
        let (segs, sound) = meeting(&[&[(0, A, 9.0), (1, B, 9.0)], &[(0, B, 9.0), (1, A, 9.0)]]);
        let mut flaky = FakeDiarizer::new(default_name);
        flaky.fail_until = ROLL_CALLS;
        let (found, cost) =
            match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &flaky, &DiarizeRequest::new("m", "zdr"))
                .unwrap();
        assert_eq!(groups(&found), vec![vec![(1, 0), (2, 1)], vec![(1, 1), (2, 0)]]);
        assert!((cost - 0.001).abs() < 1e-12);

        let mut dead = FakeDiarizer::new(default_name);
        dead.always_fail = true;
        let err =
            match_voices(&segs, &|c| sound.get(&c).cloned(), &Sides::new(), &dead, &DiarizeRequest::new("m", "zdr"))
                .unwrap_err();
        assert_eq!(err.status, Some(500));
    }

    #[test]
    fn roll_call_stays_short_in_a_long_meeting() {
        let turns: Vec<(i64, f32, f64)> = vec![(0, A, 9.0), (1, B, 9.0), (2, C, 9.0)];
        let spec: Vec<&[(i64, f32, f64)]> = vec![turns.as_slice(); 60];
        let (segs, sound) = meeting(&spec);
        let diarizer = FakeDiarizer::new(default_name);
        let (found, _) = match_voices(
            &segs,
            &|c| sound.get(&c).cloned(),
            &Sides::new(),
            &diarizer,
            &DiarizeRequest::new("m", "zdr"),
        )
        .unwrap();
        assert_eq!(groups(&found).len(), 3);
        let max_s = diarizer.durations.lock().unwrap().iter().copied().fold(0.0_f64, f64::max);
        assert!(max_s < 900.0, "roll call too long: {max_s}s");
    }

    #[test]
    fn byok_upstream_cost_is_counted_only_when_is_byok() {
        let mut byok = Usage::new();
        byok.insert("cost".into(), json!(0));
        byok.insert("is_byok".into(), json!(true));
        byok.insert("cost_details".into(), json!({"upstream_inference_cost": 4.79e-5}));
        assert!((usage_cost(&byok) - 4.79e-5).abs() < 1e-12);

        let mut non_byok = Usage::new();
        non_byok.insert("cost".into(), json!(2e-6));
        non_byok.insert("is_byok".into(), json!(false));
        non_byok.insert("cost_details".into(), json!({"upstream_inference_cost": 4.79e-5}));
        assert!((usage_cost(&non_byok) - 2e-6).abs() < 1e-12);
    }
}
