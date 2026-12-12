# vt - Visual Terminal

A Rust-based terminal media player for video and image playback in the terminal.

> Binary releases are not provided. Build from source or use `cargo install`.

## Features

- **Video playback** — FFmpeg decoding for common video formats
- **A/V sync engine** — demux, video and audio decode run on three bounded
  threads; the master clock follows the audio device's sample counter (with
  latency compensation) and hands over to the wall clock on EOF or audio failure
- **Image support** — load image files directly with automatic fallback to FFmpeg
- **Audio playback** — optional audio output via `-a` / `--audio`
- **Auto protocol selection** — prefers Kitty, falls back to Sixel, then HalfBlock
- **Kitty shared memory transfer** — `t=s` when the terminal supports it, base64 otherwise
- **Multiple rendering backends** — `kitty`, `sixel`, `halfblock`, `braille`, `ascii`
- **Sixel configuration** — `--colors` and optional `sixel-rs` quality/diffusion settings
- **Scaling and sizing** — `--scale`, `--size`, and `--center`
- **Verbose status** — display FPS and frame statistics during playback
- **Ratatui example** — terminal GUI image renderer with `--features ratatui`

> Note: Sixel decoding has two implementations. The default built-in encoder works without extra features. The `sixel-rs` backend is enabled with `--features sixel-rs`.

## Architecture

The player engine lives in `src/playback` and is frontend-agnostic: it does not know
about terminals, graphics protocols or event loops. A `SourceSession` owns one
media source and the threads behind it:

| thread  | responsibility |
| ------- | -------------- |
| demux   | reads packets, keeps audio and video on bounded channels, serves seeks |
| video   | decodes, paces against the master clock, hands frames to the frontend |
| audio   | decodes, resamples and feeds the cpal ring buffer |

The frontend (the `vt` binary in `src/video.rs`, or `src/ratatui.rs`) calls
`session.poll()`, receives `FrameEvent::{Idle, FrameReady, End, Disconnected}`
and decides what to draw. `FrontendBridge` is the only other edge: a wake-up
callback, so the core never calls frontend code.

Seeking is coordinated by an epoch counter: the frontend bumps the epoch, the
decode threads discard anything from an older one, and playback resumes once
every consumer is ready. A read watchdog interrupts blocked network reads, and
`shutdown()` joins the threads with a bounded timeout so a stuck driver cannot
hang the process.

## Requirements

- Rust toolchain
- FFmpeg installed (only needed for the `video` feature, which is enabled by default)
- An audio backend for cpal: ALSA on Linux (macOS/Windows use their system backend)

## Build

```bash
# Build normal release
cargo build -r

# Build with sixel-rs support
cargo build -r --features sixel-rs

# Build the ratatui example
cargo build -r --features ratatui
```

### Feature flags

| Feature    | Default | Description                                                              |
| ---------- | ------- | ------------------------------------------------------------------------ |
| `audio`    | yes     | Audio output via cpal + ringbuf. Without it playback is silent and the clock falls back to wall time. |
| `cli`      | yes     | `vt` binary: argument parsing, terminal drawing, image/video frontends. Implies `video`. |
| `video`    | via cli | Playback engine: FFmpeg decode, master clock. Needs FFmpeg.              |
| `ratatui`  | no      | ratatui widgets (image + video) and examples.                            |
| `pipewire` | yes     | Use cpal's native PipeWire backend (Linux). Falls back to ALSA when PipeWire is unavailable. Needs libpipewire-0.3 at build time. |
| `sixel-rs` | no      | Use the `sixel-rs` encoder instead of the built-in one.                  |

On a machine without `libpipewire-0.3` (build-time), drop the backend with
`--no-default-features --features cli,audio`; cpal then uses ALSA directly.

Library users do not need the CLI: `--no-default-features` builds only the
encoders, protocol detection and terminal helpers, with no FFmpeg, clap or
ctrlc.

The rendering backends (`sixel`, `kitty`, `halfblock`, `braille`, `ascii`) do not
depend on FFmpeg. Building the ratatui image viewer without it:

```bash
# No FFmpeg / ALSA required
cargo build -r --no-default-features --features ratatui
```

## Run the ratatui example

```bash
cargo run --example ratatui --features ratatui -- /path/to/image
```

The protocol is detected automatically; pass one to force it:

```bash
cargo run --example ratatui --features ratatui -- /path/to/image halfblock
# kitty | sixel | halfblock | braille | ascii
```

