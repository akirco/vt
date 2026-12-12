//! vt command-line frontend: draws the frame events of
//! [`crate::playback::SourceSession`] to the terminal.
//!
//! The master clock, audio output and demux/decode threads live in
//! [`crate::playback`] (the video decode thread is [`crate::playback::video`]); this module
//! only opens the source, scales decoded frames to the terminal's pixel size as
//! RGB and hands them to the graphics-protocol encoder. The core calls no
//! terminal API; the polling loop here consumes the frame events.

use std::{
    io::{self, BufWriter, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::config;
use crate::encoders::Encoder;
use crate::error::Result;
use crate::playback::{
    AudioOutput, FrameEvent, FrontendBridge, PlayerState, RgbScaler, SessionInputs, SourceSession,
    demux::extract_streams, duration_sec, media_open::open_input,
};
use crate::protocol::ImageProtocol;
use crate::terminal::{
    CursorGuard, clear_screen, compute_center_offset, fit_dimensions, hide_cursor, is_fzf_preview,
};

/// fzf preview plays only the first seconds: decoding longer in a preview pane is pointless and holds the device.
const PREVIEW_MAX_SECS: f64 = 5.0;

/// Play one source until it ends, the user interrupts, or the preview time is up.
pub fn run(config: &config::Config, protocol: ImageProtocol) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();
    ctrlc::set_handler(move || {
        running_clone.store(false, Ordering::Release);
    })?;

    // Piped input goes to FFmpeg as pipe:0; local files/links/yt-dlp are dispatched by open_input.
    let source = if config.path == "-" {
        "pipe:0"
    } else {
        config.path.as_str()
    };
    let opened = open_input(source)?;
    let info = extract_streams(&opened.ictx)?;
    let dur = duration_sec(&opened.ictx);
    let (target_width, target_height) = fit_dimensions(
        info.disp_w.max(1),
        info.disp_h.max(1),
        config.scale,
        config.size,
        protocol,
    );

    // Without audio, give the session a disabled output: the core only builds a stream when device/config exist.
    let audio = if config.audio {
        AudioOutput::detect()
    } else {
        AudioOutput::disabled()
    };

    if config.audio && !audio.is_available() {
        eprintln!("audio device unavailable; playing silently");
    }

    let state = PlayerState::new();
    // The CLI consumes events by polling every 2ms, so the wake-up callback has nothing to do.
    let events = Arc::new(FrontendBridge::new(|| {}));
    let mut session = SourceSession::new(SessionInputs {
        ictx: opened.ictx,
        ytdlp_child: opened.child,
        watchdog: opened.watchdog,
        info,
        dur,
        paused: state.paused.clone(),
        volume: state.volume.clone(),
        mute: state.mute.clone(),
        audio: &audio,
        events,
        seekable: opened.seekable,
    });
    session.start(&state);

    // Clear the screen only after the first frame, so a failed open leaves no empty terminal.
    loop {
        match session.poll() {
            FrameEvent::FrameReady => break,
            FrameEvent::End | FrameEvent::Disconnected => {
                session.shutdown();
                return Ok(());
            }
            _ => {
                if !running.load(Ordering::Acquire) {
                    session.shutdown();
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    let preview_mode = is_fzf_preview();
    if preview_mode && config.verbose {
        eprintln!("fzf preview mode: limiting to first {PREVIEW_MAX_SECS:.0} seconds");
    }
    let (center_x, center_y) =
        compute_center_offset(target_width, target_height, protocol, config.center);
    let _cursor_guard = CursorGuard::new(protocol, center_y, target_height);
    {
        let mut lock = io::stdout().lock();
        clear_screen(&mut lock)?;
        hide_cursor(&mut lock)?;
    }

    let mut encoder = build_encoder(protocol, config)?;
    let mut scaler = RgbScaler::new();
    let mut out = BufWriter::with_capacity(8 * 1024 * 1024, io::stdout());
    let shared_memory = encoder.probe_shared_memory(&mut out);
    if config.verbose && protocol == ImageProtocol::Kitty {
        eprintln!(
            "kitty transfer: {}",
            if shared_memory {
                "shared memory (t=s)"
            } else {
                "base64 (t=d)"
            }
        );
    }

    // The status row and protocol name depend only on the encoder; compute them once.
    let status_row = encoder.cell_count(0, target_height as usize).1 + 2;
    let protocol_name = encoder.protocol_name();
    let transport = if protocol != ImageProtocol::Kitty {
        ""
    } else if shared_memory {
        "/shm"
    } else {
        "/b64"
    };

    let started = Instant::now();
    let mut rendered = 0u64;
    let mut last_status = Instant::now();

    // Waiting for the first frame already stored one: draw it now. A
    // single-frame source (images through the FFmpeg fallback) produces no
    // further frame events, so skipping this leaves a black screen.
    if draw_current(
        &state,
        &mut scaler,
        &mut encoder,
        target_width,
        target_height,
        center_x,
        center_y,
        &mut out,
    )? {
        rendered += 1;
    }

    loop {
        if !running.load(Ordering::Acquire) {
            break;
        }
        match session.poll() {
            FrameEvent::FrameReady => {
                if !draw_current(
                    &state,
                    &mut scaler,
                    &mut encoder,
                    target_width,
                    target_height,
                    center_x,
                    center_y,
                    &mut out,
                )? {
                    continue;
                }
                rendered += 1;
                if preview_mode && current_sec(&state) >= PREVIEW_MAX_SECS {
                    break;
                }
                if config.verbose && last_status.elapsed() >= Duration::from_millis(500) {
                    write_status(
                        &mut out,
                        status_row,
                        protocol_name,
                        transport,
                        target_width,
                        target_height,
                        config.colors,
                        rendered,
                        started,
                    )?;
                    last_status = Instant::now();
                }
            }
            FrameEvent::End | FrameEvent::Disconnected => break,
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    session.shutdown();
    Ok(())
}

/// Scale, encode and write the frame currently in the slot; returns false when no frame is available.
#[allow(clippy::too_many_arguments)]
fn draw_current(
    state: &PlayerState,
    scaler: &mut RgbScaler,
    encoder: &mut Encoder,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    out: &mut dyn Write,
) -> Result<bool> {
    let store = state.frame_store.borrow();
    let Some(frame) = store.as_ref() else {
        return Ok(false);
    };
    let Ok(rgb) = scaler.rgb(frame, width, height) else {
        return Ok(false);
    };
    encoder.encode_frame_at(width as usize, height as usize, rgb, x, y, out)?;
    Ok(true)
}

fn build_encoder(protocol: ImageProtocol, config: &config::Config) -> Result<Encoder> {
    #[cfg(feature = "sixel-rs")]
    if protocol == ImageProtocol::Sixel {
        let diffusion = crate::encoders::sixel_rs::diffusion_from_str(&config.diffusion)
            .unwrap_or(sixel_rs::optflags::DiffusionMethod::Auto);
        let quality = crate::encoders::sixel_rs::quality_from_str(&config.quality)
            .unwrap_or(sixel_rs::optflags::Quality::Auto);
        return Encoder::new_sixel_rs(config.colors, diffusion, quality);
    }
    Encoder::new(protocol, config.colors)
}

// Playback position of the current frame in seconds; 0 when the frame was recycled, so the preview check does not fire early.
fn current_sec(state: &PlayerState) -> f64 {
    state
        .frame_store
        .borrow()
        .as_ref()
        .map_or(0.0, |frame| frame.pts_sec)
}

#[allow(clippy::too_many_arguments)]
fn write_status(
    out: &mut dyn Write,
    status_row: u32,
    protocol_name: &str,
    transport: &str,
    width: u32,
    height: u32,
    colors: u8,
    rendered: u64,
    started: Instant,
) -> Result<()> {
    let elapsed = started.elapsed().as_secs_f64();
    let fps = if elapsed > 0.0 {
        rendered as f64 / elapsed
    } else {
        0.0
    };
    write!(
        out,
        "\x1b[{status_row};1H\x1b[1mFPS:{fps:.1} F:{rendered} T:{elapsed:.1}s {width}x{height} C:{colors} P:{protocol_name}{transport} \x1b[0m\r",
    )?;
    out.flush()?;
    Ok(())
}
