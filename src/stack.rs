//! The faint-tick mode: when single ticks are lost in the hiss, stack many
//! beats on top of each other so the ticks add up and the hiss averages out.
//!
//! The filtered sound's envelope is kept at 8 kHz. To find the watch, the
//! last 40 s are folded at every beat rate and a spread of rates; the fold
//! with the sharpest peak wins. To measure, the window is folded into a
//! template (tick and tock as two peaks), then each 2 s piece is folded
//! the same way and lined up against the template. Where each piece's tick
//! and tock fall gives one tick and one tock time per piece, and those go
//! through the same line fit as single ticks: the slope is the rate, the
//! tick-tock offset the beat error.
//!
//! Std only, like `tg`.

use crate::tg::{Beat, fit};
use std::collections::VecDeque;

/// Envelope samples per input sample: 48 kHz in, 8 kHz kept.
pub const DEC: usize = 6;
/// Envelope kept, seconds.
const KEEP_S: f64 = 130.0;
/// Audio folded to find the watch, seconds.
const SEARCH_S: f64 = 40.0;
/// Length of each piece lined up against the template, seconds.
const PIECE_S: f64 = 2.0;
/// No envelope sample counts for more than this many times the usual level.
/// A faint tick peaks at two to four.
const CLIP: f32 = 6.0;

/// Tick plus tock, in units of the hiss, to lock on and to stay locked.
/// Pure hiss reaches about 11 at its luckiest (`tests::hiss_alone`), so a
/// find must also show up in both halves of the audio, in the same place.
pub const FIND_Z: f64 = 10.0;
const KEEP_Z: f64 = 9.0;

pub struct Stack {
    fs8: f64,
    acc: f32,
    /// Typical envelope level, from clipped samples.
    level: f32,
    accn: usize,
    env: VecDeque<f32>,
    /// 8 kHz index of env[0].
    start: u64,
    /// (bph, full period in 8 kHz samples).
    lock: Option<(u32, f64)>,
    last_search: u64,
    last_calc: u64,
    misses: u32,
    /// Just found: the period is only good to a few s/day yet.
    fresh: bool,
    /// Measurements left that may refine the period several times over.
    young: u8,
    /// Tick plus tock in the last fold, in units of the hiss.
    pub z: f64,
    /// Tick and tock times (48 kHz samples) from the last measurement.
    pub beats: Vec<Beat>,
    /// (bph, samples per beat, beat-error samples, rms, beats, span), 48 kHz.
    pub fitted: Option<(u32, f64, f64, f64, usize, f64)>,
}

impl Stack {
    pub fn new(fs: f64) -> Stack {
        Stack {
            fs8: fs / DEC as f64,
            acc: 0.0,
            level: 0.0,
            accn: 0,
            env: VecDeque::new(),
            start: 0,
            lock: None,
            last_search: 0,
            last_calc: 0,
            misses: 0,
            fresh: false,
            young: 0,
            z: 0.0,
            beats: Vec::new(),
            fitted: None,
        }
    }

    pub fn reset(&mut self) {
        // Indices run on from where they were.
        self.start = self.end();
        self.env.clear();
        self.lock = None;
        self.misses = 0;
        self.z = 0.0;
        self.beats.clear();
        self.fitted = None;
    }

    pub fn locked(&self) -> Option<u32> {
        self.lock.map(|l| l.0)
    }

    /// One filtered sample's size.
    #[inline]
    pub fn push(&mut self, v: f32) {
        self.acc += v;
        self.accn += 1;
        if self.accn == DEC {
            let e = self.acc / DEC as f32;
            // Anything far louder than usual (the app's own chime from the
            // speaker beside the mic, a cough, a knock) is cut down to size,
            // or it would swamp two minutes of faint ticks.
            if self.level == 0.0 {
                self.level = e;
            }
            let e = e.min(self.level * CLIP);
            self.level += (e - self.level) / (2.0 * self.fs8 as f32);
            self.env.push_back(e);
            self.acc = 0.0;
            self.accn = 0;
            if self.env.len() as f64 > KEEP_S * self.fs8 {
                self.env.pop_front();
                self.start += 1;
            }
        }
    }

