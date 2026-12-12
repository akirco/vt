use crate::encoder::Encoder;
use crate::protocol::ImageProtocol;
use crate::terminal::{cell_size, terminal_size};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::Color,
    text::{Line, Span},
    widgets::{Paragraph, StatefulWidget, Widget},
};
use std::io::Write;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

pub struct FontSize {
    pub width: u32,
    pub height: u32,
}

impl FontSize {
    pub fn from_terminal() -> Self {
        let (w, h) = cell_size();
        Self {
            width: w,
            height: h,
        }
    }

    pub fn cell_to_pixel(&self, cols: u32, rows: u32) -> (u32, u32) {
        (cols * self.width, rows * self.height)
    }

    pub fn pixel_to_cell(&self, px_w: u32, px_h: u32) -> (u32, u32) {
        (px_w.div_ceil(self.width), px_h.div_ceil(self.height))
    }

    /// Pixel size of the whole terminal.
    pub fn terminal_pixels() -> (u32, u32) {
        let (cols, rows) = terminal_size();
        Self::from_terminal().cell_to_pixel(cols, rows)
    }
}

/// Area average downscale of a raw RGB/RGBA buffer.
///
/// `image::imageops::resize` allocates a full size intermediate copy of the
/// source (plus per-row scratch buffers) before it writes the destination, so
/// its peak usage is roughly the source plus the result. This only allocates
/// the destination buffer, which is what matters when a large picture is
/// scaled down to a few hundred pixels.
fn downscale_area(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, channels: usize) -> Vec<u8> {
    let mut dst = vec![0u8; dw as usize * dh as usize * channels];

    for dy in 0..dh {
        let y0 = dy as u64 * sh as u64 / dh as u64;
        let y1 = (((dy + 1) as u64 * sh as u64) / dh as u64).max(y0 + 1);
        let rows = y1 - y0;

        for dx in 0..dw {
            let x0 = dx as u64 * sw as u64 / dw as u64;
            let x1 = (((dx + 1) as u64 * sw as u64) / dw as u64).max(x0 + 1);

            let mut acc = [0u64; 4];
            for sy in y0..y1 {
                let row = sy as usize * sw as usize * channels;
                for sx in x0..x1 {
                    let o = row + sx as usize * channels;
                    for (c, sum) in acc.iter_mut().enumerate().take(channels) {
                        *sum += src[o + c] as u64;
                    }
                }
            }

            let count = rows * (x1 - x0);
            let o = (dy as usize * dw as usize + dx as usize) * channels;
            for (c, sum) in acc.iter().enumerate().take(channels) {
                dst[o + c] = (sum / count) as u8;
            }
        }
    }

    dst
}

/// Downscale an image to the given pixel size.
///
/// Unlike `DynamicImage::resize_exact` this never materialises a full size
/// copy of the source, which matters for large images.
pub fn resize_to_rgb(img: &image::DynamicImage, width: u32, height: u32) -> image::RgbImage {
    let width = width.max(1);
    let height = height.max(1);

    match img {
        image::DynamicImage::ImageRgb8(buf) => {
            let (sw, sh) = buf.dimensions();
            if width < sw && height < sh {
                let data = downscale_area(buf.as_raw(), sw, sh, width, height, 3);
                image::RgbImage::from_raw(width, height, data)
                    .expect("downscale keeps the requested dimensions")
            } else {
                image::imageops::resize(buf, width, height, image::imageops::FilterType::Triangle)
            }
        }
        image::DynamicImage::ImageRgba8(buf) => {
            let (sw, sh) = buf.dimensions();
            let rgba = if width < sw && height < sh {
                let data = downscale_area(buf.as_raw(), sw, sh, width, height, 4);
                image::RgbaImage::from_raw(width, height, data)
                    .expect("downscale keeps the requested dimensions")
            } else {
                image::imageops::resize(buf, width, height, image::imageops::FilterType::Triangle)
            };
            image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [r, g, b, _] = rgba.get_pixel(x, y).0;
                image::Rgb([r, g, b])
            })
        }
        _ => image::imageops::resize(
            &img.to_rgb8(),
            width,
            height,
            image::imageops::FilterType::Triangle,
        ),
    }
}

/// Load an image already scaled to what the protocol needs.
///
/// The file is decoded at full resolution first, which is unavoidable without
/// a format specific decoder; the scaled copy is returned and the full size
/// bitmap is released before returning, so only the small image stays alive.
pub fn load_fitted_image(
    path: &str,
    protocol: ImageProtocol,
) -> Result<image::DynamicImage, image::ImageError> {
    let img = image::open(path)?;
    let (width, height) = terminal_image_size(protocol);
    Ok(image::DynamicImage::ImageRgb8(resize_to_rgb(
        &img, width, height,
    )))
}

/// Pixel size an image needs to fill a cell area with a given protocol.
///
/// The cell based protocols map pixels onto cells themselves, so they need a
/// different resolution than the graphics protocols, which draw a bitmap.
pub fn image_size_for(protocol: ImageProtocol, area: Rect) -> (u32, u32) {
    let (w, h) = (area.width as u32, area.height as u32);
    match protocol {
        ImageProtocol::HalfBlock => (w, h * 2),
        ImageProtocol::Braille => (w * 2, h * 4),
        ImageProtocol::Ascii => (w, h),
        _ => FontSize::from_terminal().cell_to_pixel(w, h),
    }
}

/// Pixel size an image needs to fill the whole terminal.
///
/// For the cell based protocols this is a fraction of the physical pixels,
/// which keeps the decoded image small.
pub fn terminal_image_size(protocol: ImageProtocol) -> (u32, u32) {
    let (cols, rows) = terminal_size();
    image_size_for(
        protocol,
        Rect::new(
            0,
            0,
            cols.min(u16::MAX as u32) as u16,
            rows.min(u16::MAX as u32) as u16,
        ),
    )
}

