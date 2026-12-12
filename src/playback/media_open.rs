//! Media source opening: local files and direct links go straight to FFmpeg,
//! page links are bridged through yt-dlp. The yt-dlp command line, pipe and
//! child-process lifetime live in their own module; this file only wires the
//! pipe into FFmpeg custom IO and provides the cancellable open-time interrupt.

use crate::error::{Error, Result};
use ffmpeg_next::format;
use std::{
    process::Child,
    sync::Once,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::playback::hwdecode;
use crate::playback::watchdog::ReadWatchdog;
use crate::playback::ytdlp::YtDlpPipe;

// Longest wait when opening a source. FFmpeg's open_input + find_stream_info
// is blocking I/O with no built-in timeout: an unreachable network or a server
// that sends nothing hangs forever, which shows up as "stuck on a black window
// before the event loop even starts, and the user cannot interrupt it". An AVIO
// interrupt callback aborts the open after the timeout (returning true from the
// callback requests the interrupt).
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

// FFmpeg global init only needs to run once; Once swallows repeats.
static FFMPEG_INIT: Once = Once::new();

/// Process-wide FFmpeg init (idempotent). Call once before opening any media.
pub fn init() {
    FFMPEG_INIT.call_once(|| {
        let _ = ffmpeg_next::init();
        ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    });
}

// Longest wait for a single read during playback (microseconds), 20s like the
// open timeout. The open timeout does not cover blocking reads during playback;
// without this a stalled network freezes forever. http(s)/HLS protocol
// implementations also set rw_timeout. The watchdog reuses the timeout passed to
// new() (both are 20s today).
const READ_TIMEOUT_US: &str = "20000000";

// Stream probing limits for the open phase. FFmpeg defaults to
// analyzeduration=5s and probesize=5MB: find_stream_info reads until the window
// is exhausted, which is where most of the startup delay for network/HLS/yt-dlp
// sources comes from. Narrowing them to 1.5s / 2MB shows the first frame much
// sooner; FFmpeg still reports stream info when probing is thin (just with less
// confidence), so the source still opens. Both can be overridden by environment
// variables when a source cannot be probed.
const DEFAULT_ANALYZE_DURATION_US: &str = "1500000";
const DEFAULT_PROBE_SIZE: &str = "2000000";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

// Options passed to avformat_open_input for network sources: the playback read
// timeout plus the narrowed probe window. Local files skip this (probing is
// instant and no read timeout is needed).
fn network_options() -> ffmpeg_next::Dictionary<'static> {
    let mut opts = ffmpeg_next::Dictionary::new();
    opts.set("rw_timeout", READ_TIMEOUT_US);
    opts.set(
        "analyzeduration",
        &env_or("AUV_ANALYZEDURATION", DEFAULT_ANALYZE_DURATION_US),
    );
    opts.set("probesize", &env_or("AUV_PROBESIZE", DEFAULT_PROBE_SIZE));
    opts
}

/// Input duration in seconds. FFmpeg reports unknown as `AV_NOPTS_VALUE`
/// (negative) or 0; both become 0.0 so an invalid duration is never used as an
/// upper bound for seeks or the UI.
pub fn duration_sec(ictx: &format::context::Input) -> f64 {
    let dur_us = ictx.duration();
    if dur_us > 0 {
        dur_us as f64 / 1_000_000.0
    } else {
        0.0
    }
}

// Return value of open_input: the input context, the yt-dlp child and the playback read watchdog.
pub struct OpenedInput {
    pub ictx: format::context::Input,
    pub child: Option<Child>,
    pub watchdog: Option<ReadWatchdog>,
    // Whether the input supports seeking:
    // - local files and http(s) direct links (server supports Range) can;
    // - a yt-dlp pipe is a one-way stream: matroska's Cues index sits at the end
    //   of the file and the pipe cannot read it, so seeking always fails and the
    //   UI must disable it for such sources.
    pub seekable: bool,
}

// Open a media source: try the local file/direct link (mp4, m3u8, ...) first;
// when that fails and the source is an http(s) link, fall back to yt-dlp, which
// handles site pages such as Bilibili and YouTube -- yt-dlp does the API
// signing, auth and A/V muxing, and its stdout feeds FFmpeg through custom IO.
// Returns the input context and, if yt-dlp was used, the child that must stay
// alive.
pub fn open_input(source: &str) -> Result<OpenedInput> {
    open_input_with_cancel(source, None)
}

