//! ratatui video widget: driven by playback::SourceSession, it only draws the newest frame.
use super::*;
use crate::error::Error;
use crate::playback::RgbScaler;
use crate::playback::{
    AudioOutput, FrameEvent, FrontendBridge, PlayerState, SessionInputs, SourceSession,
    demux::extract_streams, duration_sec, media_open::open_input,
};
use std::path::PathBuf;

/// The widget. All playback state lives in VideoPlayerState.
#[derive(Clone, Copy, Default)]
pub struct VideoPlayer;

impl VideoPlayer {
    pub fn new() -> Self {
        Self
    }
}

/// How a video is opened.
#[derive(Clone, Copy)]
pub struct VideoOptions {
    pub protocol: ImageProtocol,
    pub max_colors: u8,
    /// Deflate kitty payloads (o=z). Only terminals that advertise it accept it.
    pub compress: bool,
    /// Open the audio device and play the track.
    pub audio: bool,
    /// Probe kitty shared-memory transfer (t=s) at startup.
    ///
    /// The probe reads stdin, so the player has to be opened before the
    /// terminal event loop starts.
    pub shared_memory: bool,
}

impl Default for VideoOptions {
    fn default() -> Self {
        Self {
            protocol: ImageProtocol::HalfBlock,
            max_colors: 255,
            compress: false,
            audio: false,
            shared_memory: true,
        }
    }
}

/// The playback state: the source session, the latest encoded frame and the
/// status flags.
pub struct VideoPlayerState {
    protocol: ImageProtocol,
    state: PlayerState,
    session: Option<SourceSession>,
    encoder: Option<Encoder>,
    scaler: RgbScaler,
    cached: Option<EncodedFrame>,
    cached_area: Option<Rect>,
    target_area: Option<Rect>,
    dirty: bool,
    ended: bool,
    error: Option<String>,
    notice: Option<String>,
}

impl VideoPlayerState {
    /// Open the path and start decoding it.
    pub fn open(path: impl Into<PathBuf>, protocol: ImageProtocol) -> crate::error::Result<Self> {
        Self::open_with(
            path,
            VideoOptions {
                protocol,
                ..VideoOptions::default()
            },
        )
    }

    /// Open the source with explicit protocol, audio and compression options.
    ///
    /// `path` is a local file or an http(s) URL; page links go through yt-dlp
    /// exactly like the CLI. Streaming sources play while they download.
    pub fn open_with(
        path: impl Into<PathBuf>,
        options: VideoOptions,
    ) -> crate::error::Result<Self> {
        let path = path.into();
        let source = path
            .to_str()
            .ok_or_else(|| Error::Args("video path is not valid UTF-8".to_string()))?;
        let opened = open_input(source)?;
        let info = extract_streams(&opened.ictx)?;
        let dur = duration_sec(&opened.ictx);
        let state = PlayerState::new();
        // No audio device is opened unless asked: the playback core only builds a
        // stream when both a device and a config are present.
        let audio = if options.audio {
            AudioOutput::detect()
        } else {
            AudioOutput::disabled()
        };
        // Immediate-mode rendering polls on every draw, so the wake-up
        // callback has nothing to do.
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

        let mut encoder = match options.protocol {
            ImageProtocol::Kitty | ImageProtocol::Sixel => Some(Encoder::with_compression(
                options.protocol,
                options.max_colors,
                0,
                options.compress,
            )?),
            _ => None,
        };
        // The kitty shared-memory probe reads the terminal's reply from
        // stdin; the caller waits for this before starting the event loop.
        if options.shared_memory
            && options.protocol == ImageProtocol::Kitty
            && let Some(encoder) = encoder.as_mut()
        {
            let _ = encoder.probe_shared_memory(&mut std::io::stdout());
        }
        let notice = (options.audio && !audio.is_available())
            .then(|| "audio device unavailable".to_string());
        Ok(Self {
            protocol: options.protocol,
            state,
            session: Some(session),
            encoder,
            scaler: RgbScaler::new(),
            cached: None,
            cached_area: None,
            target_area: None,
            dirty: false,
            ended: false,
            error: None,
            notice,
        })
    }

    pub fn protocol(&self) -> ImageProtocol {
        self.protocol
    }

    pub fn is_paused(&self) -> bool {
        self.state.paused.is_paused()
    }

