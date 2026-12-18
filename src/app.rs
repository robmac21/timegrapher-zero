//! The Gh0st page: listens through the sound server (parec), feeds the
//! analyzer, and draws the readout and the beat trace.

use crate::tg::{Analyzer, BPH_LIST, ClockCal, Reading, State};
use gh0st_app::gfx::color::mix;
use gh0st_app::gfx::{Font, Rect};
use gh0st_app::prelude::*;
use std::collections::VecDeque;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdout, Command as Proc, Stdio};
use std::time::Instant;

const FS: f64 = 48000.0;

const RESET: u32 = 1;
const BPH: u32 = 2;
const WINDOW: u32 = 3;
const SCALE: u32 = 4;
const CALIBRATE: u32 = 5;
const PPM: u32 = 6;

const WINDOWS: [u32; 4] = [10, 30, 60, 120];
const SCALES: [f64; 6] = [1.0, 2.0, 5.0, 10.0, 20.0, 50.0];

/// A reading has settled once its rate has stayed this steady, s/day, for
/// this long: tighter and quicker from single ticks than from stacked
/// beats, which also must cover a minute of sound (or the whole window).
const STEADY_TICKS: f64 = 0.5;
const STEADY_STACKED: f64 = 1.0;
const SETTLE_TICKS_S: f64 = 12.0;
const SETTLE_STACKED_S: f64 = 20.0;
/// No running watch has a beat error anywhere near this, ms: a reading
/// over it means the tock was lost, so it is shown as "--" and never
/// settled on.
const BE_MAX_MS: f64 = 10.0;
const STACKED_SPAN_S: f64 = 60.0;

const NO_MIC: &str = "No microphone. Check Settings > Apps > Timegrapher, then press R.";

const K_PPM: &str = "timegrapher-zero.ppm";
const K_BPH: &str = "timegrapher-zero.bph";
const K_WINDOW: &str = "timegrapher-zero.window";
const K_SCALE: &str = "timegrapher-zero.scale";

struct Mic {
    child: Child,
    out: ChildStdout,
    watch: Watch,
}

pub struct App {
    a: Analyzer,
    mic: Option<Mic>,
    /// Why there's no sound, when there isn't.
    trouble: Option<String>,
    /// An odd byte left from the last read.
    carry: Option<u8>,
    /// Samples read since the app started.
    total: u64,
    reading: Option<Reading>,
    tick: Option<Timer>,
    /// 0 is Auto, then BPH_LIST.
    bph_i: usize,
    window_i: usize,
    scale_i: usize,
    cal: Option<ClockCal>,
    cal_est: Option<(f64, f64)>,
    epoch: Instant,
    /// The last settled reading, kept on screen after the watch is lifted.
    held: Option<Reading>,
    /// (seconds, rate) of the readings since the reading last dropped out.
    history: VecDeque<(f64, f64)>,
    /// The live reading is settled right now.
    settled: bool,
    /// The trace as last drawn; kept, dimmed, while the lock is briefly lost.
    trace: Vec<(f64, f64, bool)>,
    trace_live: bool,
    /// When the microphone started, and the samples read by then.
    mic_t0: Instant,
    mic_n0: u64,
    /// Least delay seen between real time and the audio read.
    lag_min: f64,
    /// Timer ticks in a row with the audio a second or more short.
    short: u8,
    /// When audio last went missing, for the status line.
    skipped: Option<Instant>,
}

impl App {
    pub fn new() -> App {
        App {
            a: Analyzer::new(FS),
            mic: None,
            trouble: None,
            carry: None,
            total: 0,
            reading: None,
            tick: None,
            bph_i: 0,
            window_i: 1,
            scale_i: 2,
            cal: None,
            cal_est: None,
            epoch: Instant::now(),
            held: None,
            history: VecDeque::new(),
            settled: false,
            trace: Vec::new(),
            trace_live: false,
            mic_t0: Instant::now(),
            mic_n0: 0,
            lag_min: f64::MAX,
            short: 0,
            skipped: None,
        }
    }

