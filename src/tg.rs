//! The timegrapher itself: finds each tick in the audio, works out the
//! watch's beat rate, and fits the ticks to a line for the rate (seconds
//! per day) and the beat error (ms).
//!
//! Std only, no SDK, so it runs in `cargo test`, in `--analyze` on a Mac,
//! and in the app alike.
//!
//! Times are in samples (f64, with a fraction from interpolating the
//! moment the envelope crosses the threshold).

use crate::stack::Stack;
use std::collections::VecDeque;

/// Cut below this: hum, voices, fans and the whine some chargers make
/// (1.2 to 1.4 kHz on Rob's bench). A watch's tick is mostly 3 to 16 kHz.
const HP_HZ: f64 = 3000.0;

/// Beat rates in beats per hour that watches use, slowest first.
pub const BPH_LIST: [u32; 9] = [12000, 14400, 18000, 19800, 21600, 25200, 28800, 36000, 43200];

/// Second-order high-pass (RBJ cookbook), for hum, rumble and voices.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(fs: f64, f0: f64) -> Biquad {
        let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
        let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let cw = w0.cos();
        let a0 = 1.0 + alpha;
        Biquad {
            b0: ((1.0 + cw) / 2.0 / a0) as f32,
            b1: (-(1.0 + cw) / a0) as f32,
            b2: ((1.0 + cw) / 2.0 / a0) as f32,
            a1: (-2.0 * cw / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        // Transposed direct form II.
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// One tick or tock, numbered from the moment the analyzer locked on.
#[derive(Clone, Copy, Debug)]
pub struct Beat {
    /// Beat number since lock; even and odd are the two halves (tick, tock).
    pub idx: i64,
    /// When it started, in samples since the analyzer started.
    pub t: f64,
}

/// What the screen shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub bph: u32,
    /// Seconds per day; positive is fast.
    pub rate: f64,
    /// Beat error in ms.
    pub beat_error: f64,
    /// Beats in the fit.
    pub beats: usize,
    /// Spread of the ticks around the fit, ms (a quality number).
    pub jitter: f64,
    /// Seconds of audio the fit covers.
    pub span: f64,
    /// From stacked beats (faint mode), not single ticks.
    pub stacked: bool,
}

#[derive(Clone, Copy, Debug)]
struct Lock {
    bph: u32,
    /// Samples per beat, nominal at first, then the latest fit.
    beat: f64,
    /// Time of beat 0.
    t0: f64,
    last_idx: i64,
    last_t: f64,
    /// Rough share of expected beats heard lately, 0..1.
    hit: f64,
}

/// What the analyzer is doing, for the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Too quiet or nothing tick-like yet.
    Listening,
    /// Hearing ticks, working out the beat rate.
    Finding,
    /// Locked on; readings come once enough beats are in.
    Locked(u32),
}

pub struct Analyzer {
    fs: f64,
    hp: [Biquad; 2],
    env: f32,
    prev_env: f32,
    /// Background level of the envelope.
    noise: f32,
    /// Typical tick peak of the envelope.
    peak: f32,
    /// Samples processed.
    n: u64,
    /// No new tick before this sample.
    quiet_until: f64,
    /// A tick is in progress until this sample: its peak is being measured.
    tick_end: Option<(f64, f64)>, // (onset, end)
    cur_peak: f32,
    /// The envelope's last RING samples, to find where a tick really began.
    ring: Box<[f32; RING]>,
    /// Onsets heard before lock, to find the beat rate.
    loose: VecDeque<f64>,
    lock: Option<Lock>,
    beats: VecDeque<Beat>,
    /// The audio clock's error, ppm; positive when it runs fast.
    pub ppm: f64,
    /// Force a beat rate instead of finding it.
    pub forced_bph: Option<u32>,
    /// Faint mode, for when single ticks are lost in the hiss.
    stack: Stack,
    /// The last reading came from faint mode.
    stacked: bool,
    /// Single ticks gave a reading last time.
    ticks_ok: bool,
}

const RING: usize = 4096;

