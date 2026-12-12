use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("FFmpeg error: {0}")]
    Ffmpeg(String),

    #[error("No video stream found")]
    NoVideoStream,

    #[error("Audio error: {0}")]
    Audio(String),

    #[error("Sixel encoder error: {0}")]
    Sixel(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Scaling not set")]
    ScalingNotSet,

    #[error("Decoder produced a frame without a usable pixel format")]
    UndecodableFrame,

    #[error("{0}")]
    Playback(String),

    #[error("Args error: {0}")]
    Args(String),

    #[error("Image error: {0}")]
    Image(String),
}

#[cfg(any(feature = "cli", feature = "ratatui"))]
impl From<image::ImageError> for Error {
    fn from(e: image::ImageError) -> Self {
        Error::Image(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(feature = "video")]
impl From<ffmpeg_next::Error> for Error {
    fn from(e: ffmpeg_next::Error) -> Self {
        Error::Ffmpeg(e.to_string())
    }
}

#[cfg(feature = "cli")]
impl From<ctrlc::Error> for Error {
    fn from(e: ctrlc::Error) -> Self {
        Error::Io(std::io::Error::other(e.to_string()))
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::Args(s)
    }
}