/// Where the image comes from.
///
/// A path is decoded in the worker thread and scaled down right after, so the
/// caller never holds the full size bitmap. Decoding itself still needs the
/// whole picture in memory for a moment.
#[derive(Clone)]
pub enum ImageSource {
    Image(Arc<image::DynamicImage>),
    Path(std::path::PathBuf),
}

impl ImageSource {
    fn is_empty(&self) -> bool {
        match self {
            Self::Image(img) => img.width() == 0 || img.height() == 0,
            // Nothing is known before the file is opened.
            Self::Path(_) => false,
        }
    }
}

/// A rendered image, ready to be drawn.
pub enum EncodedFrame {
    /// RGB pixels for the cell based protocols.
    Pixels {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    /// An escape sequence for the graphics protocols.
    Sequence(String),
}

fn pixel(data: &[u8], width: usize, x: usize, y: usize) -> (u8, u8, u8) {
    let o = (y * width + x) * 3;
    (data[o], data[o + 1], data[o + 2])
}

/// Draw the image as styled cells.
///
/// One cell holds one character, so the image is described by the cell's
/// foreground and background colour instead of escape sequences. Ratatui
/// diffs the cells itself, which keeps the image in sync with the rest of the
/// interface and keeps it from being overwritten.
fn render_cells(
    protocol: ImageProtocol,
    width: u32,
    height: u32,
    data: &[u8],
    area: Rect,
    buf: &mut Buffer,
) {
    let (w, h) = (width as usize, height as usize);
    match protocol {
        ImageProtocol::HalfBlock => halfblock_cells(w, h, data, area, buf),
        ImageProtocol::Braille => braille_cells(w, h, data, area, buf),
        ImageProtocol::Ascii => ascii_cells(w, h, data, area, buf),
        _ => {}
    }
}

/// One cell covers one pixel column and two pixel rows.
fn halfblock_cells(width: usize, height: usize, data: &[u8], area: Rect, buf: &mut Buffer) {
    for row in 0..area.height {
        let py = row as usize * 2;
        if py >= height {
            break;
        }
        for col in 0..area.width {
            let px = col as usize;
            if px >= width {
                break;
            }
            let top = pixel(data, width, px, py);
            let bottom = if py + 1 < height {
                pixel(data, width, px, py + 1)
            } else {
                top
            };
            if let Some(cell) = buf.cell_mut((area.x + col, area.y + row)) {
                cell.set_char('\u{2580}')
                    .set_fg(Color::Rgb(top.0, top.1, top.2))
                    .set_bg(Color::Rgb(bottom.0, bottom.1, bottom.2));
            }
        }
    }
}

/// Dot bits of the braille block, per pixel row and column.
const BRAILLE_DOTS: [[u16; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

/// One cell covers two pixel columns and four pixel rows.
fn braille_cells(width: usize, height: usize, data: &[u8], area: Rect, buf: &mut Buffer) {
    for row in 0..area.height {
        let py0 = row as usize * 4;
        if py0 >= height {
            break;
        }
        for col in 0..area.width {
            let px0 = col as usize * 2;
            if px0 >= width {
                break;
            }

            let mut dots = [(0u8, 0u8, 0u8); 8];
            let mut sum = [0u32; 3];
            let mut lum_sum = 0u32;
            let mut count = 0u32;

            for (dy, row_bits) in BRAILLE_DOTS.iter().enumerate() {
                let py = py0 + dy;
                if py >= height {
                    break;
                }
                for (dx, _) in row_bits.iter().enumerate() {
                    let px = px0 + dx;
                    if px >= width {
                        break;
                    }
                    let color = pixel(data, width, px, py);
                    let lum = color.0 as u32 * 77 + color.1 as u32 * 150 + color.2 as u32 * 29;
                    let idx = dy * 2 + dx;
                    dots[idx] = color;
                    sum[0] += color.0 as u32;
                    sum[1] += color.1 as u32;
                    sum[2] += color.2 as u32;
                    lum_sum += lum;
                    count += 1;
                }
            }

            if count == 0 {
                continue;
            }

            let avg_lum = lum_sum / count;
            let mut bits = 0u16;
            let mut on = [0u32; 3];
            let mut on_count = 0u32;

            for (dy, row_bits) in BRAILLE_DOTS.iter().enumerate() {
                for (dx, bit) in row_bits.iter().enumerate() {
                    let idx = dy * 2 + dx;
                    if idx as u32 >= count {
                        break;
                    }
                    let color = dots[idx];
                    let lum = color.0 as u32 * 77 + color.1 as u32 * 150 + color.2 as u32 * 29;
                    if lum < avg_lum {
                        bits |= bit;
                        on[0] += color.0 as u32;
                        on[1] += color.1 as u32;
                        on[2] += color.2 as u32;
                        on_count += 1;
                    }
                }
            }

            let avg = (
                (sum[0] / count) as u8,
                (sum[1] / count) as u8,
                (sum[2] / count) as u8,
            );
            let fg = match on_count {
                0 => avg,
                n => ((on[0] / n) as u8, (on[1] / n) as u8, (on[2] / n) as u8),
            };

            if let Some(cell) = buf.cell_mut((area.x + col, area.y + row)) {
                cell.set_char(char::from_u32(0x2800 + bits as u32).unwrap_or('\u{2800}'))
                    .set_fg(Color::Rgb(fg.0, fg.1, fg.2))
                    .set_bg(Color::Rgb(avg.0, avg.1, avg.2));
            }
        }
    }
}

const ASCII_RAMP: &[u8] = b" .:-=+*#%@";

/// One cell covers one pixel.
fn ascii_cells(width: usize, height: usize, data: &[u8], area: Rect, buf: &mut Buffer) {
    for row in 0..area.height {
        let py = row as usize;
        if py >= height {
            break;
        }
        for col in 0..area.width {
            let px = col as usize;
            if px >= width {
                break;
            }
            let (r, g, b) = pixel(data, width, px, py);
            let lum = (r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8;
            let idx = (lum * (ASCII_RAMP.len() - 1) as u32 / 255) as usize;
            let ch = ASCII_RAMP[idx] as char;
            let fg = if lum > 140 {
                Color::Black
            } else {
                Color::White
            };
            if let Some(cell) = buf.cell_mut((area.x + col, area.y + row)) {
                cell.set_char(ch).set_fg(fg).set_bg(Color::Rgb(r, g, b));
            }
        }
    }
}

/// Reserve a cell area so ratatui never draws over it.
///
/// The graphics protocols paint into the terminal outside of the cell grid, so
/// the cells underneath have to be skipped during diffing.
fn reserve_area(area: Rect, buf: &mut Buffer) {
    for row in area.y..area.y + area.height {
        for col in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((col, row)) {
                cell.set_diff_option(CellDiffOption::Skip);
            }
        }
    }
}

/// Write a graphics protocol sequence to the terminal.
fn write_sequence(sequence: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(sequence.as_bytes());
    let _ = stdout.flush();
}

pub struct ImageWidget {
    protocol: ImageProtocol,
    max_colors: u8,
    data: Vec<u8>,
    pixel_width: usize,
    pixel_height: usize,
}

impl ImageWidget {
    pub fn new(
        encoder_type: ImageProtocol,
        max_colors: u8,
        data: Vec<u8>,
        pixel_width: usize,
        pixel_height: usize,
    ) -> Self {
        Self {
            protocol: encoder_type,
            max_colors,
            data,
            pixel_width,
            pixel_height,
        }
    }

    pub fn from_image(
        encoder_type: ImageProtocol,
        max_colors: u8,
        img: &image::DynamicImage,
        area: Rect,
    ) -> Self {
        let (max_px_w, max_px_h) = image_size_for(encoder_type, area);

        let rgb = resize_to_rgb(img, max_px_w, max_px_h);
        let pw = rgb.width() as usize;
        let ph = rgb.height() as usize;
        let raw = rgb.into_raw();

        Self {
            protocol: encoder_type,
            max_colors,
            data: raw,
            pixel_width: pw,
            pixel_height: ph,
        }
    }
}

impl Widget for ImageWidget {
    fn render(self, area: Rect, buf: &mut Buffer) {
        match self.protocol {
            ImageProtocol::Kitty | ImageProtocol::Sixel => {
                let mut enc = Encoder::new(self.protocol, self.max_colors)
                    .expect("encoder construction cannot fail");
                let sequence = enc.encode_to_string(
                    self.pixel_width,
                    self.pixel_height,
                    &self.data,
                    area.x as u32,
                    area.y as u32,
                );
                write_sequence(&sequence);
                reserve_area(area, buf);
            }
            _ => render_cells(
                self.protocol,
                self.pixel_width as u32,
                self.pixel_height as u32,
                &self.data,
                area,
                buf,
            ),
        }
    }
}

pub struct StatefulImage {
    encoder_type: ImageProtocol,
    max_colors: u8,
}

impl StatefulImage {
    pub fn new(encoder_type: ImageProtocol, max_colors: u8) -> Self {
        Self {
            encoder_type,
            max_colors,
        }
    }
}

impl StatefulWidget for StatefulImage {
    type State = ImageState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        if state.source_image.width() == 0 || state.source_image.height() == 0 {
            return;
        }

        if state.encoded_area != Some(area) {
            let (max_px_w, max_px_h) = image_size_for(self.encoder_type, area);
            let rgb = resize_to_rgb(&state.source_image, max_px_w, max_px_h);

            state.encoded = Some(match self.encoder_type {
                ImageProtocol::Kitty | ImageProtocol::Sixel => {
                    let mut enc = Encoder::new(self.encoder_type, self.max_colors)
                        .expect("encoder construction cannot fail");
                    let sequence = enc.encode_to_string(
                        rgb.width() as usize,
                        rgb.height() as usize,
                        rgb.as_raw(),
                        area.x as u32,
                        area.y as u32,
                    );
                    write_sequence(&sequence);
                    EncodedFrame::Sequence(sequence)
                }
                _ => EncodedFrame::Pixels {
                    width: rgb.width(),
                    height: rgb.height(),
                    data: rgb.into_raw(),
                },
            });
            state.encoded_area = Some(area);
        }

        // Ratatui is immediate mode, the cells have to be filled again every
        // frame.
        match state.encoded {
            Some(EncodedFrame::Pixels {
                width,
                height,
                ref data,
            }) => render_cells(self.encoder_type, width, height, data, area, buf),
            Some(EncodedFrame::Sequence(_)) => reserve_area(area, buf),
            None => {}
        }
    }
}

pub struct ImageState {
    pub source_image: Arc<image::DynamicImage>,
    encoded: Option<EncodedFrame>,
    encoded_area: Option<Rect>,
}

impl ImageState {
    pub fn new(source_image: impl Into<Arc<image::DynamicImage>>) -> Self {
        Self {
            source_image: source_image.into(),
            encoded: None,
            encoded_area: None,
        }
    }
}

/// Everything that decides what an encoded frame looks like.
///
/// Results carry the key they were produced for, so a frame that was encoded
/// for an area the widget no longer occupies can be recognised and dropped.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct FrameKey {
    pub area: Rect,
    pub protocol: ImageProtocol,
    pub compress: bool,
}

struct EncodeRequest {
    key: FrameKey,
    source: ImageSource,
    max_colors: u8,
}

struct EncodeResult {
    key: FrameKey,
    result: Result<EncodedFrame, String>,
}

pub struct ImageWorker {
    tx: mpsc::Sender<EncodeRequest>,
    result_rx: mpsc::Receiver<EncodeResult>,
}

impl Default for ImageWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageWorker {
    pub fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<EncodeRequest>();
        let (res_tx, res_rx) = mpsc::channel::<EncodeResult>();