    fn end(&self) -> u64 {
        self.start + self.env.len() as u64
    }

    /// Find the watch if not locked, else measure; at most once a second.
    /// `scale` is the clock correction (1 + ppm·1e-6).
    pub fn update(&mut self, window_s: f64, scale: f64, forced: Option<u32>) {
        let end = self.end();
        if self.lock.is_none() && end - self.last_search >= (3.0 * self.fs8) as u64 {
            self.last_search = end;
            self.search(scale, forced);
            self.last_calc = 0;
        }
        // Every 2 s: plenty for a reading, and light on a slow CPU.
        if self.lock.is_some() && end - self.last_calc >= (2.0 * self.fs8) as u64 {
            self.last_calc = end;
            // A fresh find's period is only rough: for the first few
            // measurements, measure again with the better one until it
            // settles. After that, once is enough.
            let runs = if self.young > 0 {
                self.young -= 1;
                3
            } else {
                1
            };
            for _ in 0..runs {
                let before = self.lock.map(|l| l.1);
                self.measure(window_s.max(30.0));
                match (before, self.lock.map(|l| l.1)) {
                    (Some(a), Some(b)) if (a - b).abs() > 2e-6 * a => continue,
                    _ => break,
                }
            }
        }
    }

    fn search(&mut self, scale: f64, forced: Option<u32>) {
        let n = self.env.len();
        let take = n.min((SEARCH_S * self.fs8) as usize);
        if (take as f64) < 8.0 * self.fs8 {
            return;
        }
        // Down to 1 kHz: 1 ms bins are fine for finding, and cheap.
        let src: Vec<f32> = self.env.range(n - take..).copied().collect();
        let mut x: Vec<f32> = src.chunks_exact(8).map(|c| c.iter().sum::<f32>() / 8.0).collect();
        let mean = x.iter().sum::<f32>() / x.len() as f32;
        x.iter_mut().for_each(|v| *v -= mean);
        let fs1 = self.fs8 / 8.0 * scale;
        // Fold 2 s blocks once per base rate; nearby rates then only shift
        // the blocks against each other instead of folding again.
        let block = (2.0 * self.fs8 / 8.0) as usize;
        let nblk = x.len() / block;
        if nblk < 4 {
            return;
        }
        let x = &x[..nblk * block];
        let cands: Vec<u32> = match forced {
            Some(b) => vec![b],
            None => crate::tg::BPH_LIST.to_vec(),
        };
        // The sharpest few by a quick measure, then judged properly.
        let mut top: Vec<(f32, u32, f64, Vec<f32>)> = Vec::new();
        for &bph in &cands {
            for base in (-5..=5).map(|k| k as f64 * 48.0) {
                let p = 7200.0 / bph as f64 / (1.0 + base / 86400.0) * fs1;
                let nb = p.ceil() as usize;
                let mut sums = vec![0f32; nblk * nb];
                let mut cnts = vec![0u32; nblk * nb];
                let mut ph = 0.0;
                for (i, &v) in x.iter().enumerate() {
                    let k = i / block * nb + (ph as usize).min(nb - 1);
                    sums[k] += v;
                    cnts[k] += 1;
                    ph += 1.0;
                    if ph >= p {
                        ph -= p;
                    }
                }
                // ±24 s/day around the base in 4 s steps.
                for off in (-6..=6).map(|k| k as f64 * 4.0) {
                    let mut tot = vec![0f32; nb];
                    let mut cnt = vec![0u32; nb];
                    for k in 0..nblk {
                        // A faster watch's ticks come earlier block by block.
                        let mid = (k as f64 + 0.5) * block as f64;
                        let sh = (-mid * off / 86400.0).round() as isize;
                        let row = k * nb;
                        for j in 0..nb {
                            let src = (j as isize + sh).rem_euclid(nb as isize) as usize;
                            tot[j] += sums[row + src];
                            cnt[j] += cnts[row + src];
                        }
                    }
                    let prof: Vec<f32> =
                        tot.iter().zip(&cnt).map(|(s, &c)| if c > 0 { s / c as f32 } else { 0.0 }).collect();
                    let q = quick_z(&prof);
                    if top.len() < 16 || q > top[top.len() - 1].0 {
                        top.push((q, bph, base + off, prof));
                        top.sort_by(|a, b| b.0.total_cmp(&a.0));
                        top.truncate(16);
                    }
                }
            }
        }
        let mut best = (0.0, 0u32, 0.0);
        for (_, bph, r, prof) in &top {
            let z = score(prof) as f64;
            if z > best.0 {
                best = (z, *bph, *r);
            }
        }
        self.z = best.0;
        if best.0 >= FIND_Z && both_halves(x, 7200.0 / best.1 as f64 / (1.0 + best.2 / 86400.0) * fs1) {
            let (_, bph, r) = best;
            self.lock = Some((bph, 7200.0 / bph as f64 / (1.0 + r / 86400.0) * self.fs8 * scale));
            self.misses = 0;
            self.fresh = true;
            self.young = 3;
        }
    }