    /// Steady: the rate stayed within the band for the settle time, and a
    /// stacked reading covers enough sound to mean something.
    fn steady(&self, now: f64) -> bool {
        let Some(r) = self.reading else { return false };
        if r.beat_error > BE_MAX_MS {
            return false;
        }
        let Some(&(t0, _)) = self.history.front() else { return false };
        let (band, hold) = if r.stacked {
            let span = STACKED_SPAN_S.min(WINDOWS[self.window_i] as f64) - 5.0;
            if r.span < span {
                return false;
            }
            (STEADY_STACKED, SETTLE_STACKED_S)
        } else {
            (STEADY_TICKS, SETTLE_TICKS_S)
        };
        if now - t0 < hold - 0.5 {
            return false;
        }
        let recent = self.history.iter().filter(|h| h.0 >= now - hold);
        let (lo, hi) = recent.fold((f64::MAX, f64::MIN), |(lo, hi), h| (lo.min(h.1), hi.max(h.1)));
        hi - lo <= 2.0 * band
    }

    fn listen(&mut self, cx: &mut Cx) {
        if self.mic.is_some() {
            return;
        }
        // The sound server, never ALSA's hw: device (Gh0st rule 19).
        let spawned = Proc::new("parec")
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                // A deep buffer: a slow moment on the UI thread must never
                // cost samples, or the timing on either side of the gap
                // stops lining up. Latency doesn't matter here.
                "--latency-msec=1000",
                "--client-name=Timegrapher",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                let out = child.stdout.take().expect("piped stdout");
                // The SDK reaps it; its exit comes to `exited`.
                cx.adopt(child.id() as i32);
                let watch = cx.watch(out.as_raw_fd());
                self.mic = Some(Mic { child, out, watch });
                self.mic_t0 = Instant::now();
                self.mic_n0 = self.total;
                self.lag_min = f64::MAX;
                self.short = 0;
                self.trouble = None;
                self.carry = None;
                // Samples restart, so the analyzer does too.
                self.a = self.fresh();
                self.reading = None;
                self.cal = None;
                self.cal_est = None;
            }
            Err(_) => self.trouble = Some("Can't start parec (pulseaudio-utils).".into()),
        }
        if self.tick.is_none() {
            self.tick = Some(cx.every(250));
        }
        cx.keep_awake(true);
        cx.redraw();
    }

    fn hush(&mut self, cx: &mut Cx) {
        if let Some(mut m) = self.mic.take() {
            cx.unwatch(m.watch);
            let _ = m.child.kill();
        }
        if let Some(t) = self.tick.take() {
            cx.cancel(t);
        }
        cx.keep_awake(false);
    }

    fn fresh(&self) -> Analyzer {
        let mut a = Analyzer::new(FS);
        a.ppm = self.a.ppm;
        a.forced_bph = self.forced();
        a
    }

    fn forced(&self) -> Option<u32> {
        self.bph_i.checked_sub(1).map(|i| BPH_LIST[i])
    }

    fn bph_label(&self) -> String {
        match self.forced() {
            None => "Auto".into(),
            Some(b) => b.to_string(),
        }
    }

    /// Audio the sound server threw away can't be read late: the clock says
    /// more time passed than the samples cover, and stays that way. (A
    /// backlog only waiting to be read clears within a tick.) Ticks on
    /// either side of a gap no longer line up, so measure afresh.
    fn check_audio(&mut self) {
        if self.mic.is_none() {
            return;
        }
        let lag = self.mic_t0.elapsed().as_secs_f64() - (self.total - self.mic_n0) as f64 / FS;
        self.lag_min = self.lag_min.min(lag);
        if lag - self.lag_min > 1.0 {
            self.short += 1;
            if self.short >= 3 {
                self.lag_min = lag;
                self.short = 0;
                self.skipped = Some(Instant::now());
                let held = self.held;
                self.start_over();
                self.held = held;
            }
        } else {
            self.short = 0;
        }
    }

    fn start_over(&mut self) {
        self.a.forced_bph = self.forced();
        self.a.reset();
        self.reading = None;
        self.held = None;
        self.history.clear();
        self.settled = false;
        self.trace.clear();
        self.trace_live = false;
    }

    fn step(i: &mut usize, len: usize, step: Step) {
        *i = match step {
            Step::Prev => (*i + len - 1) % len,
            _ => (*i + 1) % len,
        };
    }

    fn save(&self, cx: &mut Cx) {
        let s = cx.settings();
        s.set_str(K_PPM, &format!("{:.2}", self.a.ppm));
        s.set_int(K_BPH, self.forced().map_or(0, |b| b as i64));
        s.set_int(K_WINDOW, WINDOWS[self.window_i] as i64);
        s.set_int(K_SCALE, self.scale_i as i64);
    }
}

