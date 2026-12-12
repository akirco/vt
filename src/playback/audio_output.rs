//! Result of probing the audio output device.
//!
//! The frontend owns one and passes it to `SessionInputs`. Without the `audio`
//! feature only the sample rate and channel count remain (both 0), which the
//! core treats as "no audio" and uses the wall clock instead.

#[cfg(feature = "audio")]
pub struct AudioOutput {
    pub device: Option<cpal::Device>,
    pub config: Option<cpal::StreamConfig>,
    pub sample_rate: u32,
    pub channels: u32,
}

#[cfg(not(feature = "audio"))]
pub struct AudioOutput {
    pub sample_rate: u32,
    pub channels: u32,
}

impl AudioOutput {
    /// Whether a usable output config was found (device present and probe succeeded).
    pub fn is_available(&self) -> bool {
        #[cfg(feature = "audio")]
        {
            self.config.is_some()
        }
        #[cfg(not(feature = "audio"))]
        {
            false
        }
    }

    /// Probe the default output device. Without the `audio` feature this returns the disabled state.
    #[cfg(feature = "audio")]
    pub fn detect() -> Self {
        crate::playback::audio::detect_output()
    }

    #[cfg(not(feature = "audio"))]
    pub fn detect() -> Self {
        Self::disabled()
    }

    /// Do not open an audio device (used when `--audio` is off).
    pub fn disabled() -> Self {
        Self {
            #[cfg(feature = "audio")]
            device: None,
            #[cfg(feature = "audio")]
            config: None,
            sample_rate: 0,
            channels: 0,
        }
    }
}
