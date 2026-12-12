use crate::audio::AudioDecoder;
use crate::encoder::Encoder;
use crate::error::{Error, Result};
use crate::protocol::ImageProtocol;
use crate::terminal::{CursorGuard, clear_screen, hide_cursor};
use crate::video::VideoDecoder;

use ffmpeg_next as ffmpeg;
use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

pub struct PlayerConfig {
    pub target_width: u32,
    pub target_height: u32,
    pub protocol: ImageProtocol,
    pub colors: u8,
    pub verbose: bool,
    pub preview_mode: bool,
    pub center: bool,
    /// Input arrives on stdin, where the container cannot be seeked.
    pub pipe_input: bool,
    #[cfg(feature = "sixel-rs")]
    pub diffusion: String,
    #[cfg(feature = "sixel-rs")]
    pub quality: String,
}

const PREVIEW_MAX_SECS: f64 = 5.0;

pub struct AudioStream {
    pub sender: SyncSender<Vec<f32>>,
    pub stream_index: usize,
    pub decoder: AudioDecoder,
}

pub struct Player {
    decoder: VideoDecoder,
    encoder: Option<Encoder>,
    target_width: u32,
    target_height: u32,
    frame_duration: f64,
    time_base: f64,
    protocol: ImageProtocol,
    colors: u8,
    rgb_buffer: Vec<u8>,
    verbose: bool,
    preview_mode: bool,
    center: bool,
    pipe_input: bool,
}

/// Maps presentation timestamps onto wall clock deadlines.
///
/// Deadlines are absolute, so the time spent encoding a frame never
/// accumulates into the schedule of the following frames.
pub(crate) struct FrameClock {
    time_base: f64,
    frame_duration: f64,
    start: Instant,
    base_pts: Option<i64>,
    next_fallback: Instant,
    #[cfg_attr(not(feature = "ratatui"), allow(dead_code))]
    paused_at: Option<Instant>,
}

/// Verdict on whether a frame is still worth drawing.
pub(crate) enum Pacing {
    /// The frame is due now.
    Due,
    /// The frame is more than a frame interval behind; drawing it would grow
    /// the lag instead of catching up.
    Overdue,
}

impl FrameClock {
    pub(crate) fn new(time_base: f64, frame_duration: f64, start: Instant) -> Self {
        Self {
            time_base,
            frame_duration,
            start,
            base_pts: None,
            next_fallback: start,
            paused_at: None,
        }
    }

    /// Stop the clock while playback is paused, so the frames after resume are
    /// not judged against time that passed while nothing was drawn.
    #[cfg_attr(not(feature = "ratatui"), allow(dead_code))]
    pub(crate) fn pause(&mut self) {
        self.paused_at = Some(Instant::now());
    }

    /// Shift the schedule by the time spent paused.
    #[cfg_attr(not(feature = "ratatui"), allow(dead_code))]
    pub(crate) fn resume(&mut self) {
        if let Some(at) = self.paused_at.take() {
            let paused = at.elapsed();
            self.start = self.start.checked_add(paused).unwrap_or(self.start);
            self.next_fallback = self
                .next_fallback
                .checked_add(paused)
                .unwrap_or(self.next_fallback);
        }
    }

    /// Duration of one frame, guarded against nonsense values.
    fn step(&self) -> Duration {
        let secs = if self.frame_duration.is_finite() {
            self.frame_duration.clamp(0.0, 1.0)
        } else {
            1.0 / 30.0
        };
        Duration::from_secs_f64(secs)
    }

    /// Longest wait a single frame may impose on the clock.
    ///
    /// Long enough for the gaps variable frame rate content can have, short
    /// enough that a broken timestamp cannot hang the player.
    fn max_wait(&self) -> Duration {
        (self.step() * 4).max(Duration::from_secs(5))
    }

    /// Absolute deadline `pts` maps onto.
    fn deadline(&mut self, pts: Option<i64>) -> Instant {
        match pts {
            Some(pts) => {
                let base = *self.base_pts.get_or_insert(pts);
                let offset = pts.saturating_sub(base) as f64 * self.time_base;
                // A zero or broken time base must not produce a deadline in
                // the far future.
                let offset = if offset.is_finite() {
                    offset.clamp(0.0, 86_400.0)
                } else {
                    0.0
                };
                self.start
                    .checked_add(Duration::from_secs_f64(offset))
                    .unwrap_or_else(Instant::now)
            }
            None => self.next_fallback,
        }
    }