impl Page for App {
    fn title(&self) -> &str {
        "Timegrapher"
    }

    fn icon(&self) -> &str {
        "clock"
    }

    fn about(&self) -> &str {
        "Hold a mechanical watch against the microphone. Shows its rate in seconds a day, \
         its beat error and a trace of every tick. The sound never leaves the device."
    }

    fn start(&mut self, cx: &mut Cx) {
        let s = cx.settings();
        if let Some(p) = s.get_str(K_PPM).and_then(|v| v.parse().ok()) {
            self.a.ppm = p;
        }
        if let Some(b) = s.get_int(K_BPH) {
            self.bph_i = BPH_LIST.iter().position(|&x| x as i64 == b).map_or(0, |i| i + 1);
        }
        if let Some(w) = s.get_int(K_WINDOW) {
            self.window_i = WINDOWS.iter().position(|&x| x as i64 == w).unwrap_or(1);
        }
        if let Some(z) = s.get_int(K_SCALE) {
            self.scale_i = (z.max(0) as usize).min(SCALES.len() - 1);
        }
        self.listen(cx);
    }

    fn front(&mut self, front: bool, cx: &mut Cx) {
        // Let go of the microphone while behind.
        if front {
            self.listen(cx);
        } else {
            self.hush(cx);
        }
    }

    fn stop(&mut self, cx: &mut Cx) {
        self.save(cx);
        self.hush(cx);
    }

    fn ready(&mut self, _: Watch, cx: &mut Cx) {
        let Some(m) = self.mic.as_mut() else { return };
        let mut buf = [0u8; 65536];
        // One read: the fd is readable, so it won't block.
        let n = match m.out.read(&mut buf[1..]) {
            Ok(0) | Err(_) => {
                let m = self.mic.take().unwrap();
                cx.unwatch(m.watch);
                self.trouble = Some(NO_MIC.into());
                cx.redraw();
                return;
            }
            Ok(n) => n,
        };
        // Join an odd byte from last time.
        let bytes = match self.carry.take() {
            Some(b) => {
                buf[0] = b;
                &buf[..n + 1]
            }
            None => &buf[1..n + 1],
        };
        if bytes.len() % 2 == 1 {
            self.carry = Some(bytes[bytes.len() - 1]);
        }
        let samples: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        self.a.push(&samples);
        self.total += samples.len() as u64;
        if let Some(c) = self.cal.as_mut() {
            c.feed(self.epoch.elapsed().as_secs_f64(), self.total);
        }
    }

    fn exited(&mut self, _pid: i32, _code: Option<i32>, cx: &mut Cx) {
        // Only a parec that died on its own; one we stopped is gone already.
        if let Some(m) = self.mic.take() {
            cx.unwatch(m.watch);
            self.trouble = Some(NO_MIC.into());
            cx.redraw();
        }
    }