        thread::spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                // Resizing a window queues one request per frame. Every request
                // but the newest is already obsolete by the time the worker
                // gets to it, so drop the backlog instead of encoding all of
                // it one after another.
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }

                let key = req.key;
                let (max_px_w, max_px_h) = image_size_for(key.protocol, key.area);

                // A picture from disk is decoded and scaled here, the full
                // size bitmap never reaches the caller.
                let rgb = match req.source {
                    ImageSource::Path(ref path) => match image::open(path) {
                        Ok(img) => {
                            let rgb = resize_to_rgb(&img, max_px_w, max_px_h);
                            drop(img);
                            rgb
                        }
                        Err(e) => {
                            let _ = res_tx.send(EncodeResult {
                                key,
                                result: Err(format!("Failed to load image: {}", e)),
                            });
                            continue;
                        }
                    },
                    ImageSource::Image(ref img) => resize_to_rgb(img, max_px_w, max_px_h),
                };

                let result = match key.protocol {
                    ImageProtocol::Kitty | ImageProtocol::Sixel => {
                        let mut enc = Encoder::with_compression(
                            key.protocol,
                            req.max_colors,
                            0,
                            key.compress,
                        )
                        .expect("encoder construction cannot fail");
                        Ok(EncodedFrame::Sequence(enc.encode_to_string(
                            rgb.width() as usize,
                            rgb.height() as usize,
                            rgb.as_raw(),
                            key.area.x as u32,
                            key.area.y as u32,
                        )))
                    }
                    _ => Ok(EncodedFrame::Pixels {
                        width: rgb.width(),
                        height: rgb.height(),
                        data: rgb.into_raw(),
                    }),
                };

