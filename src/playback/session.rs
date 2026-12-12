// Runtime of a single media source: starts from an opened input, wires up the
// audio/video/demux threads, folds decode results into frame events and tears
// everything down at the end.
// This module knows nothing about any GUI: the frontend drives its own event
// loop, calls `poll()` to consume frame events and decides when to redraw.
use std::{
    cell::RefCell,
    process::Child,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[cfg(feature = "audio")]
use crate::playback::audio;
use crate::playback::{
    AudioStream,
    audio_output::AudioOutput,
    clock::MasterClock,
    demux::{self, SeekCtl, StreamInfo},
    events::FrontendBridge,
    frame::{Message, YuvFrame},
    pause::PauseGate,
    source::{AudioStatus, SourceShared, SourceStats},
    state::PlayerState,
    video,
    watchdog::ReadWatchdog,
};

// Result of one drain inside the message pump.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum PumpExit {
    Empty,        // the queue is empty
    End,          // played to the end
    Disconnected, // every sender is gone (the video thread panicked or exited)
}

/// Frame events the frontend consumes each event-loop turn. The core only produces events and never calls GUI APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameEvent {
    /// No new message; the frontend keeps waiting for its own events.
    Idle,
    /// A new frame was stored; the frontend should request a redraw.
    FrameReady,
    /// The source played to the end.
    End,
    /// The frame channel closed (the video thread exited); treat as ended.
    Disconnected,
}

// Fold one drain result into "the event for this turn + the exit event to
// deliver next turn". When a new frame and End arrive together, let the
// frontend draw the last frame first (matching the old pump's redraw-then-exit
// order) and deliver the exit next turn, so the final repaint is not lost.
fn fold_pump_exit(reason: PumpExit, frame_ready: bool) -> (FrameEvent, Option<FrameEvent>) {
    let exit = match reason {
        PumpExit::Empty => {
            return (
                if frame_ready {
                    FrameEvent::FrameReady
                } else {
                    FrameEvent::Idle
                },
                None,
            );
        }
        PumpExit::End => FrameEvent::End,
        PumpExit::Disconnected => FrameEvent::Disconnected,
    };
    if frame_ready {
        (FrameEvent::FrameReady, Some(exit))
    } else {
        (exit, None)
    }
}

// All inputs SourceSession needs, packed by the frontend after open+extract.
pub struct SessionInputs<'a> {
    pub ictx: ffmpeg_next::format::context::Input,
    pub ytdlp_child: Option<Child>,
    pub watchdog: Option<ReadWatchdog>,
    pub info: StreamInfo,
    pub dur: f64,
    pub paused: Arc<PauseGate>,
    pub volume: Arc<AtomicU32>,
    pub mute: Arc<AtomicBool>,
    pub audio: &'a AudioOutput,
    // Wake-up callback injected by the frontend (the core knows no GUI).
    pub events: Arc<FrontendBridge>,
    // Whether the source supports seeking: false for yt-dlp pipes, so the UI must not seek.
    pub seekable: bool,
}

pub struct SourceSession {
    info: StreamInfo,
    dur: f64,
    paused: Arc<PauseGate>,
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    volume: Arc<AtomicU32>,
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    mute: Arc<AtomicBool>,
    #[cfg(feature = "audio")]
    audio_device: Option<cpal::Device>,
    #[cfg(feature = "audio")]
    audio_config: Option<cpal::StreamConfig>,
    audio_rate: u32,
    audio_channels: u32,
    ictx: Option<ffmpeg_next::format::context::Input>,
    ytdlp_child: Option<Child>,
    watchdog: Option<ReadWatchdog>,
    // Whether the source supports seeking
    seekable: bool,
    events: Arc<FrontendBridge>,
    // Runtime handles (available after start)
    rx: Option<mpsc::Receiver<Message>>,
    shared: Option<Arc<SourceShared>>,
    seek_ctl: Option<Arc<SeekCtl>>,
    // Thread handles: shutdown stops/drops the channels first, then joins
    // briefly, so the main thread cannot exit while a background decoder (CUDA
    // especially) is still running FFmpeg cleanup and crash.
    video_handle: Option<std::thread::JoinHandle<()>>,
    audio_handle: Option<std::thread::JoinHandle<()>>,
    demux_handle: Option<std::thread::JoinHandle<()>>,
    // Frontend-side handles (shared with the window callbacks via the same Rc)
    frame_store: Rc<RefCell<Option<YuvFrame>>>,
    recycle_handle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    stream_handle: Rc<RefCell<Option<AudioStream>>>,
    seek_handle: Rc<RefCell<Option<Arc<SeekCtl>>>>,
    dur_handle: Rc<RefCell<f64>>,
    // Frame-event state machine: holds data handles only
    pump: PumpCore,
    // When a frame and an end message arrive in the same turn, deliver FrameReady first and the exit next turn
    pending_exit: Option<FrameEvent>,
    // The last frame is still in the slot waiting for the frontend: teardown (clear slot/drop audio stream) is deferred one turn
    pending_finish: bool,
}

