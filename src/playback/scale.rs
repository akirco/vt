//! YUV frame -> RGB24: scaling and colour conversion shared by terminal
//! frontends.
//!
//! The renderer receives YUV frames at the decoder's native size (4K, say)
//! while the terminal only needs a few dozen pixels of RGB. The decoded frame
//! goes straight to swscale, which downsamples and converts in one pass with no
//! intermediate plane copy. The context, destination frame and output buffer
//! are cached per size, so a steady-state frame costs one scale write. GL
//! frontends do not use this (the shader samples YUV planes directly).

use crate::error::{Error, Result};
use ffmpeg_next::format::Pixel;
use ffmpeg_next::software::scaling::{context::Context, flag::Flags};
use ffmpeg_next::util::frame::video::Video;

use crate::playback::frame::YuvFrame;

/// Reusable YUV->RGB scaler; one instance works across frames and sources.
pub struct RgbScaler {
    scaler: Option<Context>,
    // (source format, source width, source height, target width, target height)
    params: Option<(Pixel, u32, u32, u32, u32)>,
    rgb: Video,
    out: Vec<u8>,
}

impl Default for RgbScaler {
    fn default() -> Self {
        Self::new()
    }
}

impl RgbScaler {
    pub fn new() -> Self {
        Self {
            scaler: None,
            params: None,
            rgb: Video::empty(),
            out: Vec::new(),
        }
    }

    /// Returns packed RGB24 (`width * height * 3` bytes), borrowed until the next call.
    pub fn rgb(&mut self, frame: &YuvFrame, width: u32, height: u32) -> Result<&[u8]> {
        let (width, height) = (width.max(1), height.max(1));
        let src = frame.av_frame();
        let (format, src_w, src_h) = (src.format(), src.width(), src.height());
        if format == Pixel::None || src_w == 0 || src_h == 0 {
            return Err(Error::UndecodableFrame);
        }
        let params = (format, src_w, src_h, width, height);
        if self.params != Some(params) {
            self.scaler = Some(Context::get(
                format,
                src_w,
                src_h,
                Pixel::RGB24,
                width,
                height,
                Flags::BILINEAR,
            )?);
            self.rgb = Video::new(Pixel::RGB24, width, height);
            self.out.resize(width as usize * height as usize * 3, 0);
            self.params = Some(params);
        }
        let Some(scaler) = self.scaler.as_mut() else {
            return Err(Error::ScalingNotSet);
        };
        scaler.run(src, &mut self.rgb)?;

        // swscale's RGB24 rows may be padded; copy them row by row into a packed buffer.
        let stride = self.rgb.stride(0);
        let row = width as usize * 3;
        let data = self.rgb.data(0);
        for y in 0..height as usize {
            let start = y * stride;
            self.out[y * row..(y + 1) * row].copy_from_slice(&data[start..start + row]);
        }
        Ok(&self.out)
    }
}