                let _ = res_tx.send(EncodeResult { key, result });
            }
        });

        Self {
            tx: req_tx,
            result_rx: res_rx,
        }
    }

    pub fn request(&mut self, source: ImageSource, key: FrameKey, max_colors: u8) {
        let _ = self.tx.send(EncodeRequest {
            key,
            source,
            max_colors,
        });
    }

    /// Take the newest finished frame, discarding anything older.
    pub fn poll(&self) -> Option<(Result<EncodedFrame, String>, FrameKey)> {
        let mut newest = None;
        while let Ok(r) = self.result_rx.try_recv() {
            newest = Some((r.result, r.key));
        }
        newest
    }
}

pub struct AsyncImageState {
    pub source: ImageSource,
    pub error: Option<String>,
    pub loading: bool,
    cached_frame: Option<EncodedFrame>,
    /// Key the cached frame was encoded for.
    cached_key: Option<FrameKey>,
    /// Key of the request that is currently in flight.
    pending_key: Option<FrameKey>,
    dirty: bool,
}

impl AsyncImageState {
    pub fn new(source_image: impl Into<Arc<image::DynamicImage>>) -> Self {
        Self::with_source(ImageSource::Image(source_image.into()))
    }

    /// Load the image from disk when it is needed.
    ///
    /// The picture is decoded in the worker thread and scaled down right
    /// after, so a large file never stays in memory.
    pub fn from_path(path: impl Into<std::path::PathBuf>) -> Self {
        Self::with_source(ImageSource::Path(path.into()))
    }

    fn with_source(source: ImageSource) -> Self {
        Self {
            source,
            error: None,
            loading: false,
            cached_frame: None,
            cached_key: None,
            pending_key: None,
            dirty: false,
        }
    }

    /// Force the cached frame to be written to the terminal again.
    ///
    /// Graphics protocol images live outside the cell grid, so they have to be
    /// re-sent after anything that clears the screen.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }
}

pub struct AsyncImageWidget<'a> {
    worker: &'a mut ImageWorker,
    encoder_type: ImageProtocol,
    max_colors: u8,
    compress: bool,
}

impl<'a> AsyncImageWidget<'a> {
    pub fn new(worker: &'a mut ImageWorker, encoder_type: ImageProtocol, max_colors: u8) -> Self {
        Self {
            worker,
            encoder_type,
            max_colors,
            compress: false,
        }
    }

    /// Deflate the kitty payload (`o=z`).
    pub fn with_compression(mut self, compress: bool) -> Self {
        self.compress = compress;
        self
    }
}

