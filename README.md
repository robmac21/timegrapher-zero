# Timegrapher

A timegrapher for mechanical watches on an **M5Stack CardputerZero running
Gh0st OS**. Hold a watch against the microphone and see how fast or slow it
runs.

- **Rate** in seconds a day (+ is fast, − is slow), fitted over the last 10,
  30, 60 or 120 seconds.
- **Beat error** in ms: how unevenly the tick and tock are spaced.
- **Beat rate** found on its own (12000 to 43200 bph), or set by hand.
- **Trace**: every tick and tock as a dot, like a paper timegrapher. A line
  rising to the right means fast, falling means slow, flat means on time.
  The gap between the two lines is the beat error.
- **Clock calibration**: the result can only be as accurate as the device's
  audio clock. Calibrate compares it with network time and saves the
  correction.

The audio is analysed on the device. Nothing is recorded or sent anywhere.

## Settle and hold

The watch often covers the screen, so you don't need to watch it: put the
watch down and wait for the chime. Once the rate has held steady (within
±0.5 s/day for 12 s from single ticks; when stacking, within ±1 s/day for
20 s, measured over at least a minute of sound or the whole window if it
is shorter), the app sounds once and the status says **Settled**. Lift the watch and the result
stays on screen (**Held, R clears**) until you press R or a different result
settles. The chime is the system notice sound, so it needs sounds on.

## Faint watches

When single ticks are lost in the hiss, as they often are with the
CardputerZero's own microphone, Timegrapher switches to stacking: it folds
the last 40 s of sound at every beat rate to find the watch, then lines up
2 to 10 s stretches against each other to measure it. The status line says
**Faint, stacking**. It takes 10 to 40 s to lock on and averages over at
least 30 s, so keep the watch still and the room quiet.

## Getting a good signal

The built-in microphone works for a loud watch in a quiet room: put the
watch face down, crown toward the mic, on something soft. The bar under the
readout shows the level; the status line says Good, Fair or Noisy.

For real accuracy, use a contact microphone: a piezo disc pressed against
the watch case, wired to the mic contact of the 3.5 mm TRRS jack. Bench
timegraphers work the same way.

## Use

| Key | Does |
|---|---|
| R or 5 | Start over: clears a held result, retries the microphone |
| B | Beat rate: Auto, or a fixed rate |
| W or 6 | Average over 10, 30, 60 or 120 s |
| ← / → or - / = | Trace scale, 1 to 50 ms |
| C or 7 | Calibrate the clock (Enter saves, Esc cancels) |
| P | Type a clock correction in ppm |

## Install

Build on a Mac or Linux computer with [Rust](https://rustup.rs):

```sh
sh build-deb.sh                                 # -> dist/timegrapher-zero_<version>_arm64.deb
CARDPUTER_USER=yourname sh install.sh 192.168.1.77   # or build and install over SSH
```

## Test without the app

The same binary analyses a recording, or a live stream over SSH:

```sh
cargo run --release -- --analyze watch.wav       # on the Mac, a 16-bit WAV
ffmpeg -i memo.m4a -ac 1 -ar 48000 -c:a pcm_s16le watch.wav   # from a phone voice memo

# on the CardputerZero, over SSH
parec --raw --format=s16le --rate=48000 --channels=1 | timegrapher-zero --analyze
```

Options: `--bph 28800` to fix the beat rate, `--ppm 12.5` for the clock
correction.

## How it works

`src/tg.rs` filters out hum and voices (4th-order high-pass at 3 kHz),
follows the envelope, and marks where each tick begins: the first sound
(unlocking), found again against the tick's own peak so a quiet first sound
isn't skipped. The gaps between ticks pick the beat rate. Each beat is then
numbered, and a least-squares line `t = a + s·n + d·odd` gives the period
`s` (the rate) and the tick/tock offset `d` (the beat error), with outliers
dropped. `src/stack.rs` is faint mode, described above. `cargo test` runs
both on simulated watches: clean, noisy, and lost in the hiss, at 18000 to
36000 bph.

Not yet: amplitude. It needs the time between the unlock and drop sounds,
which a contact microphone picks up far better than the built-in one.

## Licence

MIT. The Gh0st SDK's notices are in `packaging/gh0st-app-NOTICES.txt`.

## Publishing to the CardputerZero AppStore

Put a 320×170 screenshot of a settled reading in `screenshots/main.png`
(Fn+J on the device; it lands in `~/Pictures/Screenshots`), push this
folder to `github.com/robmac21/timegrapher-zero`, then `sh publish.sh`.