// Interrupt callback = watchdog timeout || external cancel. FFmpeg polls it
// repeatedly during blocking I/O, so a cancel breaks out of open_input in
// milliseconds instead of waiting the full 20s.
fn interrupt_callback(
    guard: &ReadWatchdog,
    cancel: Option<Arc<AtomicBool>>,
) -> impl FnMut() -> bool + Send + 'static {
    let mut watchdog = guard.interrupt_flag();
    move || cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) || watchdog()
}

/// Same as `open_input` but lets the caller cancel during the open phase (for
/// abandoned prefetches). `cancel` only applies while opening; once the result is
/// taken the flag is no longer set and playback reads are unaffected.
pub fn open_input_with_cancel(
    source: &str,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<OpenedInput> {
    init();
    // Open with a timeout: local files finish instantly, so a uniform deadline does them no harm.
    let is_url = source.starts_with("http://") || source.starts_with("https://");
    let guard = ReadWatchdog::new(OPEN_TIMEOUT);
    let direct = if is_url {
        // Playback read timeout: besides ReadWatchdog, http(s) also gets
        // rw_timeout so FFmpeg returns an error when the server stalls or the
        // connection is half-open. The option only affects protocol
        // implementations; custom IO (the yt-dlp pipe) relies on ReadWatchdog.
        format::input_with_interrupt_and_dictionary(
            source,
            interrupt_callback(&guard, cancel.clone()),
            network_options(),
        )
    } else {
        format::input_with_interrupt(source, interrupt_callback(&guard, cancel.clone()))
    };
    match direct {
        Ok(ictx) => {
            if is_url {
                guard.arm_playback();
                Ok(OpenedInput {
                    ictx,
                    child: None,
                    watchdog: Some(guard),
                    // http(s) links seek through FFmpeg's HTTP protocol using Range requests
                    seekable: true,
                })
            } else {
                guard.disarm();
                Ok(OpenedInput {
                    ictx,
                    child: None,
                    watchdog: None,
                    seekable: true,
                })
            }
        }
        Err(direct_err) if is_url => {
            // Page links hand process spawn/format choice/pipe draining to
            // yt-dlp; here we only wire its stdout into FFmpeg custom IO and
            // reuse the same timeouts.
            //
            // Exclude codecs this machine cannot hardware-decode: sites default
            // to AV1 for compression, and most iGPUs cannot decode it, which
            // drops the whole stream to software. The probe is disk-cached and
            // survives restarts (see the hwdecode module).
            let excluded = hwdecode::undecodable_prefixes();
            let mut pipe = YtDlpPipe::spawn_excluding(source, &excluded)
                .map_err(|e| Error::Playback(format!("direct open failed ({direct_err}); {e}")))?;
            let Some(stdout) = pipe.stdout.take() else {
                crate::playback::ytdlp::reap(&mut pipe.child);
                return Err(Error::Playback("yt-dlp stdout pipe missing".to_string()));
            };
            let io = match format::context::StreamIo::from_read(stdout) {
                Ok(io) => io,
                Err(e) => {
                    // Reap yt-dlp when custom IO setup fails, or it keeps downloading.
                    crate::playback::ytdlp::reap(&mut pipe.child);
                    return Err(e.into());
                }
            };
            // yt-dlp can hang too (restricted network, silent wait for a login).
            // The guard must stay disarmed: the pipe feeds data until playback
            // ends, and an armed deadline would cut it off 20s after a successful
            // open.
            let stream_guard = ReadWatchdog::new(OPEN_TIMEOUT);
            let opened = format::input_from_stream_with_interrupt(
                io,
                None,
                Some(network_options()),
                interrupt_callback(&stream_guard, cancel),
            );
            match opened {
                Ok(ictx) => {
                    stream_guard.arm_playback();
                    Ok(OpenedInput {
                        ictx,
                        child: Some(pipe.child),
                        watchdog: Some(stream_guard),
                        // The pipe is one-way: matroska's Cues index is at the end,
                        // unreadable through a pipe, and there is no rewind, so
                        // seeking always fails
                        seekable: false,
                    })
                }
                Err(e) => {
                    crate::playback::ytdlp::reap(&mut pipe.child);
                    let detail = pipe.stderr_tail();
                    if detail.is_empty() {
                        Err(Error::Playback(format!(
                            "Cannot open {source} (direct: {direct_err}; yt-dlp: {e})"
                        )))
                    } else {
                        Err(Error::Playback(format!(
                            "Cannot open {source} (direct: {direct_err}; yt-dlp: {e}); yt-dlp stderr: {detail}"
                        )))
                    }
                }
            }
        }
        Err(e) => Err(e.into()),
    }
}