impl StatefulWidget for AsyncImageWidget<'_> {
    type State = AsyncImageState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let key = FrameKey {
            area,
            protocol: self.encoder_type,
            compress: self.compress,
        };

        // Adopt the newest finished frame. A result whose key does not match
        // the request in flight belongs to an area the widget has already left
        // behind, and drawing it would squeeze it into the wrong rectangle.
        if let Some((result, result_key)) = self.worker.poll()
            && Some(result_key) == state.pending_key
        {
            match result {
                Ok(frame) => {
                    state.cached_frame = Some(frame);
                    state.cached_key = Some(result_key);
                    state.error = None;
                }
                Err(e) => {
                    state.cached_frame = None;
                    state.cached_key = None;
                    state.error = Some(e);
                }
            }
            state.pending_key = None;
            state.loading = false;
            state.dirty = true;
        }

        if state.cached_key != Some(key)
            && state.pending_key != Some(key)
            && !state.source.is_empty()
        {
            state.pending_key = Some(key);
            state.loading = true;
            self.worker
                .request(state.source.clone(), key, self.max_colors);
        }

        // Only paint what actually matches the current area; a stale frame is
        // left alone so the previous one is not stretched over the new area.
        let mut painted = false;
        if state.cached_key == Some(key)
            && let Some(ref frame) = state.cached_frame
        {
            painted = true;
            match frame {
                EncodedFrame::Pixels {
                    width,
                    height,
                    data,
                } => {
                    // Ratatui is immediate mode: the buffer is cleared between
                    // frames, so the cells have to be filled again every frame.
                    // The image is already encoded, this only writes the cells.
                    render_cells(self.encoder_type, *width, *height, data, area, buf);
                }
                EncodedFrame::Sequence(sequence) => {
                    // Graphics protocols draw outside the cell grid, so the area
                    // is reserved and the sequence is written only once.
                    reserve_area(area, buf);
                    if state.dirty {
                        write_sequence(sequence);
                        state.dirty = false;
                    }
                }
            }
        }

        if painted {
            return;
        }

        if state.pending_key.is_some() {
            let loading = Paragraph::new(Line::from(Span::styled(
                "Loading...",
                ratatui::style::Style::default().fg(Color::DarkGray),
            )));
            ratatui::widgets::Widget::render(loading, area, buf);
        } else if let Some(ref error) = state.error {
            let message = Paragraph::new(Line::from(Span::styled(
                error.clone(),
                ratatui::style::Style::default().fg(Color::Red),
            )));
            ratatui::widgets::Widget::render(message, area, buf);
        }
    }
}

// ---------------------------------------------------------------------------
// Video player
// ---------------------------------------------------------------------------

/// A ratatui video player: a worker thread demuxes and decodes the file,
/// paces the frames, and encodes the newest one for the chosen protocol; the
/// widget only paints what the worker has already produced.
#[cfg(feature = "video")]
pub mod video {
    use super::*;
    use crate::audio::{AUDIO_QUEUE_CAPACITY, AudioDecoder, AudioPlayer, AudioPlayerConfig};
    use crate::error::Error;
    use crate::player::{AudioStream, DemuxStep, FrameClock, Pacing, demux_step};
    use crate::video::VideoDecoder;
    use ffmpeg_next as ffmpeg;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// The widget. All playback state lives in [`VideoPlayerState`].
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
        /// Deflate kitty payloads (`o=z`). Only terminals that advertise it accept it.
        pub compress: bool,
        /// Open the audio device and play the track.
        pub audio: bool,
        /// Probe kitty shared-memory transfer (`t=s`) at startup.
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

    enum PlayerFrame {
        Frame {
            area: Rect,
            encoded: EncodedFrame,
        },
        Ended,
        Error(String),
        /// Non-fatal playback information, such as a missing audio device.
        Notice(String),
    }

    enum PlayerCommand {
        Pause(bool),
        SetArea(Rect),
        Stop,
    }

    /// The playback state: the worker, the latest frame, and the status flags.
    pub struct VideoPlayerState {
        protocol: ImageProtocol,
        commands: mpsc::Sender<PlayerCommand>,
        frames: mpsc::Receiver<PlayerFrame>,
        handle: Option<thread::JoinHandle<()>>,
        cached: Option<EncodedFrame>,
        cached_area: Option<Rect>,
        target_area: Option<Rect>,
        dirty: bool,
        paused: bool,
        ended: bool,
        error: Option<String>,
        notice: Option<String>,
    }

    impl VideoPlayerState {
        /// Open `path` and start decoding it.
        pub fn open(
            path: impl Into<PathBuf>,
            protocol: ImageProtocol,
        ) -> crate::error::Result<Self> {
            Self::open_with(
                path,
                VideoOptions {
                    protocol,
                    ..VideoOptions::default()
                },
            )
        }

        /// Open `path` with explicit protocol, audio and compression options.
        pub fn open_with(
            path: impl Into<PathBuf>,
            options: VideoOptions,
        ) -> crate::error::Result<Self> {
            let path = path.into();
            std::fs::metadata(&path)?;
            let (cols, rows) = terminal_size();
            let area = Rect::new(
                0,
                0,
                cols.min(u32::from(u16::MAX)) as u16,
                rows.min(u32::from(u16::MAX)) as u16,
            );
            let (command_tx, command_rx) = mpsc::channel();
            let (frame_tx, frame_rx) = mpsc::sync_channel(2);
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let handle = thread::spawn(move || {
                if let Err(error) =
                    run_video_worker(&path, options, area, &command_rx, &frame_tx, &ready_tx)
                {
                    let _ = ready_tx.try_send(Err(error.to_string()));
                    let _ = frame_tx.try_send(PlayerFrame::Error(error.to_string()));
                }
            });
            // The kitty shared-memory probe reads stdin, so startup waits for
            // the worker to finish it before the event loop takes over.
            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(Error::Args(error)),
                Err(_) => {
                    return Err(Error::Args(
                        "video worker stopped before it was ready".to_string(),
                    ));
                }
            }
            Ok(Self {
                protocol: options.protocol,
                commands: command_tx,
                frames: frame_rx,
                handle: Some(handle),
                cached: None,
                cached_area: None,
                target_area: None,
                dirty: false,
                paused: false,
                ended: false,
                error: None,
                notice: None,
            })
        }

