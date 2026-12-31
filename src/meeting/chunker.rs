//! Mix the meeting's mic and system streams and cut them into chunks.
//!
//! Buffers arrive per channel, at irregular sizes, each with a PTS on the shared meeting clock.
//! Both channels are placed on one timeline (sample index = (pts - origin) * rate, origin = the
//! first buffer's PTS), summed (mic x0.7, system x1.0) and cut into chunks: at the first quiet
//! stretch once `min_s` is reached, or exactly at `max_s`.
//!
//! Not synchronised: the owner puts it in a Mutex, since the audio comes on another thread than the
//! looks at the open chunk.

use std::collections::VecDeque;

use super::channels::{FRAME_S as LEVEL_FRAME_S, Levels, SILENCE_DB};

const GAIN_MIC: f32 = 0.7;
const GAIN_SYSTEM: f32 = 1.0;
const FRAME_S: f64 = 0.02;
// A channel that falls this far behind the other no longer holds output back.
const MAX_SKEW_S: f64 = 2.0;
// PTS gaps/overlaps this small (2 ms) are timestamp jitter, not lost or repeated audio.
const JITTER_S: f64 = 0.002;
// A pause is quieter than `silence_db`, or than this much over the room's noise floor (a fan, a
// noisy line). The floor is at most MAX_FLOOR_DB: louder than that is somebody talking.
const ABOVE_FLOOR_DB: f64 = 6.0;
const MAX_FLOOR_DB: f64 = -36.0;
const FLOOR_EVERY: usize = 50; // frames between two looks at the noise floor

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Mic,
    System,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    /// 1-based.
    pub index: i64,
    /// Start on the meeting clock (0 = first buffer).
    pub offset_s: f64,
    /// Mono, in [-1, 1].
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    /// Each channel's loudness before the mix.
    pub levels: Option<Levels>,
}

impl Chunk {
    pub fn duration_s(&self) -> f64 {
        self.samples.len() as f64 / self.sample_rate as f64
    }
}

#[derive(Clone, Debug)]
pub struct ChunkerOptions {
    pub sample_rate: u32,
    pub min_s: f64,
    pub max_s: f64,
    pub silence_s: f64,
    pub silence_db: f64,
}

impl Default for ChunkerOptions {
    fn default() -> Self {
        ChunkerOptions { sample_rate: 16000, min_s: 180.0, max_s: 600.0, silence_s: 0.8, silence_db: -50.0 }
    }
}

/// Finished chunks go here. An error is counted in `Chunker::errors`, remembered in
/// `Chunker::last_error`, and must not desync the buffers.
pub type OnChunk = Box<dyn FnMut(Chunk) -> Result<(), String> + Send>;

pub struct Chunker {
    /// Samples that arrived after their chunk was already emitted.
    pub skew_dropped: u64,
    /// Of `on_chunk`: how often it failed, and why the last time. Never reset, so that the end of the
    /// meeting knows; a higher count is a new failure, also with the same text.
    pub errors: u64,
    pub last_error: Option<String>,
    on_chunk: OnChunk,
    sr: u32,
    min_n: usize,
    max_n: usize,
    silence_n: usize,
    frame_n: usize,
    min_thr: f64,
    thr: f64,
    rms: Vec<f64>, // of the open chunk's frames
    skew_n: usize,
    jitter_n: usize,
    origin: Option<f64>,
    end_mic: Option<usize>,    // next expected sample index for mic
    end_system: Option<usize>, // next expected sample index for system
    base: usize,               // first sample index not yet moved into the open chunk
    acc: VecDeque<f32>,        // mixed samples from `base` onward
    cur: Vec<f32>,             // open chunk (unclipped sum), up to `max_n`
    cur_start: usize,
    part_n: usize,  // samples in the current partial 20 ms frame
    quiet_n: usize, // trailing quiet samples (whole frames)
    index: i64,
    level_n: usize,
    // Per channel: summed squares per level frame since the meeting began (10 floats/s).
    power_mic: Vec<f64>,
    power_system: Vec<f64>,
}