On kitty, `--compress` deflates the transmitted image (`o=z`) before base64
encoding. How much that saves depends entirely on the content: screenshots,
diagrams and other flat pictures shrink by roughly 5–10x (a smooth 1080p
gradient measures ~8x, a flat colour >200x), while photographic content is
already close to incompressible and gains nothing (measured 1.00x on noise,
where the compressed payload is marginally larger). Only enable it on a
terminal that supports `o=z`; the flag is off by default because a terminal
that does not understand it renders garbage.

```bash
cargo run --example ratatui --features ratatui -- /path/to/image kitty --compress
```

The image is decoded in a worker thread and scaled down to the size the
protocol needs, so the caller only ever holds the small copy. Decoding itself
still needs the whole picture in memory for a moment, but the scaled copy
avoids the extra full size intermediate buffer that
`DynamicImage::resize_exact` allocates (measured peak RSS for a 6000×4000
source: 72 MB instead of 171 MB).

## Ratatui video player

`vt` also exposes a ratatui widget. The state owns a `SourceSession` (the same
engine the CLI uses); the widget polls its frame events and paints the newest
frame:

```rust
use vt::ratatui::{VideoPlayer, VideoPlayerState};

let mut state = VideoPlayerState::open("video.mp4", protocol)?;
// in your draw loop:
f.render_stateful_widget(VideoPlayer::new(), area, &mut state);
state.flush_overlay(); // after terminal.draw, for kitty/sixel
```

Run the example:

```bash
cargo run --example ratatui-video --features ratatui -- video.mp4 --audio
```

`VideoPlayerState` supports `toggle_pause` and `stop`, and reports
`is_finished` / `error` / `notice`. For audio, open with
`VideoOptions { audio: true, ..Default::default() }`. If the audio device cannot
be opened, the status line shows `audio device unavailable` and playback
continues silently. It uses the same decoders
and encoders as the CLI, so it inherits the same protocol support. Open the
player before entering raw mode: the kitty shared-memory probe reads the
terminal reply from stdin. Set `VideoOptions { shared_memory: false, .. }` to
skip the probe and use base64. Audio/video sync follows the audio device's
sample clock (wall clock when audio is unavailable), like the CLI.

## Install

```bash
# Arch Linux
paru -S ffmpeg

# Install from git
cargo install --git https://github.com/akirco/vt
```

## Usage

```bash
vt <input>
```

`<input>` can be a video or image file. Use `-` or pipe data in on stdin.

Piped input cannot be seeked, so containers whose index sits at the end of the
file (a plain MP4) cannot be demuxed from a pipe. `vt` says so instead of
hanging; remux with `-movflags +faststart` or pass the file path:

```bash
yt-dlp -o - --remux-video mp4 <URL> | vt -     # mp4 from yt-dlp is faststart
```

### Common options

- `-s, --scale <factor>` — scale output size
- `-c, --colors <n>` — number of Sixel colors (2-255)
- `-p, --protocol <value>` — force protocol: `sixel`, `kitty`, `halfblock`, `braille`, `ascii`
- `-a, --audio` — enable audio playback
- `-v, --verbose` — show status information
- `--size <WxH>` — output dimensions in characters
- `-C, --center` — center rendered output
- `--diffusion <method>` — sixel-rs diffusion method (`auto`, `fs`, etc.)
- `--quality <level>` — sixel-rs quality (`auto`, `low`, `high`, `full`)

### Examples

```bash
# Basic playback
vt video.mp4

# Enable audio
vt video.mp4 -a

# Scale playback to 50%
vt video.mp4 -s 0.5

# Force ASCII rendering
vt video.mp4 -p ascii

# Use custom output size and center the image
vt image.png --size 80x40 -C

# Use sixel-rs backend for improved sixel rendering
cargo run -r --features sixel-rs -- video.mp4 -p sixel --colors 128 --quality high --diffusion fs
```

## Protocol behavior

If no protocol is forced, `vt` selects output mode automatically:

1. `kitty` if Kitty-compatible environment is detected
2. `sixel` if Sixel-compatible terminal is detected
3. `halfblock` as fallback

## Performance on kitty

A maximised kitty window is a few million pixels, and the base64 form of one
1080p frame is ~7.9 MB of escape codes. At 24 fps that asks the terminal to
parse and decode ~190 MB/s of text, which no terminal can sustain. So `vt`
sends pixels over kitty's shared memory transport (`t=s`) instead:

| window | base64 per frame | shared memory per frame |
|---|---|---|
| 1280×720 | 3.7 MB | ~100 B |
| 1920×1032 | 7.9 MB | ~100 B |
| 2560×1400 | 14.4 MB | ~100 B |

The transport is negotiated once at startup with an `a=q` query and falls back
to base64 whenever the terminal does not answer `OK` — an older kitty,
WezTerm, iTerm2, a stdin that is not a terminal, or a container without a
usable `/dev/shm`. Nothing needs configuring, and `-v` reports which one is in
use (`P:kitty/shm` or `P:kitty/b64`).

Frames that fall more than one frame interval behind the playback timeline are
dropped rather than drawn late. Without that, a terminal that cannot keep up
turns playback into permanent slow motion. Measured on a 3 s / 24 fps / 1080p
clip with the output throttled to 50 MB/s: 11.1 s of wall clock before, 3.2 s
after, with 53 of the 72 frames dropped. `-v` prints how many were dropped.

### Sixel

Sixel is generated on the CPU per frame, so the cost scales with the window:
the encoder used to spend most of its time sorting every pixel through an index
array, which put a maximised window at ~2 fps. Four changes, each measured
before being kept:

- splitting the colour boxes with a selection instead of a sort,
- detecting the "few colours" case with a fixed-size table instead of hashing
  every pixel,
- touching only the colours present in a column when a band is written, and
  reusing the per-colour string buffers instead of reallocating them every band,
- building the palette from a sampled quarter of the pixels, which is where
  most of the remaining time had gone,
- splitting the per-pixel lookup and the band writing across threads, since
  both are pure functions of the palette and the pixel buffer.

| window | before | one thread | workers |
|---|---|---|---|
| 1280×720 | 278 ms | 14 ms | 10 ms |
| 1600×900 | 472 ms | 22 ms | 16 ms |
| 2560×1400 | 1413 ms | 48 ms | 34 ms |

The worker column is the single-threaded figure divided by the measured
1.35–1.42x speedup. That ratio was measured by alternating two builds rather
than from absolute times, because the test machine throttles under sustained
load and absolute numbers drift by 30% between runs.

The palette search also got finer: it sampled 8 levels per channel, which is
where the banding on gradients came from. 16 levels costs ~11% more bytes on
real content and lifts a gradient from 33.8 dB to 40.2 dB (measured with a
sixel decoder against the source).

Sampling the palette search is not free: a pure gradient at 16 colours loses
0.6 dB (39.1 → 38.5). On real photographs it gains 1.4 dB at 255 colours and
3.7 dB at 16, because a palette built from a quarter of the pixels is no worse
an estimate of the colour distribution — it is just a different one, and here a
better one. Images that fit the palette are untouched and still reproduced
exactly.

A 1602×901 window plays a 24 fps clip at 24.2 fps with no dropped frames on an
idle machine; the encoder used to exceed the frame budget on its own at that
size. With the CPU throttled the single-threaded encoder drops to 18–19 fps and
14–17 frames of a 72-frame clip, while the threaded one stays at 22–24 fps and
drops 1–6.

One layout change was measured and rejected: storing the bands transposed so a
column's six rows are contiguous. A six-row band already fits in cache and the
column walk consumes each cache line exactly once, so the strided read costs
0.6 ms per frame — while building the transposed buffer costs 4.1 ms. The
remaining time is the per-pixel bookkeeping, not the memory access, so the
column buffers were merged into one lookup instead.

## Known limitations

1. No interactive playback controls (pause, seek, volume)
2. No loop playback support
3. Terminal resize is not adaptive during playback
4. CLI option grouping can be improved

## Related projects

| Project                                             | Language | Notes                                         |
| --------------------------------------------------- | -------- | --------------------------------------------- |
| **vt**                                              | Rust     | Multi-protocol terminal media player          |
| [timg](https://github.com/hzeller/timg)             | C++      | Supports camera, PDF, and multithreaded decoding |
| [chafa](https://github.com/hpjansson/chafa)         | C        | Image conversion tool with rich color modes   |
| [viu](https://github.com/atanunq/viu)               | Rust     | Lightweight terminal image viewer             |
| [buddy](https://github.com/JVSCHANDRADITHYA/buddy)  | Python   | Inspiration project with multiple render modes |
| [see](https://github.com/svanichkin/see/)           | Go       | Terminal image viewer with audio support      |

## Inspiration

Inspired by [buddy](https://github.com/JVSCHANDRADITHYA/buddy).