    /// Sleep until the frame is due, then say whether it is still worth
    /// drawing.
    ///
    /// Deadlines are absolute, so time spent encoding never shifts the
    /// schedule of the frames after it. When the terminal cannot keep up the
    /// frames simply fall behind the wall clock, and the late ones are skipped
    /// rather than queued: without that, every late frame pushes the next one
    /// further behind and playback slides into permanent slow motion.
    pub(crate) fn pace(&mut self, pts: Option<i64>) -> Pacing {
        let now = Instant::now();
        let target = self.deadline(pts).min(now + self.max_wait());

        // Keep the fallback timeline anchored to the last deadline, so frames
        // with and without a timestamp do not drift apart.
        self.next_fallback = target + self.step();

        if target > now {
            std::thread::sleep(target - now);
            return Pacing::Due;
        }
        if now.duration_since(target) > self.step() {
            Pacing::Overdue
        } else {
            Pacing::Due
        }
    }
}

/// Frame counters for the status line.
#[derive(Default)]
struct Stats {
    rendered: u32,
    dropped: u32,
}

/// Corrupt packets tolerated in a row before the demuxer counts as stuck.
const MAX_CORRUPT_PACKETS: u32 = 64;

/// What to do with the outcome of one demuxer read.
pub(crate) enum DemuxStep {
    /// A packet is ready.
    Packet,
    /// The stream ended.
    Eof,
    /// No packet, but the demuxer may still resync: read again.
    Retry,
    /// The demuxer will not make progress.
    Fatal,
}

/// Classify a demuxer read.
///
/// `Input::packets()` retries `AVERROR_INVALIDDATA` without any bound, which is
/// right for a demuxer that resyncs past one bad packet and wrong for a stream
/// that can never be demuxed at all — a piped MP4 whose index sits at the end
/// of the file makes it spin at 100% CPU forever. Counting the failures here
/// turns that into a reported error.
pub(crate) fn demux_step(
    result: std::result::Result<(), ffmpeg::Error>,
    corrupt: &mut u32,
) -> DemuxStep {
    match result {
        Ok(()) => {
            *corrupt = 0;
            DemuxStep::Packet
        }
        Err(ffmpeg::Error::Eof) => DemuxStep::Eof,
        Err(ffmpeg::Error::InvalidData) if *corrupt < MAX_CORRUPT_PACKETS => {
            *corrupt += 1;
            DemuxStep::Retry
        }
        Err(_) => DemuxStep::Fatal,
    }
}

impl Player {
    pub fn new(stream: &ffmpeg::Stream, config: PlayerConfig) -> Result<Self> {
        let mut decoder = VideoDecoder::new(stream)?;
        decoder.set_scaling(config.target_width, config.target_height)?;

        let encoder = {
            #[cfg(feature = "sixel-rs")]
            if config.protocol == ImageProtocol::Sixel {
                let diffusion = crate::sixel_rs::diffusion_from_str(&config.diffusion)
                    .unwrap_or(sixel_rs::optflags::DiffusionMethod::Auto);
                let quality = crate::sixel_rs::quality_from_str(&config.quality)
                    .unwrap_or(sixel_rs::optflags::Quality::Auto);
                Some(Encoder::new_sixel_rs(config.colors, diffusion, quality)?)
            } else {
                Some(Encoder::new(config.protocol, config.colors)?)
            }
            #[cfg(not(feature = "sixel-rs"))]
            Some(Encoder::new(config.protocol, config.colors)?)
        };

        let fps = {
            let r = stream.avg_frame_rate();
            if r.0 > 0 && r.1 > 0 {
                r.0 as f64 / r.1 as f64
            } else {
                30.0
            }
        };
        let frame_duration = 1.0 / fps;

        let tb = stream.time_base();
        let time_base = tb.0 as f64 / tb.1 as f64;

        let buffer_capacity = (config.target_width * config.target_height * 3) as usize;
        let rgb_buffer = Vec::with_capacity(buffer_capacity);

        Ok(Self {
            decoder,
            encoder,
            target_width: config.target_width,
            target_height: config.target_height,
            frame_duration,
            time_base,
            protocol: config.protocol,
            colors: config.colors,
            rgb_buffer,
            verbose: config.verbose,
            preview_mode: config.preview_mode,
            center: config.center,
            pipe_input: config.pipe_input,
        })
    }

