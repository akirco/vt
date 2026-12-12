//! ratatui widgets: terminal rendering for images and video.
//!
//! Cell-protocol drawing and size conversions shared by both live in this
//! module; images and video each have their own submodule.

use crate::encoders::Encoder;
use crate::protocol::ImageProtocol;
use crate::terminal::{cell_size, terminal_size};
use ratatui_core::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{StatefulWidget, Widget},
};
use ratatui_widgets::paragraph::Paragraph;
use std::io::Write;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

mod image;
#[cfg(feature = "video")]
mod video;

pub use image::{
    AsyncImageState, AsyncImageWidget, FrameKey, ImageSource, ImageState, ImageWidget, ImageWorker,
    StatefulImage, load_fitted_image, resize_to_rgb,
};
#[cfg(feature = "video")]
pub use video::{VideoOptions, VideoPlayer, VideoPlayerState};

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