    fn timer(&mut self, _: Timer, cx: &mut Cx) {
        self.check_audio();
        self.reading = self.a.reading(WINDOWS[self.window_i] as f64);
        let now = self.epoch.elapsed().as_secs_f64();
        match self.reading {
            Some(r) => {
                self.history.push_back((now, r.rate));
                while self.history.front().is_some_and(|h| h.0 < now - SETTLE_STACKED_S) {
                    self.history.pop_front();
                }
            }
            None => self.history.clear(),
        }
        let steady = self.steady(now);
        if let (true, Some(r)) = (steady, self.reading) {
            // Beep for a new result, not each time the same one steadies
            // again, so the watch can be lifted once it sounds.
            let band = if r.stacked { STEADY_STACKED } else { STEADY_TICKS };
            let new = !self.settled && self.held.is_none_or(|h| (h.rate - r.rate).abs() > 2.0 * band);
            if new {
                cx.sound(Sound::Notice);
            }
            self.held = Some(r);
        }
        self.settled = steady;
        let tr = self.a.trace();
        self.trace_live = !tr.is_empty();
        if self.trace_live {
            self.trace = tr;
        }
        if let Some(c) = &self.cal {
            self.cal_est = c.estimate();
        }
        cx.redraw();
    }

    fn commands(&self, c: &mut Commands) {
        c.add(Command::action(RESET, "Start over").keys("r").chip(5, "refresh-cw", "reset"));
        c.add(Command::choice(BPH, "Beat rate", self.bph_label()).keys("b"));
        c.add(Command::choice(WINDOW, "Average over", format!("{} s", WINDOWS[self.window_i])).keys("w").chip(
            6,
            "timer",
            "avg",
        ));
        c.add(Command::choice(SCALE, "Trace scale", format!("{} ms", SCALES[self.scale_i])).keys("- ="));
        c.add(Command::action(CALIBRATE, "Calibrate clock").keys("c").chip(7, "crosshair", "calib"));
        c.add(Command::action(PPM, "Clock correction").keys("p").opens());
    }

    fn command(&mut self, id: u32, step: Step, cx: &mut Cx) {
        match id {
            RESET => {
                self.start_over();
                if self.mic.is_none() {
                    self.listen(cx);
                }
            }
            BPH => {
                Self::step(&mut self.bph_i, BPH_LIST.len() + 1, step);
                self.start_over();
            }
            WINDOW => Self::step(&mut self.window_i, WINDOWS.len(), step),
            SCALE => Self::step(&mut self.scale_i, SCALES.len(), step),
            CALIBRATE => {
                if self.cal.is_none() {
                    self.cal = Some(ClockCal::new(FS));
                    self.cal_est = None;
                }
            }
            PPM => {
                let d = Dialog::text("Clock correction, ppm", "0")
                    .value(&format!("{:.2}", self.a.ppm))
                    .yes("save");
                cx.ask(PPM, d);
            }
            _ => {}
        }
        self.save(cx);
        cx.redraw();
    }

    fn answer(&mut self, id: u32, answer: Answer, cx: &mut Cx) {
        if let (PPM, Answer::Yes(v)) = (id, answer) {
            match v.trim().parse::<f64>() {
                Ok(p) if p.abs() < 2000.0 => {
                    self.a.ppm = p;
                    self.save(cx);
                    cx.toast_tone(Tone::Ok, "Saved");
                }
                _ => cx.toast_tone(Tone::Warning, "Type a number, like 12.5 or -8"),
            }
        }
    }

    fn key(&mut self, key: Key, cx: &mut Cx) {
        match key {
            Key::Left if self.scale_i > 0 => self.scale_i -= 1,
            Key::Right if self.scale_i + 1 < SCALES.len() => self.scale_i += 1,
            Key::Enter if self.cal.is_some() => {
                if let Some((p, _)) = self.cal_est {
                    self.a.ppm = p;
                    self.cal = None;
                    self.save(cx);
                    cx.toast_tone(Tone::Ok, &format!("Clock correction {p:+.1} ppm saved"));
                }
            }
            _ => return,
        }
        cx.redraw();
    }