/// Longest history kept, seconds.
const KEEP_S: f64 = 300.0;

impl Analyzer {
    pub fn new(fs: f64) -> Analyzer {
        Analyzer {
            fs,
            hp: [Biquad::highpass(fs, HP_HZ), Biquad::highpass(fs, HP_HZ)],
            env: 0.0,
            prev_env: 0.0,
            noise: 0.0,
            peak: 0.0,
            n: 0,
            quiet_until: 0.0,
            tick_end: None,
            cur_peak: 0.0,
            ring: Box::new([0.0; RING]),
            loose: VecDeque::new(),
            lock: None,
            beats: VecDeque::new(),
            ppm: 0.0,
            forced_bph: None,
            stack: Stack::new(fs),
            stacked: false,
            ticks_ok: false,
        }
    }

    /// The sample rate as the watch sees it, with the clock correction.
    fn fs_true(&self) -> f64 {
        self.fs * (1.0 + self.ppm * 1e-6)
    }

    /// Start over: the watch moved, or the beat rate setting changed.
    pub fn reset(&mut self) {
        self.stack.reset();
        self.stacked = false;
        self.ticks_ok = false;
        self.lock = None;
        self.loose.clear();
        self.beats.clear();
    }

    pub fn state(&self) -> State {
        if let Some(b) = self.stack.locked() {
            return State::Locked(b);
        }
        match self.lock {
            Some(l) if self.ticks_ok => State::Locked(l.bph),
            // Locked on single ticks with no reading yet: maybe only hiss.
            Some(_) => State::Finding,
            None if self.stack.z >= crate::stack::FIND_Z => State::Finding,
            None if self.loose.len() >= 3 && self.now() - self.loose.back().copied().unwrap_or(0.0) < self.fs => {
                State::Finding
            }
            None => State::Listening,
        }
    }

    /// Tick peak over background, as a ratio (1 is nothing).
    pub fn snr(&self) -> f32 {
        if self.noise <= 0.0 { 1.0 } else { (self.peak / self.noise).max(1.0) }
    }

    /// Envelope over background right now, for a level meter.
    pub fn level(&self) -> f32 {
        if self.noise <= 0.0 { 1.0 } else { (self.env / self.noise).max(1.0) }
    }

    /// How clearly faint mode hears the watch (FIND_Z and up: found).
    #[cfg(test)]
    pub fn stack_z(&self) -> f64 {
        self.stack.z
    }

    pub fn now(&self) -> f64 {
        self.n as f64
    }

    /// Feed signed 16-bit mono samples.
    pub fn push(&mut self, samples: &[i16]) {
        for &s in samples {
            self.sample(s as f32);
        }
    }

    fn sample(&mut self, x: f32) {
        let y0 = self.hp[0].run(x);
        let y = self.hp[1].run(y0);
        self.stack.push(y.abs());
        self.prev_env = self.env;
        self.env += (y.abs() - self.env) * 0.15;
        let n = self.n as f64;
        self.ring[self.n as usize % RING] = self.env;
        self.n += 1;

        if let Some((onset, end)) = self.tick_end {
            self.cur_peak = self.cur_peak.max(self.env);
            if n >= end {
                self.tick_end = None;
                let p = self.cur_peak;
                self.peak = if self.peak == 0.0 { p } else { self.peak + (p - self.peak) * 0.2 };
                let onset = self.refine(onset, n, p);
                self.onset(onset);
            }
            return;
        }

        // Background: falls fast, rises slowly, and never during a tick.
        if self.noise == 0.0 {
            self.noise = self.env.max(1.0);
        } else if self.env < self.noise {
            self.noise += (self.env - self.noise) * 0.002;
        } else {
            self.noise += (self.env - self.noise) * 0.00005;
        }
        self.noise = self.noise.max(0.5);

        // Wait for the filter and the background to settle.
        if n < 0.25 * self.fs || n < self.quiet_until {
            return;
        }
        let thr = (self.noise * 3.0).max(self.noise + 0.25 * (self.peak - self.noise)).max(3.0);
        if self.env >= thr {
            let onset = if self.prev_env < thr {
                (n - 1.0) + ((thr - self.prev_env) / (self.env - self.prev_env)) as f64
            } else {
                n
            };
            let gap = self.gap();
            self.quiet_until = onset + gap;
            self.tick_end = Some((onset, onset + gap.min(0.025 * self.fs)));
            self.cur_peak = self.env;
        }

        if let Some(l) = self.lock {
            // The watch went away: listen afresh.
            if n - l.last_t > 3.0 * self.fs {
                self.reset();
            }
        }
    }

