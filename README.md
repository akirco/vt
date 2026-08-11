# vt - Visual Terminal

A Rust-based terminal media player for video and image playback in the terminal.

> Binary releases are not provided. Build from source or use `cargo install`.

## Features

- **Video playback** — FFmpeg decoding for common video formats
- **Image support** — load image files directly with automatic fallback to FFmpeg
- **Audio playback** — optional audio output via `-a` / `--audio`
- **Auto protocol selection** — prefers Kitty, falls back to Sixel, then HalfBlock
- **Multiple rendering backends** — `kitty`, `sixel`, `halfblock`, `braille`, `ascii`
- **Sixel configuration** — `--colors` and optional `sixel-rs` quality/diffusion settings
- **Scaling and sizing** — `--scale`, `--size`, and `--center`
- **Verbose status** — display FPS and frame statistics during playback
- **Ratatui example** — terminal GUI image renderer with `--features ratatui`

> Note: Sixel decoding has two implementations. The default built-in encoder works without extra features. The `sixel-rs` backend is enabled with `--features sixel-rs`.

## Requirements

- Rust toolchain
- FFmpeg installed

## Build

```bash
# Build normal release
cargo build -r

# Build with sixel-rs support
cargo build -r --features sixel-rs

# Build the ratatui example
cargo build -r --features ratatui
```

## Run the ratatui example

```bash
cargo run --example ratatui --features ratatui -- /path/to/image
```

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
