//! Spawning the yt-dlp child, keeping the tail of its stderr, and reaping it.
//!
//! Split out of media_open: format choice (`-f` / `-S`), pipe draining and
//! child kill/wait all change for the same reason -- the yt-dlp bridge -- and
//! have nothing to do with FFmpeg's open logic.

use crate::error::{Error, Result};
use std::{
    io::Read,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
};

const DEFAULT_SORT: &str = "hdr:SDR";
const STDERR_TAIL_MAX: usize = 8192;

/// Built-in default sort (does not read the environment, for pure logic tests).
pub fn default_sort() -> &'static str {
    DEFAULT_SORT
}

/// The `-S` sort option: prefer SDR at the same resolution; `AUV_YTDLP_SORT` overrides it.
pub fn sort_option() -> String {
    std::env::var("AUV_YTDLP_SORT").unwrap_or_else(|_| default_sort().to_string())
}

// Two facts drive format selection:
//
// 1) The video stream must be hardware-decodable here. Sites like YouTube
//    default to AV1 (best compression) and most iGPUs cannot decode it, which
//    drops the whole stream to software. The caller passes the codec prefixes
//    this machine cannot decode and we build the exclusion expression.
// 2) Resolution must not drop because of that. `-S codec:...` lets codec
//    priority outrank resolution (measured: `-S codec:h264` fell from 4K to
//    1080p), so exclusion goes through a `-f` filter (`[vcodec!^=av01]`) that
//    only drops undecodable codecs and leaves the rest to resolution order.

/// Build the `-f` format expression.
///
/// `bv*` is the best video stream (audio allowed), `ba` the best audio-only;
/// the trailing `/b` is the fallback so a playable stream is still chosen when
/// every codec is excluded (e.g. the site only offers excluded codecs). With an
/// empty `excluded` this returns the original `bv*+ba/b`, matching the old
/// behaviour exactly.
pub fn format_expr(excluded: &[&str]) -> String {
    if excluded.is_empty() {
        return "bv*+ba/b".to_string();
    }
    let filters: String = excluded
        .iter()
        .map(|prefix| format!("[vcodec!^={prefix}]"))
        .collect();
    format!("bv*{filters}+ba/b")
}

/// Build the yt-dlp arguments (pure function, so format choice is pinned by tests).
///
/// `bv*+ba/b` is best video + best audio, falling back to the best single file.
/// It must be explicit: yt-dlp otherwise picks "the best already-muxed single
/// file" on DASH sites (360p on YouTube). `-S hdr:SDR` prefers native SDR over
/// HDR10 (this player renders SDR). The merged container is forced to mkv:
/// the default mpegts muxes AV1 into a private stream FFmpeg cannot detect.
pub fn command_args(source: &str, sort: &str) -> Vec<String> {
    command_args_with_format(source, sort, "bv*+ba/b")
}

/// Like [`command_args`] but with an explicit `-f` expression (see [`format_expr`]).
pub fn command_args_with_format(source: &str, sort: &str, format: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "-q",
        "--no-playlist",
        "-f",
        format,
        "-S",
        sort,
        "--merge-output-format",
        "mkv",
        "-o",
        "-",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    args.push(source.to_string());
    args
}

/// A running yt-dlp pipe. The caller takes `stdout` and wires it into FFmpeg;
/// `child` must stay alive for the whole playback and is reaped afterwards by
/// `reap` / `reap_child`.
pub struct YtDlpPipe {
    pub child: Child,
    pub stdout: Option<ChildStdout>,
    tail: Arc<Mutex<Vec<u8>>>,
}

impl YtDlpPipe {
    /// Spawn yt-dlp without restricting the video codec (old behaviour).
    pub fn spawn(source: &str) -> Result<Self> {
        Self::spawn_excluding(source, &[])
    }

    /// Spawn yt-dlp excluding the codec prefixes in `excluded` (an `-f` filter,
    /// see [`format_expr`]).
    ///
    /// Exclusion only drops undecodable streams and does not lower resolution:
    /// when 4K is only available as AV1/VP9, dropping AV1 still picks 4K VP9
    /// rather than falling back to 1080p H.264.
    ///
    /// `Stdio::piped()` guarantees the pipes exist; if one is somehow missing,
    /// kill the child first, because Child's Drop does not kill/wait and would
    /// leave an orphan downloading in the background.
    pub fn spawn_excluding(source: &str, excluded: &[&str]) -> Result<Self> {
        let args = command_args_with_format(source, &sort_option(), &format_expr(excluded));
        let mut child = Command::new("yt-dlp")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                Error::Playback(format!(
                    "spawning yt-dlp failed: {e} (install yt-dlp to play page links)"
                ))
            })?;
        let Some(stdout) = child.stdout.take() else {
            reap(&mut child);
            return Err(Error::Playback("yt-dlp stdout pipe missing".to_string()));
        };
        let Some(mut stderr) = child.stderr.take() else {
            reap(&mut child);
            return Err(Error::Playback("yt-dlp stderr pipe missing".to_string()));
        };

        // Keep draining stderr: a full pipe blocks yt-dlp. Keep only the last
        // 8KB and append it to the error message when opening fails (the
        // "-q leaves only Cannot open" problem).
        let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = tail.clone();
        let _reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Poison recovery: the tail is just a byte window being drained; nothing can be corrupted.
                        let mut t = writer.lock().unwrap_or_else(|e| e.into_inner());
                        t.extend_from_slice(&buf[..n]);
                        if t.len() > STDERR_TAIL_MAX {
                            let drain = t.len() - STDERR_TAIL_MAX;
                            t.drain(..drain);
                        }
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdout: Some(stdout),
            tail,
        })
    }

    /// The last stderr lines shown to the user when yt-dlp fails (may be empty).
    pub fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.tail.lock().unwrap_or_else(|e| e.into_inner()))
            .trim()
            .to_string()
    }
}

/// Kill and reap the child when playback ends early or the source shuts down. A natural exit also needs wait to avoid a zombie.
pub fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn reap_child(child: &mut Option<Child>) {
    if let Some(c) = child.as_mut() {
        reap(c);
    }
}