    /// A quiet tick can cross the threshold on its second or third sound.
    /// Look again, a little before, for where the envelope first reached
    /// a share of this tick's own peak: the first sound, every time.
    fn refine(&self, onset: f64, end: f64, peak: f32) -> f64 {
        let level = (0.3 * peak).max(2.8 * self.noise);
        let from = (onset - 0.006 * self.fs).floor().max(1.0) as u64;
        let to = end as u64;
        if to <= from || (to - from) as usize >= RING - 1 {
            return onset;
        }
        for i in from..=to {
            let e = self.ring[i as usize % RING];
            if e >= level {
                let pe = self.ring[(i - 1) as usize % RING];
                if pe >= level {
                    return i as f64;
                }
                return (i - 1) as f64 + ((level - pe) / (e - pe)) as f64;
            }
        }
        onset
    }

    /// Shortest time between two ticks.
    fn gap(&self) -> f64 {
        match self.lock {
            Some(l) => 0.5 * l.beat,
            // Fast enough for 43200 bph (83 ms), slow enough to skip a
            // tick's later sounds (up to about 25 ms at low amplitude).
            None => 0.030 * self.fs,
        }
    }

    fn onset(&mut self, t: f64) {
        match self.lock {
            None => {
                self.loose.push_back(t);
                while self.loose.len() > 40 {
                    self.loose.pop_front();
                }
                self.try_lock();
            }
            Some(mut l) => {
                let k = ((t - l.last_t) / l.beat).round();
                if k < 1.0 {
                    return; // a later sound of the same tick
                }
                let err = t - (l.last_t + k * l.beat);
                if err.abs() > 0.15 * l.beat {
                    // Noise between beats. Don't count it either way.
                    return;
                }
                let missed = (k as i64 - 1).max(0);
                for _ in 0..missed {
                    l.hit *= 0.9;
                }
                l.hit = l.hit * 0.9 + 0.1;
                l.last_idx += k as i64;
                l.last_t = t;
                self.beats.push_back(Beat { idx: l.last_idx, t });
                let keep = t - KEEP_S * self.fs;
                while self.beats.front().is_some_and(|b| b.t < keep) {
                    self.beats.pop_front();
                }
                if l.hit < 0.3 {
                    self.reset();
                    return;
                }
                self.lock = Some(l);
            }
        }
    }

    /// Picks the beat rate from the gaps between loose onsets.
    fn try_lock(&mut self) {
        if self.loose.len() < 12 {
            return;
        }
        let gaps: Vec<f64> = self.loose.iter().zip(self.loose.iter().skip(1)).map(|(a, b)| b - a).collect();
        let fs = self.fs_true();
        let score = |bph: u32| {
            let beat = 3600.0 / bph as f64 * fs;
            gaps.iter()
                .filter(|&&g| {
                    let k = (g / beat).round();
                    (1.0..=3.0).contains(&k) && (g - k * beat).abs() < 0.06 * beat
                })
                .count()
                // Single gaps count double, so a rate twice too slow loses.
                + gaps.iter().filter(|&&g| (g - beat).abs() < 0.06 * beat).count()
        };
        let candidates: Vec<u32> = match self.forced_bph {
            Some(b) => vec![b],
            None => BPH_LIST.to_vec(),
        };
        let best = candidates.iter().map(|&b| (score(b), b)).max();
        let Some((s, bph)) = best else { return };
        // Most gaps must fit, most of them as single beats.
        if s < (gaps.len() * 3) / 2 {
            return;
        }
        let t = *self.loose.back().unwrap();
        self.lock = Some(Lock { bph, beat: 3600.0 / bph as f64 * fs, t0: t, last_idx: 0, last_t: t, hit: 1.0 });
        self.beats.clear();
        self.beats.push_back(Beat { idx: 0, t });
        self.loose.clear();
    }

