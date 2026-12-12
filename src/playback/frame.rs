// Frames passed from the decode thread to the frontend.
use ffmpeg_next::Rational;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::util::frame::video::Video;

// Display size corrected for SAR (sample aspect ratio): non-square pixels
// (anamorphic widescreen, sar != 1) widen the width by the ratio so content is
// not stretched. Invalid or square SAR is returned unchanged.
pub fn sar_corrected(w: u32, h: u32, sar: Rational) -> (u32, u32) {
    if sar.numerator() > 0 && sar.denominator() > 0 && sar.numerator() != sar.denominator() {
        let dw = ((w as u64 * sar.numerator() as u64) / sar.denominator() as u64).max(1) as u32;
        (dw, h)
    } else {
        (w, h)
    }
}

// Row stride of one plane of a decoded frame (i32, possibly negative).
// frame::Video::stride() cannot be used: it returns usize, so a negative
// linesize (vertically flipped rows) has already become a huge usize and lost
// its sign. The usize -> i64 -> i32 round trip is exact for two's complement
// and restores negative linesizes correctly.
pub fn linesize(f: &Video, plane: usize) -> i32 {
    f.stride(plane) as i64 as i32
}

// Known planar YUV pixel formats. swscale reads these directly, so they need
// no conversion to 420P first; semi-planar NV12/P010 is handled separately by
// the video thread.
pub(crate) fn is_planar_format(pixel: Pixel) -> bool {
    matches!(
        pixel,
        Pixel::YUV410P
            | Pixel::YUV411P
            | Pixel::YUVJ411P
            | Pixel::YUV420P
            | Pixel::YUVJ420P
            | Pixel::YUV422P
            | Pixel::YUVJ422P
            | Pixel::YUV440P
            | Pixel::YUVJ440P
            | Pixel::YUV444P
            | Pixel::YUVJ444P
            | Pixel::YUV420P9LE
            | Pixel::YUV422P9LE
            | Pixel::YUV444P9LE
            | Pixel::YUV420P10LE
            | Pixel::YUV422P10LE
            | Pixel::YUV444P10LE
            | Pixel::YUV440P10LE
            | Pixel::YUV420P12LE
            | Pixel::YUV422P12LE
            | Pixel::YUV444P12LE
            | Pixel::YUV440P12LE
            | Pixel::YUV420P14LE
            | Pixel::YUV422P14LE
            | Pixel::YUV444P14LE
            | Pixel::YUV420P16LE
            | Pixel::YUV422P16LE
            | Pixel::YUV444P16LE
    )
}

// A video YUV frame: owns the AVFrame produced by the decoder/scaler directly,
// with no copy. The frontend hands it to swscale for scaling and YUV->RGB, so
// no extra plane copy is needed. Frames flow from decode to draw to recycle,
// and the buffer is reused after recycling.
pub struct YuvFrame {
    // Pixel data ownership (read-only for the frontend; recycled to the decoder after drawing)
    buf: Box<Video>,
    pub pts_sec: f64, // frame timestamp in seconds
    // Seek epoch when the frame was produced. After a seek the channel may
    // still hold frames from before it; the pump drops those so the old
    // position does not flash on screen.
    pub seek_epoch: u64,
}

impl YuvFrame {
    pub fn new(buf: Box<Video>, pts_sec: f64, seek_epoch: u64) -> Self {
        Self {
            buf,
            pts_sec,
            seek_epoch,
        }
    }

    // The decoder frame. The frontend passes it straight to swscale for scaling and colour conversion.
    #[inline]
    pub fn av_frame(&self) -> &Video {
        &self.buf
    }

    // Unwrap the underlying AVFrame so the decode thread can reuse it (and its pixel buffer).
    pub fn into_buf(self) -> Box<Video> {
        self.buf
    }
}

pub enum Message {
    Frame(YuvFrame),
    End,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sar_correction_cases() {
        assert_eq!(sar_corrected(1920, 1080, Rational::new(1, 1)), (1920, 1080));
        // 2:1 pixel ratio (anamorphic widescreen) -> doubled display width
        assert_eq!(sar_corrected(1920, 816, Rational::new(2, 1)), (3840, 816));
        assert_eq!(sar_corrected(640, 480, Rational::new(1, 0)), (640, 480));
    }

    #[test]
    fn planar_formats_are_recognised() {
        assert!(is_planar_format(Pixel::YUV420P));
        assert!(is_planar_format(Pixel::YUV444P10LE));
        assert!(!is_planar_format(Pixel::NV12));
        assert!(!is_planar_format(Pixel::RGB24));
    }
}