    fn back(&mut self, cx: &mut Cx) -> bool {
        if self.cal.take().is_some() {
            cx.redraw();
            return false;
        }
        true
    }

    fn can_back(&self) -> bool {
        self.cal.is_some()
    }

    fn draw(&self, ui: &mut Ui) {
        if let Some(why) = &self.trouble {
            ui.message("mic", why);
            return;
        }
        if let Some(c) = &self.cal {
            self.draw_cal(ui, c);
            return;
        }
        let a = ui.area();
        let t = *ui.theme();
        let pad = t.m.pad.max(4);
        let left_w = 128;
        let left = Rect::new(a.x + pad, a.y + pad / 2, left_w - pad, a.h - pad);
        let plot = Rect::new(a.x + left_w, a.y + pad / 2, a.w - left_w - pad, a.h - pad);

        // Readout: the live reading until one settles, then the settled one,
        // which stays after the watch is lifted.
        let shown = if self.settled { self.reading } else { self.held.or(self.reading) };
        let (rate, be, bph) = match shown {
            Some(r) => (
                format!("{:+.1}", r.rate),
                if r.beat_error > BE_MAX_MS { "--".into() } else { format!("{:.1} ms", r.beat_error) },
                r.bph.to_string(),
            ),
            None => ("--".into(), "--".into(), "--".into()),
        };
        // A beat rate set by hand (B) is easy to miss, and wrong for any
        // other watch: say so.
        let bph = match self.forced() {
            Some(b) if shown.is_none() => format!("{b} set"),
            Some(_) => format!("{bph} set"),
            None => bph,
        };
        let big: Font = t.f.big;
        let small: Font = t.f.small;
        let body: Font = t.f.body;
        let c = ui.canvas();
        let mut y = left.y + big.cap();
        let rate_col = match shown {
            Some(r) if r.jitter > 0.6 => t.c.muted,
            Some(_) => t.c.fg,
            None => t.c.muted,
        };
        let x_end = big.draw(c, left.x, y, &rate, rate_col);
        small.draw(c, x_end + 3, y, "s/d", t.c.muted);
        y += small.cap() + 8;
        // Labels at the left, values against the right edge, so neither
        // depends on how wide the other turns out in this font.
        let right = left.x + left.w - 6;
        let line = |c: &mut gh0st_app::gfx::Canvas, y: i32, label: &str, value: &str| {
            small.draw(c, left.x, y, label, t.c.muted);
            let vx = (right - body.measure(value)).max(left.x + small.measure(label) + 4);
            body.draw(c, vx, y, value, t.c.fg);
        };
        y += body.cap() + 4;
        line(c, y, "Beat err", &be);
        y += body.cap() + 7;
        line(c, y, "Beat", &bph);
        y += body.cap() + 7;
        let (status, tone) = match (self.a.state(), self.reading) {
            _ if self.skipped.is_some_and(|s| s.elapsed().as_secs() < 5) => ("Audio skipped", t.c.warning),
            _ if self.settled => ("Settled", t.c.ok),
            _ if self.held.is_some() => ("Held, R clears", t.c.info),
            // Too faint for single ticks: averaged over 30 s or more.
            (_, Some(r)) if r.stacked => ("Faint, stacking", t.c.warning),
            (_, Some(r)) if r.jitter <= 0.2 => ("Good signal", t.c.ok),
            (_, Some(r)) if r.jitter <= 0.6 => ("Fair signal", t.c.warning),
            (_, Some(_)) => ("Noisy, hold closer", t.c.critical),
            (State::Locked(_), None) => ("Counting beats", t.c.info),
            (State::Finding, None) => ("Finding beat", t.c.info),
            _ => ("Listening", t.c.muted),
        };
        small.draw(c, left.x, y, status, tone);

        // Level meter along the bottom of the readout.
        let mh = 4;
        let my = left.y + left.h - mh;
        let level = ((self.a.level().max(1.0)).ln() / 30f32.ln()).clamp(0.0, 1.0);
        c.fill(Rect::new(left.x, my, left.w - 6, mh), t.c.surface);
        c.fill(Rect::new(left.x, my, ((left.w - 6) as f32 * level) as i32, mh), t.c.accent);

        self.draw_trace(ui, plot);
    }
}