    /// The fit over the last `window` seconds: from single ticks when they
    /// are clear, else from stacked beats (over at least 16 s).
    pub fn reading(&mut self, window: f64) -> Option<Reading> {
        let strong = self.tick_reading(window);
        self.ticks_ok = strong.is_some();
        // Once stacking, stay with it unless single ticks are clearly good:
        // flipping between the two makes the trace jump.
        let good = if self.stacked && self.stack.fitted.is_some() { 0.25 } else { 0.5 };
        if let Some(r) = strong
            && r.jitter <= good
        {
            self.stacked = false;
            return strong;
        }
        let scale = 1.0 + self.ppm * 1e-6;
        self.stack.update(window, scale, self.forced_bph);
        if let Some((bph, s, d, rms, beats, span)) = self.stack.fitted {
            self.stacked = true;
            let fs = self.fs_true();
            return Some(Reading {
                bph,
                rate: (3600.0 / bph as f64 / (s / fs) - 1.0) * 86400.0,
                beat_error: d.abs() / fs * 1000.0,
                beats,
                jitter: rms / fs * 1000.0,
                span: span / self.fs,
                stacked: true,
            });
        }
        self.stacked = false;
        // Single ticks this scattered are a lock on noise, or on the wrong
        // beat rate: no result is better than a wrong one.
        strong.filter(|r| r.jitter <= 1.0)
    }

    fn tick_reading(&mut self, window: f64) -> Option<Reading> {
        let l = self.lock?;
        let from = self.now() - window * self.fs;
        let pts: Vec<Beat> = self.beats.iter().filter(|b| b.t >= from).copied().collect();
        let (s, d, jitter, used, span) = fit(&pts)?;
        let fs = self.fs_true();
        let beat_s = s / fs;
        let nominal = 3600.0 / l.bph as f64;
        // Track the watch's own beat, so a fast one stays in the window.
        if let Some(lk) = self.lock.as_mut()
            && (s - lk.beat).abs() < 0.01 * lk.beat
        {
            lk.beat = s;
        }
        Some(Reading {
            bph: l.bph,
            rate: (nominal / beat_s - 1.0) * 86400.0,
            beat_error: d.abs() / fs * 1000.0,
            beats: used,
            jitter: jitter / fs * 1000.0,
            span: span / self.fs,
            stacked: false,
        })
    }

    /// Each beat's offset from a perfect watch, ms, since lock: (seconds
    /// since lock, offset, odd). A fast watch's beats come early, so the
    /// offset falls; the screen draws it upside down.
    pub fn trace(&self) -> Vec<(f64, f64, bool)> {
        if self.stacked {
            let Some((bph, ..)) = self.stack.fitted else { return Vec::new() };
            let Some(b0) = self.stack.beats.first().copied() else { return Vec::new() };
            let fs = self.fs_true();
            let nominal = 3600.0 / bph as f64 * fs;
            return self
                .stack
                .beats
                .iter()
                .map(|b| {
                    let off = b.t - b0.t - (b.idx - b0.idx) as f64 * nominal;
                    ((b.t - b0.t) / self.fs, off / fs * 1000.0, b.idx & 1 == 1)
                })
                .collect();
        }
        let Some(l) = self.lock else { return Vec::new() };
        let fs = self.fs_true();
        let nominal = 3600.0 / l.bph as f64 * fs;
        self.beats
            .iter()
            .map(|b| ((b.t - l.t0) / self.fs, (b.t - l.t0 - b.idx as f64 * nominal) / fs * 1000.0, b.idx & 1 == 1))
            .collect()
    }

}