// Bounded join: threads normally exit within milliseconds; when a network read
// or driver cleanup is stuck the UI must not hang forever, so after the timeout
// the thread is detached (the decoder still got time to clean up before exit).
fn join_bounded(handle: Option<std::thread::JoinHandle<()>>, timeout: Duration) {
    let Some(handle) = handle else { return };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

// Frame-event state machine: independent of any GUI, so it is easy to test.
// Drains the channel once per turn and returns the exit reason; frame/recycle/
// stream are Rc handles shared across sources (tests build their own).
struct PumpCore {
    frame_store: Rc<RefCell<Option<YuvFrame>>>,
    recycle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>,
    stream: Rc<RefCell<Option<AudioStream>>>,
}

impl PumpCore {
    fn store_frame(
        &mut self,
        new_frame: YuvFrame,
        seek_epoch: u64,
        redraw: &mut impl FnMut(),
    ) -> bool {
        if new_frame.seek_epoch != seek_epoch {
            if let Some(tx) = self.recycle.borrow().as_ref() {
                let _ = tx.send(new_frame);
            }
            return false;
        }
        if let Some(old_frame) = self.frame_store.borrow_mut().replace(new_frame)
            && let Some(tx) = self.recycle.borrow().as_ref()
        {
            let _ = tx.send(old_frame);
        }
        redraw();
        true
    }

    // Drain the message queue once. seek_epoch is the current seek epoch:
    // frames from an older epoch are recycled immediately. redraw is called
    // after a new frame is stored (a real pump passes win.redraw()).
    fn drain(
        &mut self,
        rx: &mpsc::Receiver<Message>,
        seek_epoch: u64,
        mut redraw: impl FnMut(),
    ) -> PumpExit {
        loop {
            match rx.try_recv() {
                Ok(Message::Frame(new_frame)) => {
                    self.store_frame(new_frame, seek_epoch, &mut redraw);
                }
                Ok(Message::End) => return PumpExit::End,
                Err(mpsc::TryRecvError::Disconnected) => return PumpExit::Disconnected,
                Err(mpsc::TryRecvError::Empty) => return PumpExit::Empty,
            }
        }
    }

    // Common teardown for End/Disconnected: clear the frame slot and the audio
    // stream. Setting the stream handle to None drops the cpal Stream so the
    // device is released before the source ends.
    fn finish(&self) {
        self.frame_store.borrow_mut().take();
        *self.recycle.borrow_mut() = None;
        *self.stream.borrow_mut() = None;
    }

    // On a source switch, replace the placeholder handles with the ones the frontend/PlayerState actually holds.
    fn bind_state(&mut self, state: &PlayerState) {
        self.frame_store = state.frame_store.clone();
        self.recycle = state.recycle_handle.clone();
        self.stream = state.stream_handle.clone();
    }
}

impl SourceSession {
    pub fn new(inputs: SessionInputs<'_>) -> Self {
        let SessionInputs {
            ictx,
            ytdlp_child,
            watchdog,
            info,
            dur,
            paused,
            volume,
            mute,
            audio,
            events,
            seekable,
        } = inputs;
        let frame_store = Rc::new(RefCell::new(None));
        let recycle_handle = Rc::new(RefCell::new(None));
        let stream_handle = Rc::new(RefCell::new(None));
        let dur_handle = Rc::new(RefCell::new(0.0));
        let pump = PumpCore {
            frame_store: frame_store.clone(),
            recycle: recycle_handle.clone(),
            stream: stream_handle.clone(),
        };
        Self {
            info,
            dur,
            paused,
            volume,
            mute,
            #[cfg(feature = "audio")]
            audio_device: audio.device.clone(),
            #[cfg(feature = "audio")]
            audio_config: audio.config,
            audio_rate: audio.sample_rate,
            audio_channels: audio.channels,
            ictx: Some(ictx),
            ytdlp_child,
            watchdog,
            seekable,
            events,
            rx: None,
            shared: None,
            seek_ctl: None,
            video_handle: None,
            audio_handle: None,
            demux_handle: None,
            frame_store,
            recycle_handle,
            stream_handle,
            seek_handle: Rc::new(RefCell::new(None)),
            dur_handle,
            pump,
            pending_exit: None,
            pending_finish: false,
        }
    }

    // Replace this session's placeholder handles with the Rc handles shared via
    // PlayerState, so frontend callbacks (drawing, keys) see this source's data.
    fn bind_state(&mut self, state: &PlayerState) {
        self.frame_store = state.frame_store.clone();
        self.recycle_handle = state.recycle_handle.clone();
        self.stream_handle = state.stream_handle.clone();
        self.seek_handle = state.seek_handle.clone();
        self.dur_handle = state.dur_handle.clone();
        self.pump.bind_state(state);
    }

    // Wire up and start all threads for this source. Audio failure degrades to silent/wall-clock instead of returning Err.
    pub fn start(&mut self, state: &PlayerState) {
        self.bind_state(state);
        let Some(ictx) = self.ictx.take() else {
            // A SourceSession is used once per source; a repeated start exits
            // gracefully rather than panicking on the UI thread (spawned threads
            // would lose shutdown/join).
            return;
        };
        *self.dur_handle.borrow_mut() = self.dur;
        let video_index = self.info.video_index;
        let audio_index = self.info.audio_index;
        let video_params = self.info.video_params.take();
        let audio_params = self.info.audio_params.take();
        let video_time_base = self.info.video_time_base;
        let timeline_origin = self.info.timeline_origin;

        self.paused.reset();

        // Master clock for this source (each source times itself from 0).
        // has_audio requires both a usable audio output and an audio track: a
        // video-only source treated as having audio never advances the sample
        // count, the clock stays at 0 and the video freezes on its first frame.
        let audio_state = Arc::new(AudioStatus::new());
        #[cfg(feature = "audio")]
        let has_audio = self.audio_config.is_some() && audio_index.is_some();
        #[cfg(not(feature = "audio"))]
        let has_audio = false;
        let (master_clock, samples_played_arc) = MasterClock::new(
            self.audio_rate,
            self.audio_channels,
            has_audio,
            audio_state.clone(),
        );
        // The cpal callback writes the device latency; the clock subtracts the "delivered but not yet audible" samples.
        let latency_arc = master_clock.latency_handle();

        // Ring-buffer clear flag: set by the audio thread on seek and honoured by the cpal callback on its next run.
        let ring_clear = Arc::new(AtomicBool::new(false));
        // Without the audio feature these only serve audio output.
        #[cfg(not(feature = "audio"))]
        let _ = (&samples_played_arc, &latency_arc, &ring_clear);
        let stats = Arc::new(SourceStats::new());

        // This source's audio output stream and ring buffer (video-only sources build none, to avoid holding a device node).
        #[cfg(feature = "audio")]
        let (audio_stream_opt, audio_thread) = {
            let (stream, mut producer) = if let (Some(device), Some(config)) =
                (self.audio_device.as_ref(), self.audio_config.as_ref())
                && audio_index.is_some()
            {
                let build = |cfg: &cpal::StreamConfig| {
                    audio::build_output_stream(audio::AudioOutParams {
                        device,
                        config: cfg,
                        samples_played: &samples_played_arc,
                        latency: &latency_arc,
                        audio_state: &audio_state,
                        volume: &self.volume,
                        mute: &self.mute,
                        ring_clear: &ring_clear,
                        stats: &stats,
                    })
                };
                // Try the preferred period first, then fall back to 2048 frames
                // and the device default. This adapts to device capability
                // without changing an already-built stream.
                let mut candidates = vec![*config];
                if !matches!(config.buffer_size, cpal::BufferSize::Fixed(2048)) {
                    candidates.push(cpal::StreamConfig {
                        buffer_size: cpal::BufferSize::Fixed(2048),
                        ..*config
                    });
                }
                candidates.push(cpal::StreamConfig {
                    buffer_size: cpal::BufferSize::Default,
                    ..*config
                });
                let mut built = None;
                for cfg in &candidates {
                    if let Ok(v) = build(cfg) {
                        // Keep the accepted config too: the clock's extrapolation
                        // cap must follow the real buffer period (see
                        // set_output_period_frames).
                        built = Some((v, *cfg));
                        break;
                    }
                }
                match built {
                    Some(((stream, producer, space), cfg)) => {
                        // The smoothed clock's extrapolation cap uses the real
                        // buffer period: Fixed(n) uses n; Default is driver-chosen
                        // and unqueryable, so keep 50ms.
                        if let cpal::BufferSize::Fixed(frames) = cfg.buffer_size {
                            master_clock.set_output_period_frames(frames);
                        }
                        (Some(stream), Some((producer, space)))
                    }
                    None => {
                        // Stream build failed: mark failure so the clock falls back to the wall clock.
                        audio_state.mark_failed();
                        (None, None)
                    }
                }
            } else {
                (None, None)
            };
            // Whether an audio decode thread really starts. Without a consumer
            // the audio packet channel must not be created, or demux would block
            // forever on the audio send (A1).
            let thread = match (producer.take(), audio_params) {
                (Some((producer, space)), Some(parameters)) if audio_index.is_some() => {
                    Some((producer, space, parameters))
                }
                _ => None,
            };
            (stream, thread)
        };
        #[cfg(not(feature = "audio"))]
        let audio_stream_opt: Option<AudioStream> = None;
        #[cfg(not(feature = "audio"))]
        let _ = audio_params;
        *self.stream_handle.borrow_mut() = audio_stream_opt;

        #[cfg(feature = "audio")]
        let has_audio_thread = audio_thread.is_some();
        #[cfg(not(feature = "audio"))]
        let has_audio_thread = false;

        // Seek coordinator: one video thread always, plus the audio thread when present.
        let seek_ctl = Arc::new(SeekCtl::new(1 + usize::from(has_audio_thread)));
        // Unseekable sources (yt-dlp pipes): the UI does not seek, and a failed seek must not reset the decoder.
        seek_ctl.set_seekable(self.seekable);
        *self.seek_handle.borrow_mut() = Some(seek_ctl.clone());

        // Bounded channel: a stalled UI applies backpressure on the video thread's send instead of piling up frames.
        let (tx, rx) = mpsc::sync_channel::<Message>(2);
        let (recycle_tx, recycle_rx) = mpsc::channel::<YuvFrame>();
        *self.recycle_handle.borrow_mut() = Some(recycle_tx);

        let stop = Arc::new(AtomicBool::new(false));
        let (video_tx, video_rx) = mpsc::sync_channel::<demux::TimedPacket>(100);
        let (audio_tx, audio_rx) = if has_audio_thread {
            let (tx, rx) = mpsc::sync_channel::<demux::TimedPacket>(200);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        #[cfg(not(feature = "audio"))]
        let _ = &audio_rx;

        self.demux_handle = Some(demux::spawn_demux_thread(demux::DemuxCtx {
            ictx,
            video_index,
            audio_index,
            video_tx,
            audio_tx,
            ctl: seek_ctl.clone(),
            timeline_origin,
            stop: stop.clone(),
            watchdog: self.watchdog.take(),
            paused: self.paused.clone(),
            stats: Some(stats.clone()),
        }));

        let sync = Arc::new((Mutex::new(()), Condvar::new()));
        if !has_audio_thread {
            audio_state.mark_finished();
            sync.1.notify_all();
        }

        // These Arcs are no longer used here, so move them into shared and skip a refcount bump.
        let shared = Arc::new(SourceShared::new(
            self.paused.clone(),
            audio_state,
            sync,
            seek_ctl.clone(),
            stop,
            stats,
        ));

        #[cfg(feature = "audio")]
        if let Some((producer, space, audio_parameters)) = audio_thread {
            let Some(audio_rx) = audio_rx else {
                return;
            };
            self.audio_handle = Some(audio::spawn_audio_thread(audio::AudioThreadCtx {
                audio_rx,
                audio_parameters,
                producer,
                sample_rate: self.audio_rate,
                channels: self.audio_channels,
                shared: shared.clone(),
                samples_played: samples_played_arc,
                ring_clear,
                space,
            }));
        }

        self.video_handle = Some(video::spawn_video_thread(video::VideoThreadCtx {
            tx,
            recycle_rx,
            clock: master_clock,
            shared: shared.clone(),
            video_rx,
            video_parameters: video_params,
            video_time_base,
            timeline_origin,
            has_audio,
            events: self.events.clone(),
        }));

        self.rx = Some(rx);
        self.seek_ctl = Some(seek_ctl);
        self.shared = Some(shared);
    }

    // Source finished: detach the UI's seek coordinator and disable seekable.
    // Otherwise keys pressed between End and shutdown still request seeks, the
    // decode threads are gone so packets are dropped, and the user sees a stuck
    // playhead that ignores the arrow keys.
    fn disable_seek(&self) {
        self.seek_handle.borrow_mut().take();
        if let Some(ctl) = self.seek_ctl.as_ref() {
            ctl.set_seekable(false);
        }
    }

    /// Runtime counters for this source (available after `start`), for a frontend HUD.
    pub fn stats(&self) -> Option<Arc<SourceStats>> {
        self.shared.as_ref().map(|shared| shared.stats.clone())
    }

    /// Consume one frame event (non-blocking; drives no event loop).
    ///
    /// The frontend calls this from its own loop: `Idle` keeps waiting,
    /// `FrameReady` asks it to redraw, `End` / `Disconnected` finish the source.
    /// The core never calls wait/redraw. Waiting for the first frame uses the
    /// same interface; the frontend shows its window after the first `FrameReady`.
    pub fn poll(&mut self) -> FrameEvent {
        if let Some(exit) = self.pending_exit.take() {
            // The previous FrameReady carried the last frame: finish after the frontend took it.
            if self.pending_finish {
                self.pump.finish();
                self.pending_finish = false;
            }
            return exit;
        }
        let (Some(rx), Some(seek_ctl)) = (self.rx.as_ref(), self.seek_ctl.as_ref()) else {
            return FrameEvent::Disconnected;
        };
        let mut frame_ready = false;
        let reason = self.pump.drain(rx, seek_ctl.epoch(), || frame_ready = true);
        if matches!(reason, PumpExit::Empty) {
            return if frame_ready {
                FrameEvent::FrameReady
            } else {
                FrameEvent::Idle
            };
        }
        self.disable_seek();
        let (event, pending) = fold_pump_exit(reason, frame_ready);
        if pending.is_some() {
            // This turn still has a last frame for the frontend: defer teardown and keep the frame slot.
            self.pending_finish = true;
        } else {
            self.pump.finish();
        }
        self.pending_exit = pending;
        event
    }

    // Common teardown: set stop to wake every blocked thread, drop the frame channel, reap yt-dlp and print stats.
    pub fn shutdown(&mut self) {
        if let Some(shared) = self.shared.as_ref() {
            shared.stop.store(true, Ordering::Relaxed);
            shared.audio_state.mark_finished();
            shared.paused.wake();
            shared.done_cond.1.notify_all();
        }
        // Drop the receiver: a video thread blocked in send gets Err immediately.
        self.rx = None;
        // Clear the frontend handles so keys or drawing during shutdown or the next source do not read stale data.
        self.frame_store.borrow_mut().take();
        *self.recycle_handle.borrow_mut() = None;
        *self.stream_handle.borrow_mut() = None;
        *self.seek_handle.borrow_mut() = None;
        *self.dur_handle.borrow_mut() = 0.0;
        // Wait for the video/audio threads to release decoders, CUDA devices and
        // so on before the process exits; otherwise in release builds the main
        // thread can exit first and a background av_buffer_unref crashes.
        join_bounded(self.video_handle.take(), Duration::from_secs(3));
        join_bounded(self.audio_handle.take(), Duration::from_secs(2));
        join_bounded(self.demux_handle.take(), Duration::from_secs(1));
        crate::playback::reap_child(&mut self.ytdlp_child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::frame::YuvFrame;

    // New boundary: the core folds one drain into frame events without any GUI.
    #[test]
    fn frame_events_fold_drain_results_without_gui() {
        assert_eq!(
            fold_pump_exit(PumpExit::Empty, false),
            (FrameEvent::Idle, None)
        );
        assert_eq!(
            fold_pump_exit(PumpExit::Empty, true),
            (FrameEvent::FrameReady, None)
        );
        assert_eq!(
            fold_pump_exit(PumpExit::End, false),
            (FrameEvent::End, None)
        );
        // A frame and the end in one turn: redraw first, exit next turn.
        assert_eq!(
            fold_pump_exit(PumpExit::End, true),
            (FrameEvent::FrameReady, Some(FrameEvent::End))
        );
        assert_eq!(
            fold_pump_exit(PumpExit::Disconnected, true),
            (FrameEvent::FrameReady, Some(FrameEvent::Disconnected))
        );
    }

    // Build a metadata-only 2x2 frame (PumpCore reads only pts_sec/seek_epoch
    // and never touches pixels; the buffer is still real YUV420P so YuvFrame's
    // invariants hold).
    fn frame(pts_sec: f64, seek_epoch: u64) -> YuvFrame {
        YuvFrame::new(
            Box::new(ffmpeg_next::util::frame::video::Video::new(
                ffmpeg_next::format::Pixel::YUV420P,
                2,
                2,
            )),
            pts_sec,
            seek_epoch,
        )
    }

    // Build a frontend-independent pump core; the recycle sender is optional.
    fn core_with(recycle: Rc<RefCell<Option<mpsc::Sender<YuvFrame>>>>) -> PumpCore {
        PumpCore {
            frame_store: Rc::new(RefCell::new(None)),
            recycle,
            stream: Rc::new(RefCell::new(None)),
        }
    }

    // A normal frame: stored once, redrawn once.
    #[test]
    fn pump_stores_current_frame_and_requests_redraw() {
        let mut core = core_with(Rc::new(RefCell::new(None)));
        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(5.0, 7))).unwrap();

        let mut redraws = 0;
        assert!(matches!(
            core.drain(&rx, 7, || redraws += 1),
            PumpExit::Empty
        ));
        assert_eq!(redraws, 1, "新帧入店必须请求重绘");
        assert!(core.frame_store.borrow().is_some(), "当前代数的帧应上屏");
    }

    // A frame from an older epoch queued before a seek: must not be shown and must be recycled to the decoder.
    #[test]
    fn pump_recycles_frames_from_older_seek_epochs() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(recycle.clone());
        let (r_tx, r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);

        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(1.0, 1))).unwrap(); // old epoch 1, current 2
        let mut redraws = 0;
        assert!(matches!(
            core.drain(&rx, 2, || redraws += 1),
            PumpExit::Empty
        ));
        assert_eq!(redraws, 0, "旧代数帧不能触发重绘");
        assert!(core.frame_store.borrow().is_none(), "旧代数帧不能上屏");
        let recycled = r_rx.try_recv().expect("旧帧必须回收到解码线程");
        assert_eq!(recycled.seek_epoch, 1);
    }

    // When a new frame replaces an old one, the old frame is recycled too (frame pool reuse).
    #[test]
    fn pump_recycles_the_replaced_frame() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(recycle.clone());
        let (r_tx, r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);

        let (tx, rx) = mpsc::channel();
        tx.send(Message::Frame(frame(1.0, 0))).unwrap();
        tx.send(Message::Frame(frame(2.0, 0))).unwrap();
        core.drain(&rx, 0, || {});

        assert_eq!(
            core.frame_store.borrow().as_ref().unwrap().pts_sec,
            2.0,
            "后到的帧覆盖先到的帧"
        );
        let old = r_rx.try_recv().expect("被替换的旧帧应回收");
        assert_eq!(old.pts_sec, 1.0);
    }

    // End: teardown clears the frame slot, the recycle sender and the audio stream handle.
    #[test]
    fn pump_end_finish_clears_state() {
        let recycle = Rc::new(RefCell::new(None));
        let mut core = core_with(recycle.clone());
        let (r_tx, _r_rx) = mpsc::channel();
        *recycle.borrow_mut() = Some(r_tx);
        *core.frame_store.borrow_mut() = Some(frame(1.0, 0));

        let (tx, rx) = mpsc::channel();
        tx.send(Message::End).unwrap();
        assert!(matches!(core.drain(&rx, 0, || {}), PumpExit::End));

        core.finish();
        assert!(core.frame_store.borrow().is_none());
        assert!(recycle.borrow().is_none(), "音频流句柄必须释放");
    }

    // Every sender is gone (the video thread crashed): report Disconnected, not
    // End, so the caller can log it and move to the next source.
    #[test]
    fn pump_reports_disconnected_not_end() {
        let mut core = core_with(Rc::new(RefCell::new(None)));
        let (tx, rx) = mpsc::channel::<Message>();
        drop(tx);
        assert!(matches!(core.drain(&rx, 0, || {}), PumpExit::Disconnected));
    }
}