    fn measure(&mut self, window_s: f64) {
        let Some((bph, p)) = self.lock else { return };
        let n = self.env.len();
        let take = n.min((window_s * self.fs8) as usize);
        // The fainter the watch, the longer each piece must be to show it:
        // aim for a tick plus tock of 5 in each, from the last fold's.
        let want = if self.z > 0.0 { take as f64 * (5.0 / self.z).powi(2) } else { 0.0 };
        let piece = want.clamp(PIECE_S * self.fs8, take as f64 / 4.0) as usize;
        // Whole pieces only, the newest ending now.
        let pieces = take / piece.max(1);
        if pieces < 4 {
            return;
        }
        let take = pieces * piece;
        let g0 = self.end() - take as u64; // 8 kHz index of the first sample
        let mut x: Vec<f32> = self.env.range(n - take..).copied().collect();
        let mean = x.iter().sum::<f32>() / x.len() as f32;
        x.iter_mut().for_each(|v| *v -= mean);
        // A fresh find is good to a few s/day: try either side of it in
        // 1 s/day steps at full resolution and keep the sharpest.
        let p = if self.fresh {
            self.fresh = false;
            let best = (-5..=5)
                .map(|k| p / (1.0 + k as f64 / 86400.0))
                .map(|q| (score(&fold(&x, (g0 as f64) % q, q)), q))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map_or(p, |b| b.1);
            self.lock = Some((bph, best));
            best
        } else {
            p
        };
        let ph0 = (g0 as f64) % p;

        let raw = fold(&x, ph0, p);
        let z = score(&raw) as f64;
        let tpl = smooth(&raw);
        self.z = z;
        if z < KEEP_Z {
            self.misses += 1;
            // Several seconds of poor fits, not one: a cough or a bump
            // shouldn't throw the watch away.
            if self.misses >= 6 {
                self.lock = None;
                self.beats.clear();
                self.fitted = None;
            }
            return;
        }
        self.misses = 0;
        let nb = tpl.len();
        let a = argmax(&tpl, 0, nb);
        // The other half of the beat: half a period on, give or take.
        let b = {
            let lo = a + nb / 4;
            let i = argmax(&tpl, lo, nb / 2);
            i % nb
        };
        let rel_b = (b + nb - a) % nb;
        let reach = (nb / 8).min(120) as isize; // ±15 ms of the peak
        let lag_max = (nb / 10).min(32) as isize; // ±4 ms of drift

        let mut beats = Vec::with_capacity(pieces * 2);
        for k in 0..pieces {
            let seg = &x[k * piece..(k + 1) * piece];
            let gs = g0 + (k * piece) as u64;
            let prof = smooth(&fold(seg, (gs as f64) % p, p));
            let la = best_lag(&prof, &tpl, a, reach, lag_max);
            let lb = best_lag(&prof, &tpl, b, reach, lag_max);
            // The period this piece's middle falls in.
            let gc = gs as f64 + piece as f64 / 2.0;
            let m = ((gc - a as f64) / p).round();
            let base = m * p + a as f64;
            let to48 = DEC as f64;
            if let Some(la) = la {
                beats.push(Beat { idx: 2 * m as i64, t: (base + la) * to48 });
            }
            if let Some(lb) = lb {
                beats.push(Beat { idx: 2 * m as i64 + 1, t: (base + rel_b as f64 + lb) * to48 });
            }
        }
        beats.sort_by_key(|b| b.idx);
        if let Some((s, d, rms, _, span)) = fit(&beats) {
            // Follow the watch's own period from now on.
            let p_new = 2.0 * s / DEC as f64;
            // Only from a clean fit, and never far: a few bad pieces must
            // not walk the lock off the watch.
            if rms < 1.5e-3 * self.fs8 * DEC as f64 && (p_new - p).abs() < 5e-4 * p {
                self.lock = Some((bph, p_new));
            }
            let nbeats = (span / s) as usize;
            self.fitted = Some((bph, s, d, rms, nbeats, span));
        }
        self.beats = beats;
    }
}