/// Least squares t = a + s*i + d*odd, with one pass dropping outliers.
/// Returns (s samples per beat, d samples, rms residual, beats used, span).
pub(crate) fn fit(pts: &[Beat]) -> Option<(f64, f64, f64, usize, f64)> {
    let mut use_: Vec<bool> = vec![true; pts.len()];
    let mut out = None;
    for pass in 0..2 {
        let sel: Vec<&Beat> = pts.iter().zip(&use_).filter(|(_, u)| **u).map(|(b, _)| b).collect();
        let odd = sel.iter().filter(|b| b.idx & 1 == 1).count();
        if sel.len() < 8 || odd < 3 || sel.len() - odd < 3 {
            return out;
        }
        let i0 = sel[0].idx as f64;
        let t0 = sel[0].t;
        // Normal equations for columns [1, i, p].
        let (mut n, mut si, mut sp, mut sii, mut sip, mut spp) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let (mut st, mut sit, mut spt) = (0.0, 0.0, 0.0);
        for b in &sel {
            let i = b.idx as f64 - i0;
            let p = (b.idx & 1) as f64;
            let t = b.t - t0;
            n += 1.0;
            si += i;
            sp += p;
            sii += i * i;
            sip += i * p;
            spp += p * p;
            st += t;
            sit += i * t;
            spt += p * t;
        }
        let m = [[n, si, sp], [si, sii, sip], [sp, sip, spp]];
        let [a, s, d] = solve3(m, [st, sit, spt])?;
        let res: Vec<f64> = pts
            .iter()
            .map(|b| (b.t - t0) - (a + s * (b.idx as f64 - i0) + d * (b.idx & 1) as f64))
            .collect();
        let used: Vec<f64> = res.iter().zip(&use_).filter(|(_, u)| **u).map(|(r, _)| *r).collect();
        let rms = (used.iter().map(|r| r * r).sum::<f64>() / used.len() as f64).sqrt();
        let span = sel.last().unwrap().t - sel[0].t;
        out = Some((s, d, rms, used.len(), span));
        if pass == 0 {
            let mut abs: Vec<f64> = used.iter().map(|r| r.abs()).collect();
            abs.sort_by(f64::total_cmp);
            let mad = abs[abs.len() / 2];
            // At least 0.3 ms at 48 kHz, so a clean fit keeps everything.
            let lim = (5.0 * mad).max(15.0);
            for (u, r) in use_.iter_mut().zip(&res) {
                *u = r.abs() <= lim;
            }
        }
    }
    out
}

fn solve3(mut m: [[f64; 3]; 3], mut v: [f64; 3]) -> Option<[f64; 3]> {
    for c in 0..3 {
        let p = (c..3).max_by(|&a, &b| m[a][c].abs().total_cmp(&m[b][c].abs()))?;
        if m[p][c].abs() < 1e-12 {
            return None;
        }
        m.swap(c, p);
        v.swap(c, p);
        for r in 0..3 {
            if r != c {
                let f = m[r][c] / m[c][c];
                for k in c..3 {
                    m[r][k] -= f * m[c][k];
                }
                v[r] -= f * v[c];
            }
        }
    }
    Some([v[0] / m[0][0], v[1] / m[1][1], v[2] / m[2][2]])
}

/// Measures the audio clock against the system clock (which NTP keeps
/// right while the device has Wi-Fi). Each read of audio gives (system
/// time, samples so far); audio always arrives a little late, by a
/// varying buffer delay, so the earliest arrival in each bucket is the
/// truest, and a line through those gives the drift.
pub struct ClockCal {
    fs: f64,
    start: Option<(f64, u64)>,
    bucket_s: f64,
    bucket_start: f64,
    cur: Option<(f64, f64)>, // (time, d) with the least d
    pts: Vec<(f64, f64)>,
}

impl ClockCal {
    pub fn new(fs: f64) -> ClockCal {
        ClockCal { fs, start: None, bucket_s: 5.0, bucket_start: 0.0, cur: None, pts: Vec::new() }
    }

