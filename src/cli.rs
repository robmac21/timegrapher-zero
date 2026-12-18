//! `timegrapher-zero --analyze [file.wav] [--bph N] [--ppm X]`
//!
//! Runs the same analyzer on a recording, or on raw 48 kHz s16le mono from
//! stdin, and prints a reading every two seconds. Handy on a Mac with a
//! recording of a watch, or on the device over SSH:
//!
//!     parec --raw --format=s16le --rate=48000 --channels=1 | timegrapher-zero --analyze
//!
//! Std only, like `tg`.

use crate::tg::{Analyzer, State};
use std::io::Read;

pub fn main(args: &[String]) -> i32 {
    let mut path = None;
    let mut bph = None;
    let mut ppm = 0.0;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bph" => bph = it.next().and_then(|v| v.parse().ok()),
            "--ppm" => ppm = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            "-" => path = None,
            p if !p.starts_with("--") => path = Some(p.to_string()),
            _ => {}
        }
    }
    let (rate, samples) = match &path {
        Some(p) => match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| wav(&b)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{p}: {e}");
                return 1;
            }
        },
        None => {
            // Stream stdin as it comes.
            return stream(bph, ppm);
        }
    };
    let mut a = Analyzer::new(rate as f64);
    a.forced_bph = bph;
    a.ppm = ppm;
    let step = rate as usize * 2;
    for (i, c) in samples.chunks(step).enumerate() {
        a.push(c);
        report(&mut a, (i + 1) as f64 * 2.0);
    }
    0
}

fn stream(bph: Option<u32>, ppm: f64) -> i32 {
    let mut a = Analyzer::new(48000.0);
    a.forced_bph = bph;
    a.ppm = ppm;
    let mut stdin = std::io::stdin().lock();
    let mut buf = vec![0u8; 48000 * 2 * 2];
    let mut fill = 0;
    let mut secs = 0.0;
    loop {
        match stdin.read(&mut buf[fill..]) {
            Ok(0) | Err(_) => return 0,
            Ok(n) => fill += n,
        }
        if fill == buf.len() {
            let s: Vec<i16> = buf.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            a.push(&s);
            secs += 2.0;
            report(&mut a, secs);
            fill = 0;
        }
    }
}

fn report(a: &mut Analyzer, secs: f64) {
    let state = a.state();
    match (state, a.reading(30.0)) {
        (_, Some(r)) => println!(
            "{secs:6.0}s  {} bph  {:+6.1} s/d  beat error {:.2} ms  ({} beats, jitter {:.2} ms, snr {:.1}){}",
            r.bph,
            r.rate,
            r.beat_error,
            r.beats,
            r.jitter,
            a.snr(),
            if r.stacked { "  stacked" } else { "" }
        ),
        (State::Locked(b), None) => println!("{secs:6.0}s  locked on {b} bph, gathering beats"),
        (State::Finding, _) => println!("{secs:6.0}s  hearing ticks, finding the beat (snr {:.1})", a.snr()),
        _ => println!("{secs:6.0}s  listening (snr {:.1})", a.snr()),
    }
}

/// 16-bit PCM WAV, any rate, mono or the first channel.
fn wav(b: &[u8]) -> Result<(u32, Vec<i16>), String> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let (mut i, mut fmt) = (12, None);
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32_at(i + 4) as usize;
        let body = i + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            fmt = Some((u16_at(body), u16_at(body + 2), u32_at(body + 4), u16_at(body + 14)));
        } else if id == b"data" {
            let (kind, ch, rate, bits) = fmt.ok_or("no fmt chunk")?;
            if (kind != 1 && kind != 0xFFFE) || bits != 16 {
                return Err("needs 16-bit PCM (ffmpeg -i in.m4a -ac 1 -ar 48000 -c:a pcm_s16le out.wav)".into());
            }
            let end = (body + len).min(b.len());
            let frame = 2 * ch.max(1) as usize;
            let s = b[body..end].chunks_exact(frame).map(|f| i16::from_le_bytes([f[0], f[1]])).collect();
            return Ok((rate, s));
        }
        i = body + len + (len & 1);
    }
    Err("no audio data".into())
}
