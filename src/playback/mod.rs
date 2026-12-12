//! Playback core: media opening, demux/decode, audio, clock sync, seek/pause,
//! the read watchdog, frame ownership and per-source sessions.
//!
//! This module does **not** depend on a terminal, a graphics protocol or an
//! event loop, so it compiles and runs pure logic tests without a display
//! server. Its only interfaces to a frontend are events::FrontendBridge (the
//! wake-up callback) and session::FrameEvent.

#[cfg(feature = "audio")]
pub mod audio;
pub mod audio_output;
pub mod clock;
pub mod demux;
pub mod events;
pub mod frame;
pub mod hwdecode;
pub mod media_open;
pub mod pause;
pub mod scale;
pub mod session;
pub mod source;
pub mod state;
pub mod video;
pub mod watchdog;
pub mod ytdlp;

pub use audio_output::AudioOutput;
pub use events::FrontendBridge;
pub use media_open::{duration_sec, init, open_input};
pub use scale::RgbScaler;
pub use session::{FrameEvent, SessionInputs, SourceSession};
pub use state::PlayerState;

/// Handle type for the audio output stream; without the audio feature this is
/// the uninhabited Infallible, so PlayerState and PumpCore keep the same shape.
#[cfg(feature = "audio")]
pub type AudioStream = cpal::Stream;
#[cfg(not(feature = "audio"))]
pub type AudioStream = std::convert::Infallible;
pub use ytdlp::reap_child;