    /// `secs`: system monotonic time; `samples`: total samples read so far.
    pub fn feed(&mut self, secs: f64, samples: u64) {
        let (s0, n0) = *self.start.get_or_insert((secs, samples));
        let t = secs - s0;
        let d = t - (samples - n0) as f64 / self.fs;
        if t - self.bucket_start >= self.bucket_s {
            if let Some(p) = self.cur.take() {
                self.pts.push(p);
            }
            self.bucket_start = t;
        }
        if self.cur.is_none_or(|(_, cd)| d < cd) {
            self.cur = Some((t, d));
        }
    }

    pub fn elapsed(&self) -> f64 {
        self.pts.last().map_or(0.0, |p| p.0)
    }

    /// (ppm, ± ppm) once there is a minute of data. Positive ppm: the
    /// audio clock runs fast, which makes every watch look slow.
    pub fn estimate(&self) -> Option<(f64, f64)> {
        if self.pts.len() < 6 || self.elapsed() < 60.0 {
            return None;
        }
        let n = self.pts.len() as f64;
        let mx = self.pts.iter().map(|p| p.0).sum::<f64>() / n;
        let my = self.pts.iter().map(|p| p.1).sum::<f64>() / n;
        let sxx: f64 = self.pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
        let sxy: f64 = self.pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
        let k = sxy / sxx;
        let res: f64 = self.pts.iter().map(|p| (p.1 - my - k * (p.0 - mx)).powi(2)).sum();
        let se = (res / (n - 2.0).max(1.0) / sxx).sqrt();
        Some((-k * 1e6, 2.0 * se * 1e6))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48000.0;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
        fn gauss(&mut self) -> f64 {
            let (u, v) = (self.next().max(1e-12), self.next());
            (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
        }
    }

    struct Watch {
        bph: u32,
        rate: f64,      // s/day, + fast
        be_ms: f64,     // beat error
        tick: f64,      // tick loudness (i16 units)
        noise: f64,     // background rms
        clicks: f64,    // stray clicks per second
        miss: f64,      // chance a beat is too quiet to hear
        audio_ppm: f64, // the recorder's clock error
    }

    /// Sound of a watch: each beat three decaying bursts of 3-8 kHz
    /// (unlock, impulse, drop), tock a bit quieter, hum and hiss under it.
    fn record(w: &Watch, secs: f64, seed: u64) -> Vec<i16> {
        let fs = FS * (1.0 + w.audio_ppm * 1e-6); // samples per true second
        let n = (secs * FS) as usize;
        let mut buf = vec![0.0f64; n];
        let mut rng = Rng(seed);
        let beat = 3600.0 / w.bph as f64 / (1.0 + w.rate / 86400.0);
        let mut k = 0;
        loop {
            let half = if k % 2 == 1 { w.be_ms / 1000.0 } else { 0.0 };
            let t = 0.05 + k as f64 * beat + half + rng.gauss() * 15e-6;
            if t * fs > n as f64 - 2000.0 {
                break;
            }
            k += 1;
            if rng.next() < w.miss {
                continue;
            }
            let loud = w.tick * if k % 2 == 0 { 0.8 } else { 1.0 } * (0.85 + 0.3 * rng.next());
            for (dt, amp) in [(0.0, 0.7), (0.004, 1.0), (0.009, 0.5)] {
                let f = 3000.0 + 5000.0 * rng.next();
                let ph = rng.next() * 6.28;
                let start = (t + dt) * fs;
                let i0 = start.ceil() as usize;
                for i in i0..(i0 + 400).min(n) {
                    let tt = (i as f64 - start) / fs;
                    buf[i] += loud * amp * (-tt / 0.0008).exp() * (2.0 * 3.14159 * f * tt + ph).sin();
                }
            }
        }
        for (i, s) in buf.iter_mut().enumerate() {
            *s += w.noise * rng.gauss() + 800.0 * (2.0 * 3.14159 * 60.0 * i as f64 / FS).sin();
            if rng.next() < w.clicks / FS {
                *s += w.tick * 1.5 * (rng.next() - 0.5);
            }
        }
        buf.iter().map(|s| s.clamp(-32768.0, 32767.0) as i16).collect()
    }

    fn run(w: &Watch, secs: f64) -> (Analyzer, Option<Reading>) {
        let audio = record(w, secs, 0x9e3779b97f4a7c15 ^ w.bph as u64);
        let mut a = Analyzer::new(FS);
        // Feed in chunks as the app gets them.
        for c in audio.chunks(2400) {
            a.push(c);
        }
        let r = a.reading(secs);
        (a, r)
    }

    fn base() -> Watch {
        Watch {
            bph: 28800,
            rate: 6.0,
            be_ms: 0.8,
            tick: 3000.0,
            noise: 60.0,
            clicks: 0.0,
            miss: 0.0,
            audio_ppm: 0.0,
        }
    }

    #[test]
    fn clean_28800() {
        let (_, r) = run(&base(), 30.0);
        let r = r.expect("a reading");
        println!("{r:?}");
        assert_eq!(r.bph, 28800);
        assert!((r.rate - 6.0).abs() < 0.3, "{r:?}");
        assert!((r.beat_error - 0.8).abs() < 0.05, "{r:?}");
    }

    #[test]
    fn every_rate_locks() {
        for &bph in &[18000, 21600, 28800, 36000] {
            for &rate in &[-25.0, 0.0, 12.0] {
                let w = Watch { bph, rate, be_ms: 0.3, ..base() };
                let (_, r) = run(&w, 25.0);
                let r = r.unwrap_or_else(|| panic!("no reading at {bph} {rate}"));
                assert_eq!(r.bph, bph);
                assert!((r.rate - rate).abs() < 0.5, "{bph} {rate}: {r:?}");
            }
        }
    }

    #[test]
    fn noisy_room_with_missed_beats() {
        let w = Watch { tick: 900.0, noise: 120.0, clicks: 2.0, miss: 0.1, rate: -8.0, be_ms: 1.5, ..base() };
        let (a, r) = run(&w, 40.0);
        let r = r.expect("a reading");
        println!("{r:?} snr {}", a.snr());
        assert_eq!(r.bph, 28800);
        assert!((r.rate + 8.0).abs() < 1.0, "{r:?}");
        assert!((r.beat_error - 1.5).abs() < 0.15, "{r:?}");
    }

    #[test]
    fn faint_watch_in_a_noisy_room() {
        // Tick barely three times the hiss, as the built-in mic may hear it.
        let w = Watch { tick: 450.0, noise: 120.0, clicks: 3.0, miss: 0.15, rate: 3.0, be_ms: 0.6, ..base() };
        let (a, r) = run(&w, 60.0);
        let r = r.expect("a reading");
        println!("{r:?} snr {}", a.snr());
        assert_eq!(r.bph, 28800);
        assert!((r.rate - 3.0).abs() < 2.0, "{r:?}");
    }

    #[test]
    fn stacking_finds_a_watch_lost_in_the_hiss() {
        // Each tick about as loud as the hiss: too faint to hear one by one.
        for &(bph, rate, be) in &[(21600, 18.0, 0.5), (28800, -6.0, 1.2), (18000, 3.0, 0.0)] {
            let w = Watch { bph, rate, be_ms: be, tick: 140.0, noise: 120.0, clicks: 1.0, ..base() };
            // Slow watches tick less often, so take longer to stand out.
            let (a, r) = run(&w, if bph < 21600 { 55.0 } else { 40.0 });
            let r = r.unwrap_or_else(|| panic!("no reading for {bph}: z {} state {:?}", a.stack_z(), a.state()));
            println!("{bph}: {r:?} z {}", a.stack_z());
            assert!(r.stacked);
            assert_eq!(r.bph, bph);
            assert!((r.rate - rate).abs() < 2.0, "{r:?}");
            assert!((r.beat_error - be).abs() < 0.4, "{r:?}");
        }
    }

    #[test]
    fn chime_beside_the_mic_keeps_the_lock() {
        // The app's settle chime comes out of the speaker next to the mic,
        // thousands of times louder than a faint tick.
        let w = Watch { bph: 21600, rate: 15.0, be_ms: 0.4, tick: 150.0, noise: 120.0, clicks: 1.0, ..base() };
        let mut audio = record(&w, 150.0, 5);
        for i in 0..(0.4 * FS) as usize {
            let t = i as f64 / FS;
            let v = 9000.0 * ((2.0 * 3.14159 * 2100.0 * t).sin() + (2.0 * 3.14159 * 4200.0 * t).sin()) * (-t / 0.15).exp();
            let k = (70.0 * FS) as usize + i;
            audio[k] = (audio[k] as f64 + v).clamp(-32768.0, 32767.0) as i16;
        }
        let mut a = Analyzer::new(FS);
        let mut worst: f64 = 0.0;
        for (i, c) in audio.chunks(12000).enumerate() {
            a.push(c);
            let r = a.reading(120.0);
            let secs = (i + 1) as f64 * 0.25;
            if secs >= 70.0 {
                let r = r.unwrap_or_else(|| panic!("lost the watch at {secs} s"));
                assert!(!a.trace().is_empty(), "trace gone at {secs} s");
                worst = worst.max((r.rate - 15.0).abs());
            }
        }
        println!("worst rate error after the chime {worst:.2} s/d");
        assert!(worst < 2.0, "{worst}");
    }

    #[test]
    fn locks_within_a_few_seconds() {
        let audio = record(&base(), 10.0, 11);
        let mut a = Analyzer::new(FS);
        let mut at = None;
        for (i, c) in audio.chunks(480).enumerate() {
            a.push(c);
            // The app asks for a reading four times a second.
            if i % 25 == 0 {
                a.reading(30.0);
            }
            if at.is_none() && matches!(a.state(), State::Locked(_)) {
                at = Some(i as f64 * 0.01);
            }
        }
        println!("locked after {at:?} s");
        assert!(at.unwrap() < 3.0);
    }

    #[test]
    fn silence_gives_nothing() {
        let w = Watch { tick: 0.0, clicks: 0.5, ..base() };
        let (a, r) = run(&w, 20.0);
        assert!(r.is_none());
        assert_ne!(a.state(), State::Locked(28800));
    }

    #[test]
    fn clock_correction() {
        // A recorder 30 ppm fast makes a perfect watch read about 2.6 s/d slow.
        let w = Watch { rate: 0.0, audio_ppm: 30.0, ..base() };
        let audio = record(&w, 30.0, 7);
        let mut a = Analyzer::new(FS);
        a.push(&audio);
        let raw = a.reading(30.0).unwrap().rate;
        assert!((raw + 2.59).abs() < 0.3, "{raw}");
        a.ppm = 30.0;
        let fixed = a.reading(30.0).unwrap().rate;
        assert!(fixed.abs() < 0.3, "{fixed}");
    }

    #[test]
    fn calibration_finds_the_drift() {
        let mut c = ClockCal::new(FS);
        let mut rng = Rng(3);
        let ppm = 23.0;
        let mut samples = 0u64;
        let mut t = 0.0;
        // 15 minutes of reads every ~21 ms, each late by 1 to 40 ms.
        while t < 900.0 {
            t += 0.021;
            samples = (t * FS * (1.0 + ppm * 1e-6)) as u64;
            c.feed(1000.0 + t + 0.001 + 0.039 * rng.next(), samples);
        }
        let _ = samples;
        let (got, pm) = c.estimate().unwrap();
        println!("{got} ± {pm}");
        assert!((got - ppm).abs() < 2.0, "{got} ± {pm}");
    }

    #[test]
    fn trace_slopes_with_rate() {
        let (a, _) = run(&base(), 20.0);
        let tr = a.trace();
        let first = tr.iter().find(|p| !p.2).unwrap();
        let last = tr.iter().rev().find(|p| !p.2).unwrap();
        // 6 s/day fast is 69 µs a second early.
        let slope = (last.1 - first.1) / (last.0 - first.0);
        assert!((slope + 0.0694).abs() < 0.01, "{slope}");
    }
}