    pub fn run(
        &mut self,
        mut ictx: ffmpeg::format::context::Input,
        video_stream_index: usize,
        mut audio: Option<AudioStream>,
        running: Arc<AtomicBool>,
    ) -> Result<()> {
        let (center_x, center_y) = crate::terminal::compute_center_offset(
            self.target_width,
            self.target_height,
            self.protocol,
            self.center,
        );

        let _cursor_guard = CursorGuard::new(self.protocol, center_y, self.target_height);
        {
            let mut lock = io::stdout().lock();
            clear_screen(&mut lock)?;
            hide_cursor(&mut lock)?;
        }

        let start = Instant::now();
        let mut stats = Stats::default();
        let mut clock = FrameClock::new(self.time_base, self.frame_duration, start);

        // A frame is several megabytes of escape codes, so it goes through one
        // buffered writer for the whole run instead of one `write` syscall per
        // 4 KiB chunk. The handle is not locked for the whole run because the
        // sixel-rs backend writes to stdout on its own.
        let mut out = BufWriter::with_capacity(8 * 1024 * 1024, io::stdout());

        // Settle the transport before the first frame, so the whole video goes
        // out the same way.
        let shared_memory = match self.encoder {
            Some(ref mut enc) => enc.probe_shared_memory(&mut out),
            None => false,
        };
        if self.verbose && self.protocol == ImageProtocol::Kitty {
            eprintln!(
                "kitty transfer: {}",
                if shared_memory {
                    "shared memory (t=s)"
                } else {
                    "base64 (t=d)"
                }
            );
        }

        let mut corrupt = 0u32;
        loop {
            if !running.load(Ordering::Acquire) {
                break;
            }

            let mut packet = ffmpeg::packet::Packet::empty();
            match demux_step(packet.read(&mut ictx), &mut corrupt) {
                DemuxStep::Packet => {}
                DemuxStep::Eof => break,
                DemuxStep::Retry => continue,
                DemuxStep::Fatal => {
                    return Err(Error::Ffmpeg(if self.pipe_input {
                        "cannot demux this stream from a pipe: the container index \
                         (MP4 moov atom) sits at the end of the file, so it has to be \
                         remuxed with `-movflags +faststart` or played from a file"
                            .to_string()
                    } else {
                        "cannot demux this stream".to_string()
                    }));
                }
            }

            if let Some(ref mut audio) = audio
                && packet.stream() == audio.stream_index
            {
                audio.decoder.decode_packet(&packet, &audio.sender);
                continue;
            }
            if packet.stream() != video_stream_index {
                continue;
            }

            if self.decoder.process_packet(&packet, &mut self.rgb_buffer)?
                && !self.render_frame(&mut clock, &mut stats, &mut out, center_x, center_y)?
            {
                break;
            }
        }

        while running.load(Ordering::Acquire) && self.decoder.flush(&mut self.rgb_buffer)? {
            if !self.render_frame(&mut clock, &mut stats, &mut out, center_x, center_y)? {
                break;
            }
        }

        // Release the audio the decoder and the resampler still hold, otherwise
        // the tail of the track is cut off.
        if let Some(ref mut audio) = audio {
            audio.decoder.flush(&audio.sender);
            if self.verbose && audio.decoder.dropped() > 0 {
                eprintln!(
                    "audio queue overflowed, {} buffers were dropped",
                    audio.decoder.dropped()
                );
            }
        }

        if self.verbose && stats.dropped > 0 {
            eprintln!(
                "{} frames dropped to stay in sync (the terminal could not keep up)",
                stats.dropped
            );
        }

        Ok(())
    }