        pub fn protocol(&self) -> ImageProtocol {
            self.protocol
        }

        pub fn is_paused(&self) -> bool {
            self.paused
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

        /// Pause or resume both the frame clock and the audio sink.
        pub fn toggle_pause(&mut self) {
            self.paused = !self.paused;
            let _ = self.commands.send(PlayerCommand::Pause(self.paused));
        }

        /// Stop the worker and wait for it to finish.
        pub fn stop(&mut self) {
            let _ = self.commands.send(PlayerCommand::Stop);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }

        fn poll(&mut self) {
            while let Ok(frame) = self.frames.try_recv() {
                match frame {
                    PlayerFrame::Frame { area, encoded } => {
                        self.cached = Some(encoded);
                        self.cached_area = Some(area);
                        self.dirty = true;
                        self.error = None;
                    }
                    PlayerFrame::Ended => self.ended = true,
                    PlayerFrame::Error(error) => {
                        self.error = Some(error);
                        self.ended = true;
                    }
                    PlayerFrame::Notice(notice) => self.notice = Some(notice),
                }
            }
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
                let _ = self.commands.send(PlayerCommand::SetArea(area));
            }

            if let Some(ref error) = self.error {
                let message = Paragraph::new(Line::from(Span::styled(
                    error.clone(),
                    ratatui::style::Style::default().fg(Color::Red),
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
                ratatui::style::Style::default().fg(Color::DarkGray),
            )));
            Widget::render(message, area, buf);
        }

        /// Write the current graphics-protocol frame after `Terminal::draw`
        /// has flushed the cell buffer. Cell protocols need no call.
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

    fn run_video_worker(
        path: &PathBuf,
        options: VideoOptions,
        mut area: Rect,
        commands: &mpsc::Receiver<PlayerCommand>,
        frames: &mpsc::SyncSender<PlayerFrame>,
        ready: &mpsc::SyncSender<std::result::Result<(), String>>,
    ) -> crate::error::Result<()> {
        ffmpeg::init()?;
        ffmpeg::log::set_level(ffmpeg::log::Level::Error);

        let mut input = ffmpeg::format::input(path)?;
        let stream = input
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or(Error::NoVideoStream)?;
        let stream_index = stream.index();
        let fps = {
            let rate = stream.avg_frame_rate();
            if rate.0 > 0 && rate.1 > 0 {
                rate.0 as f64 / rate.1 as f64
            } else {
                30.0
            }
        };
        let time_base = {
            let base = stream.time_base();
            if base.1 > 0 {
                base.0 as f64 / base.1 as f64
            } else {
                0.0
            }
        };
        let mut decoder = VideoDecoder::new(&stream)?;
        let (mut width, mut height) = image_size_for(options.protocol, area);
        decoder.set_scaling(width, height)?;

        let mut clock = FrameClock::new(time_base, 1.0 / fps, Instant::now());
        let mut encoder = match options.protocol {
            ImageProtocol::Kitty | ImageProtocol::Sixel => Some(Encoder::with_compression(
                options.protocol,
                options.max_colors,
                0,
                options.compress,
            )?),
            _ => None,
        };

        let running = Arc::new(AtomicBool::new(true));
        let mut audio_stream = None;
        let mut audio_player = None;
        if options.audio {
            match input
                .streams()
                .best(ffmpeg::media::Type::Audio)
                .map(|stream| (stream.index(), stream.parameters()))
            {
                Some((audio_index, params)) => {
                    let decoder = ffmpeg::codec::context::Context::from_parameters(params)
                        .ok()
                        .and_then(|context| context.decoder().audio().ok())
                        .and_then(AudioDecoder::new);
                    match decoder {
                        Some(decoder) => {
                            let (sender, receiver) = mpsc::sync_channel(AUDIO_QUEUE_CAPACITY);
                            match AudioPlayer::new(
                                AudioPlayerConfig {
                                    sample_rate: decoder.sample_rate(),
                                    channels: decoder.channels(),
                                },
                                receiver,
                                running.clone(),
                            ) {
                                Some(player) => {
                                    audio_stream = Some(AudioStream {
                                        sender,
                                        stream_index: audio_index,
                                        decoder,
                                    });
                                    audio_player = Some(player);
                                }
                                None => {
                                    let _ = frames.try_send(PlayerFrame::Notice(
                                        "audio device unavailable".to_string(),
                                    ));
                                }
                            }
                        }
                        None => {
                            let _ = frames.try_send(PlayerFrame::Notice(
                                "audio decoder unavailable".to_string(),
                            ));
                        }
                    }
                }
                None => {
                    let _ = frames.try_send(PlayerFrame::Notice("no audio track".to_string()));
                }
            }
        }

        // The probe reads the terminal's reply from stdin; the caller waits
        // for this before it starts the event loop.
        if options.shared_memory
            && options.protocol == ImageProtocol::Kitty
            && let Some(encoder) = encoder.as_mut()
        {
            let _ = encoder.probe_shared_memory(&mut std::io::stdout());
        }
        let _ = ready.send(Ok(()));

        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        let mut corrupt = 0u32;
        let mut paused = false;

        loop {
            while let Ok(command) = commands.try_recv() {
                match command {
                    PlayerCommand::Stop => {
                        running.store(false, Ordering::Release);
                        finish_audio(&mut audio_stream, &mut audio_player, true);
                        return Ok(());
                    }
                    PlayerCommand::Pause(pause) => {
                        if pause != paused {
                            paused = pause;
                            if pause {
                                clock.pause();
                            } else {
                                clock.resume();
                            }
                            if let Some(player) = &audio_player {
                                player.set_paused(pause);
                            }
                        }
                    }
                    PlayerCommand::SetArea(new_area) => {
                        if new_area.width > 0 && new_area.height > 0 && new_area != area {
                            area = new_area;
                            let (new_width, new_height) = image_size_for(options.protocol, area);
                            if (new_width, new_height) != (width, height) {
                                width = new_width;
                                height = new_height;
                                decoder.set_scaling(width, height)?;
                            }
                        }
                    }
                }
            }

            if !running.load(Ordering::Acquire) {
                break;
            }
            if paused {
                thread::sleep(Duration::from_millis(10));
                continue;
            }

            let mut packet = ffmpeg::packet::Packet::empty();
            match demux_step(packet.read(&mut input), &mut corrupt) {
                DemuxStep::Packet => {}
                DemuxStep::Eof => break,
                DemuxStep::Retry => continue,
                DemuxStep::Fatal => {
                    return Err(Error::Ffmpeg("cannot demux this stream".to_string()));
                }
            }

            if let Some(ref mut audio) = audio_stream
                && packet.stream() == audio.stream_index
            {
                audio.decoder.decode_packet(&packet, &audio.sender);
                continue;
            }
            if packet.stream() != stream_index {
                continue;
            }

            if decoder.process_packet(&packet, &mut rgb)?
                && let Pacing::Due = clock.pace(decoder.last_frame_pts())
            {
                let frame =
                    encode_frame(&mut encoder, options.protocol, width, height, &rgb, area)?;
                let _ = frames.try_send(PlayerFrame::Frame {
                    area,
                    encoded: frame,
                });
            }
        }

        while running.load(Ordering::Acquire) && decoder.flush(&mut rgb)? {
            if let Pacing::Due = clock.pace(decoder.last_frame_pts()) {
                let frame =
                    encode_frame(&mut encoder, options.protocol, width, height, &rgb, area)?;
                let _ = frames.try_send(PlayerFrame::Frame {
                    area,
                    encoded: frame,
                });
            }
        }

        let _ = frames.try_send(PlayerFrame::Ended);
        finish_audio(&mut audio_stream, &mut audio_player, false);
        Ok(())
    }

    fn encode_frame(
        encoder: &mut Option<Encoder>,
        protocol: ImageProtocol,
        width: u32,
        height: u32,
        rgb: &[u8],
        area: Rect,
    ) -> crate::error::Result<EncodedFrame> {
        match protocol {
            ImageProtocol::Kitty | ImageProtocol::Sixel => {
                let encoder = encoder
                    .as_mut()
                    .ok_or_else(|| Error::Args("missing video encoder".to_string()))?;
                Ok(EncodedFrame::Sequence(encoder.encode_to_string(
                    width as usize,
                    height as usize,
                    rgb,
                    area.x as u32,
                    area.y as u32,
                )))
            }
            _ => Ok(EncodedFrame::Pixels {
                width,
                height,
                data: rgb.to_vec(),
            }),
        }
    }

    fn finish_audio(
        audio_stream: &mut Option<AudioStream>,
        audio_player: &mut Option<AudioPlayer>,
        stop: bool,
    ) {
        if let Some(audio) = audio_stream {
            audio.decoder.flush(&audio.sender);
        }
        // Dropping the sender ends the audio thread's receive loop; finish
        // then lets the queued tail play, while stop cuts it immediately.
        audio_stream.take();
        if let Some(player) = audio_player {
            if stop {
                player.stop();
            } else {
                player.finish();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_pixels_frame_paints_the_area() {
            let (command_tx, _command_rx) = mpsc::channel();
            let (frame_tx, frame_rx) = mpsc::sync_channel(1);
            let mut state = VideoPlayerState {
                protocol: ImageProtocol::HalfBlock,
                commands: command_tx,
                frames: frame_rx,
                handle: None,
                cached: None,
                cached_area: None,
                target_area: None,
                dirty: false,
                paused: false,
                ended: false,
                error: None,
                notice: None,
            };
            let area = Rect::new(0, 0, 2, 2);
            let mut buf = Buffer::empty(area);
            // The first render records the area and asks the worker to resize.
            state.render(area, &mut buf);

            let data = vec![255u8; 2 * 4 * 3];
            frame_tx
                .send(PlayerFrame::Frame {
                    area,
                    encoded: EncodedFrame::Pixels {
                        width: 2,
                        height: 4,
                        data,
                    },
                })
                .unwrap();
            state.poll();
            state.render(area, &mut buf);

            assert_ne!(buf.cell((0, 0)).unwrap().bg, Color::Reset);
        }
    }
}

#[cfg(feature = "video")]
pub use video::{VideoOptions, VideoPlayer, VideoPlayerState};

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn gradient(w: u32, h: u32) -> image::DynamicImage {
        let mut buf = image::RgbImage::new(w, h);
        for (x, y, p) in buf.enumerate_pixels_mut() {
            *p = image::Rgb([(x * 255 / w.max(1)) as u8, (y * 255 / h.max(1)) as u8, 128]);
        }
        image::DynamicImage::ImageRgb8(buf)
    }

    /// Render the widget into a test backend and return the filled cells.
    fn render_at(
        protocol: ImageProtocol,
        cols: u16,
        rows: u16,
        area: Rect,
    ) -> Vec<(u16, u16, String)> {
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).unwrap();
        let img = Arc::new(gradient(64, 64));

        let mut state = AsyncImageState::new(img.clone());
        let mut worker = ImageWorker::new();

        // The worker encodes in the background, so the image only shows up
        // after a few frames.
        for _ in 0..200 {
            terminal
                .draw(|f| {
                    let widget = AsyncImageWidget::new(&mut worker, protocol, 255);
                    f.render_stateful_widget(widget, area, &mut state);
                })
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let buffer = terminal.backend().buffer().clone();
        let mut cells = Vec::new();
        for y in 0..rows {
            for x in 0..cols {
                let cell = buffer.cell((x, y)).unwrap();
                // The cell based protocols give every cell a background
                // colour, that is what tells them apart from empty cells.
                if cell.bg != Color::Reset {
                    cells.push((x, y, cell.symbol().to_string()));
                }
            }
        }
        cells
    }

    fn render(protocol: ImageProtocol, cols: u16, rows: u16) -> Vec<(u16, u16, String)> {
        render_at(protocol, cols, rows, Rect::new(0, 0, cols, rows))
    }

    fn key(area: Rect) -> FrameKey {
        FrameKey {
            area,
            protocol: ImageProtocol::HalfBlock,
            compress: false,
        }
    }

    fn draw(
        terminal: &mut Terminal<TestBackend>,
        worker: &mut ImageWorker,
        area: Rect,
        state: &mut AsyncImageState,
    ) {
        terminal
            .draw(|f| {
                let widget = AsyncImageWidget::new(worker, ImageProtocol::HalfBlock, 255);
                f.render_stateful_widget(widget, area, state);
            })
            .unwrap();
    }

    /// Number of cells the image has painted (the cell protocols always set a
    /// background colour).
    fn painted(terminal: &Terminal<TestBackend>) -> usize {
        let buffer = terminal.backend().buffer();
        let (w, h) = buffer.area().as_size().into();
        let mut n = 0;
        for y in 0..h {
            for x in 0..w {
                if buffer.cell((x, y)).unwrap().bg != Color::Reset {
                    n += 1;
                }
            }
        }
        n
    }

    /// A frame encoded for the previous area must not be stretched over the
    /// new one while the replacement is still being encoded.
    #[test]
    fn a_frame_encoded_for_the_old_area_is_not_painted() {
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        let mut state = AsyncImageState::new(Arc::new(gradient(64, 64)));
        let mut worker = ImageWorker::new();
        let small = Rect::new(0, 0, 10, 5);
        let large = Rect::new(0, 0, 20, 10);

        for _ in 0..400 {
            draw(&mut terminal, &mut worker, small, &mut state);
            if state.cached_key == Some(key(small)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(state.cached_key, Some(key(small)), "small frame arrived");
        assert_eq!(painted(&terminal), 50);

        // The first draw at the larger area only queues the new encode, so
        // nothing may be painted yet (drawing the 10x10 pixel frame into a
        // 20x10 cell area used to fill 50 of the 200 cells).
        draw(&mut terminal, &mut worker, large, &mut state);
        assert_eq!(painted(&terminal), 0, "stale frame was painted");

        for _ in 0..400 {
            draw(&mut terminal, &mut worker, large, &mut state);
            if painted(&terminal) == 200 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(state.cached_key, Some(key(large)));
        assert_eq!(painted(&terminal), 200, "new frame fills the whole area");
    }

    /// Requests queued while the area keeps changing must not all be encoded.
    #[test]
    fn obsolete_requests_are_dropped() {
        let mut worker = ImageWorker::new();
        let source = ImageSource::Image(Arc::new(gradient(64, 64)));
        let widths: Vec<u16> = (1..=32).map(|i| 8 + i).collect();

        for w in &widths {
            worker.request(
                source.clone(),
                FrameKey {
                    area: Rect::new(0, 0, *w, 4),
                    protocol: ImageProtocol::HalfBlock,
                    compress: false,
                },
                255,
            );
        }

        let newest = Rect::new(0, 0, *widths.last().unwrap(), 4);
        let mut results = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            while let Some((_, k)) = worker.poll() {
                results.push(k);
            }
            if results.last().map(|k| k.area) == Some(newest) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        assert_eq!(
            results.last().map(|k| k.area),
            Some(newest),
            "the newest request has to win"
        );
        assert!(
            results.len() < widths.len(),
            "obsolete requests were encoded one by one: {} results for {} requests",
            results.len(),
            widths.len()
        );
    }

    #[test]
    fn halfblock_fills_the_area_exactly() {
        let cells = render(ImageProtocol::HalfBlock, 20, 10);
        // one cell per column, two pixel rows per cell
        assert_eq!(cells.len(), 20 * 10);
        assert!(cells.iter().all(|(_, _, s)| s == "\u{2580}"));
    }

    #[test]
    fn ascii_fills_the_area_exactly() {
        let cells = render(ImageProtocol::Ascii, 20, 10);
        assert_eq!(cells.len(), 20 * 10);
    }

    #[test]
    fn braille_fills_the_area_exactly() {
        let cells = render(ImageProtocol::Braille, 20, 10);
        assert_eq!(cells.len(), 20 * 10);
        // a real braille pattern, not a solid block
        assert!(cells.iter().any(|(_, _, s)| s != "\u{28ff}"));
    }

    #[test]
    fn the_image_is_placed_at_the_area_origin() {
        // The area is offset inside the terminal, the image has to follow it
        // instead of being drawn from the top left corner.
        let area = Rect::new(3, 5, 12, 6);
        let cells = render_at(ImageProtocol::HalfBlock, 40, 20, area);
        assert_eq!(cells.len(), 12 * 6);
        for (x, y, _) in cells {
            assert!(x >= area.x && x < area.x + area.width);
            assert!(y >= area.y && y < area.y + area.height);
        }
    }

    #[test]
    fn the_image_stays_inside_the_area() {
        let cells = render(ImageProtocol::HalfBlock, 20, 10);
        for (x, y, _) in cells {
            assert!(x < 20 && y < 10);
        }
    }
}