    pub fn is_finished(&self) -> bool {
        self.ended
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Non-fatal information, such as a missing audio device.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Pause or resume both the picture and the audio device.
    pub fn toggle_pause(&mut self) {
        self.state.paused.toggle();
    }

    /// Stop the session and wait for its threads to finish.
    pub fn stop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.shutdown();
        }
    }

    /// Consume one frame event from the playback core.
    fn poll(&mut self) {
        let event = match self.session.as_mut() {
            Some(session) => session.poll(),
            None => return,
        };
        match event {
            FrameEvent::FrameReady => self.pull_frame(),
            FrameEvent::End | FrameEvent::Disconnected => {
                self.stop();
                self.ended = true;
            }
            // Idle (and future events that need no repaint): nothing to do.
            _ => {}
        }
    }

    /// Encode the newest frame in the shared slot for the current area.
    fn pull_frame(&mut self) {
        let Some(area) = self.target_area else {
            return;
        };
        if area.width == 0 || area.height == 0 {
            return;
        }
        let (width, height) = image_size_for(self.protocol, area);
        // Run swscale on the decoded frame directly, with no full-frame plane copy.
        let store = self.state.frame_store.borrow();
        let Some(frame) = store.as_ref() else {
            return;
        };
        let Ok(rgb) = self.scaler.rgb(frame, width, height) else {
            return;
        };
        let encoded = match self.encoder.as_mut() {
            Some(encoder) => EncodedFrame::Sequence(encoder.encode_to_string(
                width as usize,
                height as usize,
                rgb,
                area.x as u32,
                area.y as u32,
            )),
            None => EncodedFrame::Pixels {
                width,
                height,
                data: rgb.to_vec(),
            },
        };
        self.cached = Some(encoded);
        self.cached_area = Some(area);
        self.dirty = true;
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer) {
        self.poll();
        if area.width == 0 || area.height == 0 {
            return;
        }

        if self.target_area != Some(area) {
            // The old frame was encoded for the old rectangle: clear the
            // graphics-protocol image before it is left behind.
            if let Some(old) = self.cached_area.take() {
                let (pixel_w, pixel_h) = image_size_for(self.protocol, old);
                let _ = crate::terminal::clear_image(
                    self.protocol,
                    pixel_w,
                    pixel_h,
                    old.x as u32,
                    old.y as u32,
                    &mut std::io::stdout(),
                );
            }
            self.target_area = Some(area);
            self.cached = None;
            self.pull_frame();
        }

        if let Some(ref error) = self.error {
            let message = Paragraph::new(Line::from(Span::styled(
                error.clone(),
                Style::default().fg(Color::Red),
            )));
            Widget::render(message, area, buf);
            return;
        }

        if self.cached_area == Some(area)
            && let Some(ref frame) = self.cached
        {
            match frame {
                EncodedFrame::Pixels {
                    width,
                    height,
                    data,
                } => render_cells(self.protocol, *width, *height, data, area, buf),
                EncodedFrame::Sequence(_) => {
                    // The image is written after the cell buffer is
                    // flushed; see flush_overlay.
                    reserve_area(area, buf);
                }
            }
            return;
        }

        let text = if self.ended { "Ended" } else { "Loading..." };
        let message = Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(Color::DarkGray),
        )));
        Widget::render(message, area, buf);
    }

    /// Write the current graphics-protocol frame after the cell buffer has
    /// been flushed. Cell protocols need no call.
    pub fn flush_overlay(&mut self) {
        if !self.dirty {
            return;
        }
        if let Some(EncodedFrame::Sequence(sequence)) = &self.cached {
            write_sequence(sequence);
        }
        self.dirty = false;
    }
}

impl StatefulWidget for VideoPlayer {
    type State = VideoPlayerState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        state.render(area, buf);
    }
}

impl Drop for VideoPlayerState {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pixels_frame_paints_the_area() {
        let area = Rect::new(0, 0, 2, 2);
        let mut state = VideoPlayerState {
            protocol: ImageProtocol::HalfBlock,
            state: PlayerState::new(),
            session: None,
            encoder: None,
            scaler: RgbScaler::new(),
            cached: Some(EncodedFrame::Pixels {
                width: 2,
                height: 4,
                data: vec![255u8; 2 * 4 * 3],
            }),
            cached_area: Some(area),
            target_area: Some(area),
            dirty: false,
            ended: false,
            error: None,
            notice: None,
        };
        let mut buf = Buffer::empty(area);
        state.render(area, &mut buf);

        assert_ne!(buf.cell((0, 0)).unwrap().bg, Color::Reset);
    }
}