    fn render_frame(
        &mut self,
        clock: &mut FrameClock,
        stats: &mut Stats,
        out: &mut dyn Write,
        center_x: u32,
        center_y: u32,
    ) -> Result<bool> {
        let pts = self.decoder.last_frame_pts();

        if let Pacing::Overdue = clock.pace(pts) {
            stats.dropped += 1;
            return Ok(true);
        }

        if let Some(ref mut enc) = self.encoder {
            enc.encode_frame_at(
                self.target_width as usize,
                self.target_height as usize,
                &self.rgb_buffer,
                center_x,
                center_y,
                out,
            )?;
        }

        stats.rendered += 1;

        if self.preview_mode
            && let Some(pts) = pts
            && pts as f64 * self.time_base >= PREVIEW_MAX_SECS
        {
            return Ok(false);
        }

        let elapsed = clock.start.elapsed().as_secs_f64();
        let fps = if elapsed > 0.0 {
            stats.rendered as f64 / elapsed
        } else {
            0.0
        };

        if self.verbose
            && let Some(ref enc) = self.encoder
        {
            let status_row = enc.status_row(self.target_height);
            // The transport only applies to kitty; the cell protocols have just
            // the one way of writing a frame.
            let transport = if self.protocol != ImageProtocol::Kitty {
                ""
            } else if enc.uses_shared_memory() {
                "/shm"
            } else {
                "/b64"
            };
            write!(
                out,
                "\x1b[{};1H\x1b[1mFPS:{:.1} F:{} D:{} T:{:.1}s {}x{} C:{} P:{}{} \x1b[0m\r",
                status_row,
                fps,
                stats.rendered,
                stats.dropped,
                elapsed,
                self.target_width,
                self.target_height,
                self.colors,
                enc.protocol_name(),
                transport,
            )?;
            out.flush()?;
        }

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pts unit is one frame, so `pts` counts frames from the start.
    fn frame_clock(start: Instant, fps: f64) -> FrameClock {
        FrameClock::new(1.0 / fps, 1.0 / fps, start)
    }

    #[test]
    fn frames_on_schedule_are_due() {
        let mut clock = frame_clock(Instant::now(), 100.0);
        for pts in 0..3 {
            assert!(matches!(clock.pace(Some(pts)), Pacing::Due), "pts {pts}");
        }
    }

    #[test]
    fn frames_far_behind_the_timeline_are_skipped() {
        // Playback started a second ago and no frame has been drawn yet.
        let start = Instant::now() - Duration::from_secs(1);
        let mut clock = frame_clock(start, 24.0);
        for pts in 0..3 {
            assert!(
                matches!(clock.pace(Some(pts)), Pacing::Overdue),
                "pts {pts}"
            );
        }
    }

    #[test]
    fn skipping_a_frame_does_not_shift_the_timeline() {
        // The whole point of dropping: the frames after it keep the deadlines
        // they had, so playback stays anchored to the wall clock instead of
        // inheriting the lag.
        let start = Instant::now() - Duration::from_secs(1);
        let mut clock = frame_clock(start, 24.0);
        assert!(matches!(clock.pace(Some(0)), Pacing::Overdue));
        // 24 frames of media later the timeline has caught up with now.
        assert!(matches!(clock.pace(Some(24)), Pacing::Due));
    }

    #[test]
    fn frames_without_timestamps_are_paced_by_the_frame_duration() {
        let mut clock = FrameClock::new(1.0, 1.0 / 100.0, Instant::now());
        let began = Instant::now();
        for _ in 0..10 {
            assert!(matches!(clock.pace(None), Pacing::Due));
        }
        // Nine intervals of 10 ms after the first frame is due immediately.
        assert!(
            began.elapsed() >= Duration::from_millis(80),
            "paced in {:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_sink_slower_than_the_frame_rate_makes_frames_drop() {
        // 100 fps source, but each frame takes 15 ms to draw: the clock has to
        // skip frames rather than let them queue up behind each other.
        let mut clock = FrameClock::new(0.01, 0.01, Instant::now());
        let (mut due, mut overdue) = (0, 0);
        for pts in 0..20 {
            match clock.pace(Some(pts)) {
                Pacing::Due => {
                    due += 1;
                    std::thread::sleep(Duration::from_millis(15));
                }
                Pacing::Overdue => overdue += 1,
            }
        }
        assert!(overdue > 0, "nothing was dropped");
        assert!(due > 0, "nothing was drawn");
        assert_eq!(due + overdue, 20);
    }

    #[test]
    fn a_stuck_demuxer_is_given_up_on_instead_of_retried_forever() {
        // `Input::packets()` retries `InvalidData` without a bound, which spins
        // at 100% CPU on a stream that can never be demuxed.
        let mut corrupt = 0;
        for attempt in 0..MAX_CORRUPT_PACKETS {
            let step = demux_step(Err(ffmpeg::Error::InvalidData), &mut corrupt);
            assert!(matches!(step, DemuxStep::Retry), "attempt {attempt}");
        }
        assert_eq!(corrupt, MAX_CORRUPT_PACKETS);
        assert!(matches!(
            demux_step(Err(ffmpeg::Error::InvalidData), &mut corrupt),
            DemuxStep::Fatal
        ));
    }

    #[test]
    fn a_demuxed_packet_clears_the_corrupt_streak() {
        let mut corrupt = 0;
        for _ in 0..5 {
            demux_step(Err(ffmpeg::Error::InvalidData), &mut corrupt);
        }
        assert!(matches!(
            demux_step(Ok(()), &mut corrupt),
            DemuxStep::Packet
        ));
        assert_eq!(corrupt, 0);
    }

    #[test]
    fn eof_ends_the_stream_and_other_errors_are_fatal() {
        let mut corrupt = 0;
        assert!(matches!(
            demux_step(Err(ffmpeg::Error::Eof), &mut corrupt),
            DemuxStep::Eof
        ));
        assert!(matches!(
            demux_step(Err(ffmpeg::Error::Exit), &mut corrupt),
            DemuxStep::Fatal
        ));
    }
}