impl App {
    /// Beats as dots: time across, newest at the right; offset from a
    /// perfect watch up and down, fast going up. The two lines are tick
    /// and tock; the gap between them is the beat error. Dots past the
    /// edge wrap round, as on a paper timegrapher.
    fn draw_trace(&self, ui: &mut Ui, r: Rect) {
        let t = *ui.theme();
        let small: Font = t.f.small;
        let c = ui.canvas();
        c.round_rect(r, t.m.radius_small, t.c.surface);
        let mid = r.y + r.h / 2;
        c.hline(r.x + 2, r.x + r.w - 2, mid, mix(t.c.surface, t.c.border, 160));

        let scale = SCALES[self.scale_i];
        let span = WINDOWS[self.window_i] as f64;
        self.draw_dots(c, r, mid, scale, span, &t);

        // Labels last, each on a patch of the plot's own colour, so dots
        // never run through them.
        let label = format!("{} {} ms", if small.drawable("±") { "±" } else { "+/-" }, scale);
        let sl = format!("{span:.0} s");
        for (x, base, text) in [
            (r.x + 4, r.y + small.cap() + 3, label.as_str()),
            (r.x + r.w - 4 - small.measure(&sl), r.y + r.h - 4, sl.as_str()),
        ] {
            c.fill(Rect::new(x - 2, base - small.cap() - 2, small.measure(text) + 4, small.cap() + 4), t.c.surface);
            small.draw(c, x, base, text, t.c.muted);
        }
    }

    fn draw_dots(&self, c: &mut gh0st_app::gfx::Canvas, r: Rect, mid: i32, scale: f64, span: f64, t: &gh0st_app::gfx::Theme) {
        let pts = &self.trace;
        let Some(&(now, _, _)) = pts.last() else { return };
        // Centre on the newest even beat, so the line ends mid-screen.
        let Some(&(_, base, _)) = pts.iter().rev().find(|p| !p.2) else { return };
        let inner = Rect::new(r.x + 3, r.y + 3, r.w - 6, r.h - 6);
        for &(ts, off, odd) in pts.iter().rev() {
            let age = now - ts;
            if age > span {
                break;
            }
            let x = inner.x + inner.w - 1 - ((age / span) * (inner.w - 1) as f64) as i32;
            // Fast is early, so negative offsets go up.
            let mut v = -(off - base);
            v = (v + scale).rem_euclid(2.0 * scale) - scale;
            let y = mid - (v / scale * (inner.h / 2) as f64) as i32;
            let mut ink = if odd { t.c.info } else { t.c.accent };
            if !self.trace_live {
                // The last trace, kept while the watch is found again.
                ink = mix(t.c.surface, ink, 110);
            }
            c.fill(Rect::new(x, y.clamp(inner.y, inner.y + inner.h - 2), 2, 2), ink);
        }
    }

    fn draw_cal(&self, ui: &mut Ui, c: &ClockCal) {
        ui.heading("Calibrating the clock");
        let mins = c.elapsed() / 60.0;
        match self.cal_est {
            Some((p, pm)) => {
                ui.readout("Correction", &format!("{p:+.1} ppm  (+/- {pm:.1})"));
                ui.readout("Time", &format!("{mins:.0} min"));
                ui.note("Enter saves it, Esc cancels. Wait until the +/- is under 1.");
            }
            None => {
                ui.readout("Time", &format!("{mins:.1} min"));
                ui.note(
                    "Compares the audio clock with network time. Keep Wi-Fi on and leave it \
                     for 15 minutes or more. No watch needed.",
                );
            }
        }
    }
}