/// Hiss can line up by luck in one stretch of audio; a watch is there all
/// the time. Fold each half on its own: both must show the tick and the
/// tock, with the tick in the same place (within 2 ms).
fn both_halves(x: &[f32], p: f64) -> bool {
    let h = x.len() / 2;
    let f1 = fold(&x[..h], 0.0, p);
    let f2 = fold(&x[h..], (h as f64) % p, p);
    let (t1, k1, _) = judge(&f1);
    let (t2, k2, _) = judge(&f2);
    let n = f1.len();
    let (a1, a2) = (argmax(&smooth(&f1), 0, n), argmax(&smooth(&f2), 0, n));
    // 1 kHz bins: within 3 ms. The halves may swap which peak is the
    // taller, so either peak counts.
    let close = |a: usize, b: usize| {
        let d = (a + n - b) % n;
        d.min(n - d) <= 3
    };
    let other = (a2 + n / 2) % n;
    t1 >= 4.0 && t2 >= 4.0 && k1 >= 2.0 && k2 >= 2.0 && (close(a1, a2) || close(a1, other) || {
        // the second half's tock may sit a beat error away from n/2
        let tock2 = argmax(&smooth(&f2), (a2 + n / 2 + n - n / 8) % n, n / 4);
        close(a1, tock2)
    })
}

/// Mean of `x` in `ceil(p)` phase bins, the first sample at phase `ph0`.
fn fold(x: &[f32], ph0: f64, p: f64) -> Vec<f32> {
    let nb = p.ceil() as usize;
    let mut sum = vec![0f32; nb];
    let mut cnt = vec![0u32; nb];
    let mut ph = ph0;
    for &v in x {
        let i = (ph as usize).min(nb - 1);
        sum[i] += v;
        cnt[i] += 1;
        ph += 1.0;
        if ph >= p {
            ph -= p;
        }
    }
    sum.iter().zip(&cnt).map(|(s, &c)| if c > 0 { s / c as f32 } else { 0.0 }).collect()
}