fn gain(channel: Channel) -> f32 {
    match channel {
        Channel::Mic => GAIN_MIC,
        Channel::System => GAIN_SYSTEM,
    }
}

fn percentile_linear(vals: &[f64], q: f64) -> f64 {
    let mut buf = vals.to_vec();
    let pos = (q / 100.0) * (buf.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let (_, v_lo, right) = buf.select_nth_unstable_by(lo, f64::total_cmp);
    let v_lo = *v_lo;
    if hi == lo {
        return v_lo;
    }
    let v_hi = right.iter().copied().min_by(f64::total_cmp).unwrap_or(v_lo);
    v_lo + (pos - lo as f64) * (v_hi - v_lo)
}

impl Chunker {
    pub fn new(opts: ChunkerOptions, on_chunk: OnChunk) -> Self {
        let sr = opts.sample_rate.max(1);
        let sr_f = f64::from(sr);
        let min_thr = 10f64.powf(opts.silence_db / 20.0);
        Chunker {
            skew_dropped: 0,
            errors: 0,
            last_error: None,
            on_chunk,
            sr,
            min_n: (opts.min_s.max(0.0) * sr_f) as usize,
            max_n: ((opts.max_s.max(0.0) * sr_f) as usize).max(1),
            silence_n: (opts.silence_s.max(0.0) * sr_f) as usize,
            frame_n: ((FRAME_S * sr_f) as usize).max(1),
            min_thr,
            thr: min_thr,
            rms: Vec::new(),
            skew_n: (MAX_SKEW_S * sr_f) as usize,
            jitter_n: (JITTER_S * sr_f) as usize,
            origin: None,
            end_mic: None,
            end_system: None,
            base: 0,
            acc: VecDeque::new(),
            cur: Vec::new(),
            cur_start: 0,
            part_n: 0,
            quiet_n: 0,
            index: 0,
            level_n: ((LEVEL_FRAME_S * sr_f) as usize).max(1),
            power_mic: Vec::new(),
            power_system: Vec::new(),
        }
    }

    pub fn feed(&mut self, channel: Channel, mut samples: &[f32], pts_s: f64) {
        if samples.is_empty() || !pts_s.is_finite() {
            return;
        }
        let origin = *self.origin.get_or_insert(pts_s);
        let mut start = ((pts_s - origin) * f64::from(self.sr)).round_ties_even() as i64;
        let existing_end = match channel {
            Channel::Mic => self.end_mic,
            Channel::System => self.end_system,
        };
        let end = existing_end.unwrap_or(0) as i64;
        if existing_end.is_some() && (start - end).abs() <= self.jitter_n as i64 {
            start = end; // snap jitter: no inserted zeros, no trimmed samples
        }
        if start < end {
            // Overlaps what this channel already delivered.
            let skip = (end - start) as usize;
            if skip >= samples.len() {
                return;
            }
            samples = &samples[skip..];
            start = end;
        }
        if start < 0 {
            // Before the meeting clock began.
            let skip = (-start) as usize;
            if skip >= samples.len() {
                return;
            }
            samples = &samples[skip..];
            start = 0;
        }
        let mut start = start as usize;
        let stop = start + samples.len();
        let new_end = (end as usize).max(stop);
        match channel {
            Channel::Mic => self.end_mic = Some(new_end),
            Channel::System => self.end_system = Some(new_end),
        }
        self.measure(channel, start, samples);

        let g = gain(channel);
        // The part already moved into the open chunk (the other channel ran ahead).
        if start < self.base {
            let lo = if !self.cur.is_empty() { start.max(self.cur_start) } else { self.base };
            let hi = stop.min(self.base);
            // Samples before `lo` belong to chunks already emitted (a channel more than MAX_SKEW_S
            // behind stopped holding output back). They are dropped, not re-cut: silence detection
            // already ran over that stretch. Counted for the UI.
            self.skew_dropped += lo.min(hi).saturating_sub(start) as u64;
            if hi > lo {
                let a = lo - self.cur_start;
                for k in 0..(hi - lo) {
                    self.cur[a + k] += samples[lo - start + k] * g;
                }
            }
            if stop > self.base {
                samples = &samples[self.base - start..];
                start = self.base;
            } else {
                samples = &[];
            }
        }
        if !samples.is_empty() {
            let off = start - self.base;
            let need = off + samples.len();
            if self.acc.len() < need {
                self.acc.resize(need, 0.0);
            }
            for (i, &s) in samples.iter().enumerate() {
                self.acc[off + i] += s * g;
            }
        }

        let (min_end, max_end) = match (self.end_mic, self.end_system) {
            (Some(a), Some(b)) => (a.min(b), a.max(b)),
            (Some(a), None) | (None, Some(a)) => (a, a),
            (None, None) => return,
        };
        let ready = min_end.max(max_end.saturating_sub(self.skew_n));
        self.release(ready);
    }

    fn measure(&mut self, channel: Channel, start: usize, samples: &[f32]) {
        let level_n = self.level_n;
        let power = match channel {
            Channel::Mic => &mut self.power_mic,
            Channel::System => &mut self.power_system,
        };
        let last_frame = (start + samples.len() - 1) / level_n;
        if power.len() <= last_frame {
            power.resize(last_frame + 1, 0.0);
        }
        for (i, &s) in samples.iter().enumerate() {
            let v = f64::from(s);
            power[(start + i) / level_n] += v * v;
        }
    }

    fn levels(&self, start: usize, n: usize) -> Levels {
        let a = start / self.level_n;
        let b = (start + n).div_ceil(self.level_n);
        let level_n_f = self.level_n as f64;
        let to_db = |power: &[f64]| -> Vec<i8> {
            (a..b)
                .map(|f| {
                    let p = power.get(f).copied().unwrap_or(0.0);
                    let db = 10.0 * (p / level_n_f).max(1e-13).log10();
                    db.round_ties_even().clamp(f64::from(SILENCE_DB), 0.0) as i8
                })
                .collect()
        };
        Levels { mic: to_db(&self.power_mic), system: to_db(&self.power_system) }
    }

    /// The open chunk so far, as `on_chunk` would get it if it were cut now.
    pub fn snapshot(&self) -> Option<Chunk> {
        if self.cur.is_empty() {
            return None;
        }
        Some(Chunk {
            index: self.index + 1,
            offset_s: self.cur_start as f64 / f64::from(self.sr),
            samples: self.cur.iter().map(|&x| x.clamp(-1.0, 1.0)).collect(),
            sample_rate: self.sr,
            levels: Some(self.levels(self.cur_start, self.cur.len())),
        })
    }

    pub fn flush(&mut self) {
        let max_end = match (self.end_mic, self.end_system) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        if let Some(upto) = max_end {
            self.release(upto);
        }
        if !self.cur.is_empty() {
            self.emit();
        }
    }

    fn release(&mut self, upto: usize) {
        let mut rem = upto.saturating_sub(self.base);
        let max_floor = 10f64.powf(MAX_FLOOR_DB / 20.0);
        let above_floor = 10f64.powf(ABOVE_FLOOR_DB / 20.0);

        while rem > 0 {
            if self.cur.is_empty() {
                self.cur_start = self.base;
            }
            let take = (self.frame_n - self.part_n).min(rem).min(self.max_n - self.cur.len());
            let from_acc = take.min(self.acc.len());
            self.cur.extend(self.acc.drain(..from_acc));
            if take > from_acc {
                self.cur.resize(self.cur.len() + (take - from_acc), 0.0);
            }
            self.part_n += take;
            self.base += take;
            rem -= take;

            if self.part_n == self.frame_n {
                let frame = &self.cur[self.cur.len() - self.frame_n..];
                let mean_sq = frame
                    .iter()
                    .map(|&x| {
                        let c = f64::from(x.clamp(-1.0, 1.0));
                        c * c
                    })
                    .sum::<f64>()
                    / self.frame_n as f64;
                let rms = mean_sq.sqrt();
                self.rms.push(rms);
                if self.rms.len().is_multiple_of(FLOOR_EVERY) {
                    let floor = percentile_linear(&self.rms, 10.0).min(max_floor);
                    self.thr = self.min_thr.max(floor * above_floor);
                }
                self.quiet_n = if rms < self.thr { self.quiet_n + self.frame_n } else { 0 };
                self.part_n = 0;
            }

            if self.cur.len() >= self.max_n
                || (self.cur.len() >= self.min_n && self.part_n == 0 && self.quiet_n >= self.silence_n)
            {
                self.emit();
            }
        }
    }

    fn emit(&mut self) {
        let Some(chunk) = self.snapshot() else {
            return;
        };
        self.index += 1;
        self.cur.clear();
        self.part_n = 0;
        self.quiet_n = 0;
        self.rms.clear(); // the threshold stays: it is the same room
        if let Err(e) = (self.on_chunk)(chunk) {
            self.errors += 1;
            self.last_error = Some(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;
    use std::sync::{Arc, Mutex};

    fn tone(n: usize, amp: f32) -> Vec<f32> {
        if n <= 1 {
            return vec![0.0; n];
        }
        (0..n).map(|i| amp * (200.0 * i as f64 / (n - 1) as f64).sin() as f32).collect()
    }

    fn collect_chunker(opts: ChunkerOptions) -> (Chunker, Arc<Mutex<Vec<Chunk>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let c = Chunker::new(
            opts,
            Box::new(move |ch| {
                sink.lock().unwrap().push(ch);
                Ok(())
            }),
        );
        (c, got)
    }

    fn assert_close(a: &[f32], target: f32, tol: f32) {
        for (i, &x) in a.iter().enumerate() {
            assert!((x - target).abs() <= tol, "index {i}: expected {target} ± {tol}, got {x}");
        }
    }

    #[test]
    fn cuts_on_silence_after_min() {
        let (mut c, got) =
            collect_chunker(ChunkerOptions { min_s: 1.0, max_s: 10.0, silence_s: 0.5, ..Default::default() });
        c.feed(Channel::System, &tone(16000, 0.5), 0.0);
        c.feed(Channel::System, &vec![0.0; 16000], 1.0);
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].index, 1);
        assert_eq!(got[0].offset_s, 0.0);
    }

    #[test]
    fn hard_cap_without_silence_and_odd_buffers() {
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 0.5, max_s: 2.0, ..Default::default() });
        for i in 0..6 {
            c.feed(Channel::System, &tone(16000, 0.5), f64::from(i));
        }
        let g = got.lock().unwrap();
        assert_eq!(g.iter().map(|ch| (ch.duration_s() * 100.0).round() / 100.0).collect::<Vec<_>>(), [2.0, 2.0, 2.0]);
        assert_eq!(g.iter().map(|ch| ch.index).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(g.iter().map(|ch| ch.offset_s).collect::<Vec<_>>(), [0.0, 2.0, 4.0]);

        let (mut c2, got2) = collect_chunker(ChunkerOptions { min_s: 0.5, max_s: 1.0, ..Default::default() });
        for i in 0..40 {
            c2.feed(Channel::System, &tone(777, 0.5), (i * 777) as f64 / 16000.0);
        }
        c2.flush();
        let g2 = got2.lock().unwrap();
        assert!(!g2.is_empty());
        assert!(g2.iter().all(|ch| ch.duration_s() <= 1.0 + 1e-9));
        assert_eq!(g2.iter().map(|ch| ch.samples.len()).sum::<usize>(), 40 * 777);
    }

    #[test]
    fn mixes_clips_aligns_gaps_and_handles_origin_and_empty() {
        // Mix gains and flush.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::System, &vec![0.4; 8000], 0.0);
        c.feed(Channel::Mic, &vec![0.4; 8000], 0.0);
        c.flush();
        assert_eq!(got.lock().unwrap().len(), 1);
        assert_close(&got.lock().unwrap()[0].samples, 0.4 + 0.4 * 0.7, 1e-3);

        // Clipping at 1.0.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::System, &vec![0.9; 1600], 0.0);
        c.feed(Channel::Mic, &vec![0.9; 1600], 0.0);
        c.flush();
        let max = got.lock().unwrap()[0].samples.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert_eq!(max, 1.0);

        // Silent chunk not cut before min.
        let (mut c, got) =
            collect_chunker(ChunkerOptions { min_s: 2.0, max_s: 10.0, silence_s: 0.5, ..Default::default() });
        c.feed(Channel::System, &vec![0.0; 16000], 0.0);
        assert!(got.lock().unwrap().is_empty());

        // Interleaved channels align by PTS.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::Mic, &vec![0.2; 1600], 0.0);
        c.feed(Channel::Mic, &vec![0.2; 1600], 0.1);
        c.feed(Channel::System, &vec![0.5; 1600], 0.0);
        c.feed(Channel::System, &vec![0.5; 1600], 0.1);
        c.flush();
        let s = &got.lock().unwrap()[0].samples;
        assert_eq!(s.len(), 3200);
        assert_close(s, 0.5 + 0.2 * 0.7, 1e-3);

        // Gap zero-filled.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::System, &vec![0.5; 1600], 0.0);
        c.feed(Channel::System, &vec![0.5; 1600], 0.2);
        c.flush();
        let s = &got.lock().unwrap()[0].samples;
        assert_eq!(s.len(), 4800);
        assert_close(&s[1600..3200], 0.0, 1e-6);
        assert_close(&s[3200..], 0.5, 1e-6);

        // Non-zero first PTS is origin.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 1.0, max_s: 1.0, ..Default::default() });
        c.feed(Channel::System, &tone(16000, 0.5), 12.5);
        c.feed(Channel::System, &tone(16000, 0.5), 13.5);
        c.flush();
        assert_eq!(got.lock().unwrap().iter().map(|ch| ch.offset_s).collect::<Vec<_>>(), [0.0, 1.0]);

        // Empty buffer ignored and empty flush emits nothing.
        let (mut c, got) = collect_chunker(ChunkerOptions::default());
        c.feed(Channel::System, &[], 3.0);
        c.feed(Channel::System, &[0.5; 100], f64::NAN);
        c.feed(Channel::System, &[0.5; 100], f64::INFINITY);
        c.feed(Channel::System, &[0.5; 100], f64::NEG_INFINITY);
        c.flush();
        assert!(got.lock().unwrap().is_empty());
    }

    #[test]
    fn jitter_overlaps_negative_pts_and_late_bursts() {
        // Jitter within 2 ms snapped.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::System, &vec![0.5; 1600], 0.0);
        c.feed(Channel::System, &vec![0.5; 1600], 0.1 + 0.001);
        c.feed(Channel::System, &vec![0.5; 1600], 0.2 + 0.0005 - 0.002);
        c.flush();
        let s = &got.lock().unwrap()[0].samples;
        assert_eq!(s.len(), 4800);
        assert!(s.iter().all(|&v| v == 0.5));

        // Large overlap trims already-delivered samples, and second channel before origin trims head.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 100.0, max_s: 100.0, ..Default::default() });
        c.feed(Channel::System, &vec![0.2; 1600], 10.0);
        c.feed(Channel::System, &vec![0.4; 1600], 10.05); // 800-sample overlap -> keeps last 800
        c.feed(Channel::Mic, &vec![0.5; 1600], 9.95); // 800 samples before origin -> keeps last 800 at 0..800
        c.flush();
        let s = &got.lock().unwrap()[0].samples;
        assert_eq!(s.len(), 2400);
        assert_close(&s[..800], 0.2 + 0.5 * 0.7, 1e-4);
        assert_close(&s[800..1600], 0.2, 1e-4);
        assert_close(&s[1600..2400], 0.4, 1e-4);

        // Late burst spanning emitted chunk + open chunk + pending acc.
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 2.0, max_s: 2.0, ..Default::default() });
        c.feed(Channel::Mic, &vec![0.1; 1600], 0.0); // mic ends at 0.1 s
        c.feed(Channel::System, &vec![0.2; 16000 * 5], 0.0); // skew rule releases 3.0 s: chunk 1 (0..2s) emitted, chunk 2 open (2..3s), acc has 3..5s
        assert_eq!(got.lock().unwrap().len(), 1);
        assert_eq!(c.skew_dropped, 0);
        // Mic now delivers 0.1s..3.5s: 0.1..2.0s (1.9s = 30400) dropped, 2.0..3.0s mixed into open cur, 3.0..3.5s mixed into acc.
        c.feed(Channel::Mic, &vec![0.5; 1600 * 34], 0.1);
        assert_eq!(c.skew_dropped, 30400);
        c.flush();
        let g = got.lock().unwrap();
        assert_eq!(g.len(), 3); // 0..2s, 2..4s, 4..5s
        assert_close(&g[1].samples[..16000], 0.2 + 0.5 * 0.7, 1e-4); // 2..3s (mixed into cur)
        assert_close(&g[1].samples[16000..24000], 0.2 + 0.5 * 0.7, 1e-4); // 3..3.5s (mixed into acc)
        assert_close(&g[1].samples[24000..], 0.2, 1e-4); // 3.5..4s

        // Two threads feeding under a Mutex (verifies Chunker: Send and concurrent interleaving).
        let (c, got) = collect_chunker(ChunkerOptions { min_s: 5.0, max_s: 5.0, ..Default::default() });
        let shared = Arc::new(Mutex::new(c));
        let handles: Vec<_> = [(Channel::Mic, 512usize), (Channel::System, 320usize)]
            .into_iter()
            .map(|(ch, size)| {
                let s = shared.clone();
                std::thread::spawn(move || {
                    let buf = vec![0.1f32; size];
                    for i in (0..16000 * 20).step_by(size) {
                        let mut guard = s.lock().unwrap();
                        guard.feed(ch, &buf, i as f64 / 16000.0);
                        let _ = guard.snapshot();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        shared.lock().unwrap().flush();
        let g = got.lock().unwrap();
        assert_eq!(g.iter().map(|ch| ch.index).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(g.iter().map(|ch| ch.samples.len()).sum::<usize>(), 16000 * 20);
    }

    #[test]
    fn snapshot_matches_flushed_open_chunk_and_callback_error_does_not_desync() {
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 2.0, max_s: 2.0, ..Default::default() });
        assert!(c.snapshot().is_none());
        c.feed(Channel::System, &tone(16000 * 3, 0.5), 0.0);
        let snap = c.snapshot().unwrap();
        assert_eq!((snap.index, snap.offset_s, snap.duration_s()), (2, 2.0, 1.0));
        c.flush();
        let g = got.lock().unwrap();
        assert_eq!(g[1].index, 2);
        assert_eq!(g[1].samples, snap.samples);

        // Callback error is recorded in last_error and subsequent chunks keep flowing cleanly.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let mut c = Chunker::new(
            ChunkerOptions { min_s: 1.0, max_s: 1.0, ..Default::default() },
            Box::new(move |ch| {
                let idx = ch.index;
                seen_cb.lock().unwrap().push(idx);
                if idx == 2 { Ok(()) } else { Err("disk full".into()) }
            }),
        );
        // The same error again only shows in the count; a chunk that went well doesn't clear either.
        for (second, errors) in [(0, 1), (1, 1), (2, 2)] {
            c.feed(Channel::System, &tone(16000, 0.5), f64::from(second));
            assert_eq!((c.errors, c.last_error.as_deref()), (errors, Some("disk full")));
        }
        assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn chunk_carries_both_channels_levels() {
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 2.0, max_s: 2.0, ..Default::default() });
        for (i, mic) in [0.0f32, 0.1, 0.1].into_iter().enumerate() {
            c.feed(Channel::System, &vec![0.5; 16000], i as f64);
            c.feed(Channel::Mic, &vec![mic; 16000], i as f64);
        }
        c.flush();
        let g = got.lock().unwrap();
        let first = g[0].levels.as_ref().unwrap();
        let second = g[1].levels.as_ref().unwrap();
        let mut exp_mic = vec![-127i8; 10];
        exp_mic.extend(vec![-20i8; 10]);
        assert_eq!(first.mic, exp_mic);
        assert_eq!(first.system, vec![-6i8; 20]);
        assert_eq!(second.mic, vec![-20i8; 10]);
        assert_eq!(second.system.len(), 10);

        // Channel that never delivered gets SILENCE_DB (-127).
        let (mut c2, got2) = collect_chunker(ChunkerOptions { min_s: 1.0, max_s: 1.0, ..Default::default() });
        c2.feed(Channel::System, &vec![0.5; 16000], 0.0);
        c2.flush();
        assert_eq!(got2.lock().unwrap()[0].levels.as_ref().unwrap().mic, vec![-127i8; 10]);
    }

    #[test]
    fn noisy_room_pause_detection_and_steady_speech() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next_u = || {
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            ((z >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
        };
        let mut gauss = |s: f64, sigma: f64| -> Vec<f32> {
            let n = (s * 16000.0) as usize;
            let mut out = Vec::with_capacity(n);
            while out.len() < n {
                let r = (-2.0 * next_u().max(1e-12).ln()).sqrt() * sigma;
                let theta = 2.0 * PI * next_u();
                out.push((r * theta.cos()) as f32);
                if out.len() < n {
                    out.push((r * theta.sin()) as f32);
                }
            }
            out
        };
        let sigma = 10f64.powf(-42.0 / 20.0);
        let speech = |ns: Vec<f32>| -> Vec<f32> {
            let t = tone(ns.len(), 0.2);
            ns.into_iter().zip(t).map(|(a, b)| a + b).collect()
        };

        let parts = [
            speech(gauss(6.0, sigma)),
            gauss(1.5, sigma),
            speech(gauss(6.0, sigma)),
            gauss(1.5, sigma),
            speech(gauss(6.0, sigma)),
        ];
        let (mut c, got) = collect_chunker(ChunkerOptions { min_s: 10.0, max_s: 60.0, ..Default::default() });
        let mut t = 0.0;
        for part in &parts {
            for chunk in part.chunks(1600) {
                c.feed(Channel::System, chunk, t);
                t += chunk.len() as f64 / 16000.0;
            }
        }
        let g = got.lock().unwrap();
        assert_eq!(g.iter().map(|ch| ch.index).collect::<Vec<_>>(), [1]);
        assert!(g[0].duration_s() > 13.5 && g[0].duration_s() < 15.0, "got {}", g[0].duration_s());

        // Steady speech is never mistaken for background.
        let (mut c2, got2) = collect_chunker(ChunkerOptions { min_s: 2.0, max_s: 60.0, ..Default::default() });
        for i in 0..20 {
            c2.feed(Channel::System, &tone(16000, 0.2), f64::from(i));
        }
        assert!(got2.lock().unwrap().is_empty());
    }
}
