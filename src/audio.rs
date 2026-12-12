use rodio::Player;
use rodio::buffer::SamplesBuffer;
use rodio::stream::DeviceSinkBuilder;
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use ffmpeg_next as ffmpeg;

pub struct AudioPlayerConfig {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Maximum number of decoded audio buffers waiting to be queued to the device.
pub const AUDIO_QUEUE_CAPACITY: usize = 16;

/// Maximum number of sources kept queued in the output device.
const MAX_QUEUED_SOURCES: usize = 24;

/// Upper bound for draining the resampler while flushing.
const MAX_FLUSH_ROUNDS: usize = 64;

pub struct AudioPlayer {
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AudioPlayer {
    pub fn new(
        config: AudioPlayerConfig,
        samples_rx: Receiver<Vec<f32>>,
        running: Arc<AtomicBool>,
    ) -> Option<Self> {
        let channels = NonZeroU16::new(config.channels)?;
        let sample_rate = NonZeroU32::new(config.sample_rate)?;
        let running_clone = running.clone();
        let paused = Arc::new(AtomicBool::new(false));
        let paused_clone = paused.clone();

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let handle = thread::spawn(move || {
            let sink = match DeviceSinkBuilder::open_default_sink() {
                Ok(mut sink) => {
                    sink.log_on_drop(false);
                    let _ = ready_tx.send(true);
                    sink
                }
                Err(_) => {
                    let _ = ready_tx.send(false);
                    return;
                }
            };

            let player = Player::connect_new(sink.mixer());

            loop {
                if !running_clone.load(Ordering::Acquire) {
                    break;
                }

                // The sink has to learn about a pause even while no new
                // samples arrive, so wait with a timeout instead of blocking
                // on the queue forever.
                if paused_clone.load(Ordering::Acquire) {
                    player.pause();
                } else {
                    player.play();
                }

                let samples = match samples_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(samples) => samples,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if samples.is_empty() {
                    continue;
                }

                if player.len() > MAX_QUEUED_SOURCES {
                    player.skip_one();
                }

                let source = SamplesBuffer::new(channels, sample_rate, samples);
                player.append(source);
            }

            while !player.empty() && running_clone.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(100));
            }
        });

        match ready_rx.recv() {
            Ok(true) => Some(Self {
                running,
                paused,
                handle: Some(handle),
            }),
            _ => {
                let _ = handle.join();
                None
            }
        }
    }