/// The fold's peaks in units of the hiss: (highest, the one half a
/// period on, the highest between them). A fold at the right rate shows two
/// peaks a swing: the tick, and half a
/// period on, the tock. One peak means the rate tried is twice the
/// watch's; peaks between them too mean it is half.
fn judge(f: &[f32]) -> (f32, f32, f32) {
    let v = smooth(f);
    let n = v.len();
    // In units of the hiss: median and spread of the bins, which the few
    // peak bins barely move.
    let mut sorted = v.clone();
    sorted.sort_by(f32::total_cmp);
    let med = sorted[n / 2];
    let mut dev: Vec<f32> = v.iter().map(|x| (x - med).abs()).collect();
    dev.sort_by(f32::total_cmp);
    let sd = (dev[n / 2] * 1.4826).max(1e-9);
    let v: Vec<f32> = v.iter().map(|x| (x - med) / sd).collect();
    let a = argmax(&v, 0, n);
    let near = |c: usize, half: usize| v[argmax(&v, c + n - half, 2 * half)];
    let tock = near(a + n / 2, n / 8);
    let between = near(a + n / 4, n / 16).max(near(a + 3 * n / 4, n / 16));
    (v[a], tock, between)
}

/// How surely a fold shows a watch at the rate tried: the tick and the
/// tock together, in units of the hiss. Zero when the peaks don't fit a
/// watch at this rate (see `judge`).
pub fn score(f: &[f32]) -> f32 {
    let (top, tock, between) = judge(f);
    if tock >= (0.3 * top).max(2.5) && between < (0.5 * tock).max(4.0) { top + tock } else { 0.0 }
}

/// Highest bin over the mean, in standard deviations: quick, for sorting.
fn quick_z(v: &[f32]) -> f32 {
    let n = v.len() as f32;
    let mean = v.iter().sum::<f32>() / n;
    let sd = (v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n).sqrt();
    let max = v.iter().copied().fold(f32::MIN, f32::max);
    if sd > 0.0 { (max - mean) / sd } else { 0.0 }
}

/// Three-bin running mean, wrapping round.
fn smooth(v: &[f32]) -> Vec<f32> {
    let n = v.len();
    (0..n).map(|i| (v[(i + n - 1) % n] + v[i] + v[(i + 1) % n]) / 3.0).collect()
}

/// Index of the largest of `len` bins from `from`, wrapping round.
fn argmax(v: &[f32], from: usize, len: usize) -> usize {
    let n = v.len();
    (from..from + len).max_by(|&i, &j| v[i % n].total_cmp(&v[j % n])).unwrap_or(from) % n
}

/// Shift of `prof` against `tpl` around bin `at`, in bins with a fraction;
/// None if the match isn't there.
fn best_lag(prof: &[f32], tpl: &[f32], at: usize, reach: isize, lag_max: isize) -> Option<f64> {
    let n = prof.len() as isize;
    let w = |i: isize| ((i % n) + n) % n;
    let corr = |l: isize| -> f64 {
        (-reach..=reach).map(|j| prof[w(at as isize + j + l) as usize] as f64 * tpl[w(at as isize + j) as usize] as f64).sum()
    };
    let cs: Vec<f64> = (-lag_max..=lag_max).map(corr).collect();
    let (i, &c) = cs.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    if c <= 0.0 || i == 0 || i == cs.len() - 1 {
        return None; // no match, or it ran off the edge
    }
    let (y0, y1, y2) = (cs[i - 1], cs[i], cs[i + 1]);
    let den = y0 - 2.0 * y1 + y2;
    let frac = if den < 0.0 { 0.5 * (y0 - y2) / den } else { 0.0 };
    Some(i as f64 - lag_max as f64 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The best score pure hiss reaches over every rate tried, so FIND_Z
    /// sits safely above it.
    #[test]
    fn hiss_alone() {
        let mut worst: f64 = 0.0;
        for seed in 1..6u64 {
            let mut st = Stack::new(48000.0);
            let mut r = seed.wrapping_mul(0x9e3779b97f4a7c15);
            for _ in 0..(20 * 48000) {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                st.push(((r >> 40) as f32 / (1u64 << 24) as f32) * 100.0);
            }
            st.update(30.0, 1.0, None);
            println!("seed {seed}: best {:.2} locked {:?}", st.z, st.locked());
            worst = worst.max(st.z);
            assert!(st.locked().is_none());
        }
        println!("worst {worst:.2} against FIND_Z {FIND_Z}");
    }
}
