pub mod encoders;
pub mod error;
pub mod protocol;
pub mod terminal;

#[cfg(feature = "cli")]
pub mod args;
#[cfg(feature = "cli")]
pub mod config;
#[cfg(feature = "cli")]
pub mod image;
#[cfg(feature = "video")]
pub mod playback;
#[cfg(feature = "cli")]
pub mod video;

#[cfg(feature = "ratatui")]
pub mod ratatui;

#[cfg(feature = "cli")]
pub use config::Config;
pub use encoders::{Encoder, RenderResult};
pub use error::{Error, Result};
pub use protocol::ImageProtocol;