    /// Pause or resume the sink without tearing down the device.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Let the queued audio play out, then join the thread.
    ///
    /// The caller must drop the sample sender first: the audio thread leaves
    /// its receive loop on `Disconnected` and drains the sink.
    pub fn finish(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct AudioDecoder {
    decoder: ffmpeg::codec::decoder::Audio,
    resampler: Option<ffmpeg::software::resampling::context::Context>,
    layout: Option<ffmpeg::ChannelLayout>,
    channels: u16,
    sample_rate: u32,
    dropped: u64,
    stopped: bool,
}

impl AudioDecoder {
    pub fn new(decoder: ffmpeg::codec::decoder::Audio) -> Option<Self> {
        let channels = decoder.channels();
        let sample_rate = decoder.rate();
        if channels == 0 || sample_rate == 0 {
            return None;
        }
        Some(Self {
            decoder,
            resampler: None,
            layout: None,
            channels,
            sample_rate,
            dropped: 0,
            stopped: false,
        })
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of buffers that were dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Build the resampler once the real input format and layout are known.
    ///
    /// Decoders are not required to expose a channel layout (PCM only reports a
    /// channel count), and the resampler rejects frames whose layout differs
    /// from the one it was configured with.
    fn ensure_resampler(&mut self, frame: &mut ffmpeg::util::frame::Audio) -> bool {
        if self.resampler.is_some() {
            return true;
        }

        let frame_layout = frame.channel_layout();
        let layout = if frame_layout.is_empty() {
            ffmpeg::ChannelLayout::default(self.channels as i32)
        } else {
            frame_layout
        };

        let resampler = ffmpeg::software::resampling::context::Context::get(
            frame.format(),
            layout,
            frame.rate(),
            ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
            layout,
            self.sample_rate,
        );

        match resampler {
            Ok(resampler) => {
                self.resampler = Some(resampler);
                self.layout = Some(layout);
                true
            }
            Err(_) => false,
        }
    }

    /// Resample one decoded frame and hand it to the audio thread.
    ///
    /// Returns false when the receiver is gone and decoding should stop.
    fn convert(
        &mut self,
        frame: &mut ffmpeg::util::frame::Audio,
        sink: &SyncSender<Vec<f32>>,
    ) -> bool {
        if !self.ensure_resampler(frame) {
            return true;
        }

        let Some(layout) = self.layout else {
            return true;
        };
        if frame.channel_layout().bits() != layout.bits() {
            frame.set_channel_layout(layout);
        }

        let Some(resampler) = self.resampler.as_mut() else {
            return true;
        };

        let mut resampled = ffmpeg::util::frame::Audio::empty();
        if resampler.run(frame, &mut resampled).is_err() {
            return true;
        }

        self.send(&resampled, sink)
    }

    fn send(&mut self, frame: &ffmpeg::util::frame::Audio, sink: &SyncSender<Vec<f32>>) -> bool {
        let count = frame.samples() * frame.channels() as usize;
        if count == 0 {
            return true;
        }

        let data = frame.data(0);
        if data.len() < count * std::mem::size_of::<f32>() {
            return true;
        }

        // SAFETY: the resampler output is packed F32 and FFmpeg allocates
        // audio buffers with f32 alignment, so the bytes form a valid slice.
        let samples =
            unsafe { std::slice::from_raw_parts(data.as_ptr() as *const f32, count) }.to_vec();

        match sink.try_send(samples) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.dropped += 1;
                true
            }
            Err(TrySendError::Disconnected(_)) => {
                self.stopped = true;
                false
            }
        }
    }

    pub fn decode_packet(&mut self, packet: &ffmpeg::packet::Packet, sink: &SyncSender<Vec<f32>>) {
        if self.stopped || self.decoder.send_packet(packet).is_err() {
            return;
        }

        let mut frame = ffmpeg::util::frame::Audio::empty();
        while self.decoder.receive_frame(&mut frame).is_ok() {
            if !self.convert(&mut frame, sink) {
                return;
            }
        }
    }

    /// Release the frames and the resampler delay the decoder still holds.
    ///
    /// Without this the tail of the audio (up to a few hundred milliseconds)
    /// is silently lost when the video stream ends.
    pub fn flush(&mut self, sink: &SyncSender<Vec<f32>>) {
        if self.stopped {
            return;
        }

        loop {
            match self.decoder.send_eof() {
                Ok(()) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {
                    let mut frame = ffmpeg::util::frame::Audio::empty();
                    if self.decoder.receive_frame(&mut frame).is_err() {
                        return;
                    }
                    if !self.convert(&mut frame, sink) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }

        let mut frame = ffmpeg::util::frame::Audio::empty();
        while self.decoder.receive_frame(&mut frame).is_ok() {
            if !self.convert(&mut frame, sink) {
                return;
            }
        }

        // Drain the samples the resampler kept internally. The loop is bounded
        // so a misbehaving resampler can never stall the shutdown.
        for _ in 0..MAX_FLUSH_ROUNDS {
            let mut out = ffmpeg::util::frame::Audio::empty();
            let flushed = match self.resampler.as_mut() {
                Some(resampler) => resampler.flush(&mut out),
                None => break,
            };
            match flushed {
                Ok(Some(_)) => {
                    if !self.send(&out, sink) {
                        return;
                    }
                }
                _ => break,
            }
        }
    }
}
