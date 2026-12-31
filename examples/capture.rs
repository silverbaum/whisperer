//! Try the real meeting capture by hand: `cargo run --example capture -- [SECONDS] [MIC]`
//!
//! Prints how loud both channels are, and at the end how well they are aligned. For that, play something
//! rhythmic through the loudspeakers, where the mic can hear it. Nothing is saved or sent. Run it
//! from a terminal that has the permissions; try other outputs and microphones, FaceTime, and
//! unplugging things meanwhile.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use whisperer::devices;
use whisperer::meeting::capture::{Capture, ChannelHealth, End, LiveCapture, SAMPLE_RATE};
use whisperer::meeting::chunker::Channel;
use whisperer::meeting::tap;

const BIN_S: f64 = 0.01;
const MAX_LAG: usize = 60; // bins
/// Alignment is told for each stretch of this many bins: another microphone may have another one.
const STRETCH: usize = 1500;

/// Loudness over time: energy per bin since the first buffer of either channel.
#[derive(Default)]
struct Heard {
    origin: Option<f64>,
    energy: [Vec<f64>; 2],
}

fn db(energy: &[f64], from: usize) -> f64 {
    let bins = energy.get(from..).unwrap_or(&[]);
    10.0 * (bins.iter().sum::<f64>() / (bins.len().max(1) as f64 * BIN_S * f64::from(SAMPLE_RATE))).max(1e-15).log10()
}

/// How much later (in bins) `b` has the sound of `a`, and how sure that is (a correlation).
fn lag(a: &[f64], b: &[f64]) -> Option<(i64, f64)> {
    let level = |e: f64| 10.0 * e.max(1e-8).log10();
    let n = a.len().min(b.len());
    let correlation = |lag: i64| {
        let pairs: Vec<(f64, f64)> = (MAX_LAG..n.saturating_sub(MAX_LAG))
            .filter(|&i| a[i] > 0.0)
            .map(|i| (level(a[i]), level(b[(i as i64 + lag) as usize])))
            .collect();
        let count = pairs.len() as f64;
        let mean = |f: fn(&(f64, f64)) -> f64| pairs.iter().map(f).sum::<f64>() / count;
        let (ma, mb) = (mean(|p| p.0), mean(|p| p.1));
        let sum = |f: &dyn Fn(f64, f64) -> f64| pairs.iter().map(|p| f(p.0 - ma, p.1 - mb)).sum::<f64>();
        (pairs.len() >= 300).then(|| sum(&|x, y| x * y) / (sum(&|x, _| x * x) * sum(&|_, y| y * y)).sqrt())
    };
    let all = (-(MAX_LAG as i64)..=MAX_LAG as i64).filter_map(|l| Some((l, correlation(l)?)));
    all.filter(|(_, r)| r.is_finite()).max_by(|x, y| x.1.total_cmp(&y.1))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().map_or(20, |s| s.parse().expect("SECONDS is a number"));
    let mic = args.next().filter(|s| !devices::is_default_spec(s));
    let found = devices::resolve(mic.as_deref()).map(|d| d.name);
    match (&mic, &found) {
        (Some(wanted), None) => println!("microphone: system default until {wanted} is connected"),
        _ => println!("microphone: {}", found.as_deref().unwrap_or("system default")),
    }

    match tap::probe() {
        Ok(()) => println!("permission to hear apps: probably"),
        Err(e) => println!("permission to hear apps: probably not ({e})"),
    }

    let heard = Arc::new(Mutex::new(Heard::default()));
    let sink = heard.clone();
    let on_buffer = Box::new(move |channel: Channel, samples: &[f32], at: f64| {
        let mut heard = sink.lock().unwrap();
        let since = at - *heard.origin.get_or_insert(at);
        let energy = &mut heard.energy[usize::from(channel == Channel::System)];
        for (i, s) in samples.iter().enumerate() {
            let bin = (since + i as f64 / f64::from(SAMPLE_RATE)) / BIN_S;
            if bin < 0.0 {
                continue; // from before the first buffer of the other channel
            }
            let bin = bin as usize;
            energy.resize(energy.len().max(bin + 1), 0.0);
            energy[bin] += f64::from(s * s);
        }
    });
    let mut capture = LiveCapture::new(on_buffer, mic, End::default());
    let start = Instant::now();
    match capture.start() {
        Ok(None) => {}
        Ok(Some(e)) => println!("using the system default: {e}"),
        Err(e) => {
            eprintln!("could not start: {e}");
            std::process::exit(1);
        }
    }
    println!("started in {:.1}s", start.elapsed().as_secs_f64());
    let mut from = [0, 0];
    for second in 1..=seconds {
        std::thread::sleep(Duration::from_secs(1));
        let heard = heard.lock().unwrap();
        let [mic, mac] = [0, 1].map(|c| db(&heard.energy[c], from[c]));
        from = [0, 1].map(|c| heard.energy[c].len());
        drop(heard);
        let health = capture.health();
        let state = |c: &ChannelHealth| match (&c.problem, c.last_buffer) {
            (Some(problem), _) => format!(" ({problem})"),
            (_, Some(last)) if last.elapsed() < Duration::from_secs(1) => String::new(),
            _ => " (nothing arrives)".into(),
        };
        let deaf = if health.deaf { " · nothing heard from apps yet" } else { "" };
        let mute = if health.mute { " · nothing heard from the mic yet" } else { "" };
        let (at_mic, at_mac) = (state(&health.mic), state(&health.system));
        let playing = if devices::others_playing() { "" } else { " · no app is playing" };
        println!("{second:4}s  mic {mic:5.0} dB{at_mic}  Mac {mac:5.0} dB{at_mac}{deaf}{mute}{playing}");
        if health.callback_errors > 0 {
            println!("       {} errors, last: {}", health.callback_errors, health.callback_error);
        }
    }
    let stopping = Instant::now();
    capture.stop();
    println!("stopped in {:.1}s", stopping.elapsed().as_secs_f64());
    let heard = heard.lock().unwrap();
    println!("how much later the mic hears the Mac:");
    let [mic, mac] = &heard.energy;
    for (n, (mic, mac)) in mic.chunks(STRETCH).zip(mac.chunks(STRETCH)).enumerate() {
        let from = (n * STRETCH) as f64 * BIN_S;
        match lag(mac, mic) {
            Some((bins, r)) if r > 0.4 => {
                println!("  from {from:3.0}s: {:+.0} ms (correlation {r:.2})", bins as f64 * BIN_S * 1000.0)
            }
            _ => println!("  from {from:3.0}s: not heard clearly enough to tell"),
        }
    }
}
