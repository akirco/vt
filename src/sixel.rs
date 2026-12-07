const DCS_FINALIZER: &str = "\x1b\\";

fn code_to_sixel(code: u8, repeat: u32, out: &mut String) {
    let c = (code + 63) as char;
    if repeat > 3 {
        out.push('!');
        itoa_writer(repeat, out);
        out.push(c);
    } else {
        for _ in 0..repeat {
            out.push(c);
        }
    }
}

#[inline(always)]
fn itoa_writer(mut n: u32, out: &mut String) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.push_str(std::str::from_utf8(&buf[i..]).unwrap());
}

fn introducer(background_select: u8) -> String {
    if background_select == 0 {
        String::from("\x1bP0;0;q")
    } else {
        format!("\x1bP0;{};q", background_select)
    }
}

/// Colour lookup table: 4 bits per channel = 4096 entries.
///
/// Each entry stores the nearest palette index for that cube of colour space.
/// Three bits was too coarse — it capped the effective precision at 32 levels
/// per channel, so `-c 255` measured the same as `-c 64` on a gradient
/// (33.8 dB either way). Four bits costs 8 KiB and one pass over
/// `4096 * palette.len()` on rebuild.
const LUT_BITS: u32 = 4;
const LUT_SIZE: usize = 1 << (LUT_BITS * 3);

struct ColorLut {
    table: [u16; LUT_SIZE],
    palette: Vec<(u8, u8, u8)>,
}

impl ColorLut {
    fn new() -> Self {
        Self {
            table: [0; LUT_SIZE],
            palette: Vec::new(),
        }
    }

    fn rebuild(&mut self, palette: &[(u8, u8, u8)]) {
        self.palette.clear();
        self.palette.extend_from_slice(palette);

        if palette.is_empty() {
            return;
        }

        let levels = 1u32 << LUT_BITS;
        let last = levels - 1;
        for r in 0..levels {
            // Probe points span 0..=255 inclusive. Centring them inside each
            // cell instead would never reach 255, so a frame dominated by
            // clipped highlights could not map to the brightest palette entry.
            let r_mid = (r * 255 + last / 2) / last;
            for g in 0..levels {
                let g_mid = (g * 255 + last / 2) / last;
                for b in 0..levels {
                    let b_mid = (b * 255 + last / 2) / last;
                    let key = ((r as usize) << (LUT_BITS * 2))
                        | ((g as usize) << LUT_BITS)
                        | (b as usize);
                    let mut best_dist = u32::MAX;
                    let mut best_idx = 0u16;
                    for (i, &(pr, pg, pb)) in palette.iter().enumerate() {
                        let dr = r_mid as i32 - pr as i32;
                        let dg = g_mid as i32 - pg as i32;
                        let db = b_mid as i32 - pb as i32;
                        let d = (dr * dr + dg * dg + db * db) as u32;
                        if d < best_dist {
                            best_dist = d;
                            best_idx = i as u16;
                        }
                    }
                    self.table[key] = best_idx;
                }
            }
        }
    }

    #[inline(always)]
    fn lookup(&self, r: u8, g: u8, b: u8) -> u16 {
        let shift = 8 - LUT_BITS;
        let key = (((r >> shift) as usize) << (LUT_BITS * 2))
            | (((g >> shift) as usize) << LUT_BITS)
            | ((b >> shift) as usize);
        self.table[key]
    }
}

/// Split `pixels` at the median of one channel, in place.
///
/// `select_nth_unstable_by_key` is a selection, not a sort: O(n), leaving the
/// median element in place with everything at or below it before and at or
/// above it after. That is exactly the split median cut wants, and it replaces
/// a full `sort_by_key` over a separate index array — the sort was 87% of the
/// frame time.
fn partition_at_median(pixels: &mut [u32], shift: u32) -> usize {
    let mid = pixels.len() / 2;
    if mid == 0 {
        return 0;
    }
    pixels.select_nth_unstable_by_key(mid, |value| (value >> shift) & 0xff);
    mid
}

/// Channel spans (max - min) of a run of packed RGB pixels.
fn channel_spans(pixels: &[u32]) -> (u8, u8, u8) {
    let (mut r_lo, mut r_hi) = (255u8, 0u8);
    let (mut g_lo, mut g_hi) = (255u8, 0u8);
    let (mut b_lo, mut b_hi) = (255u8, 0u8);
    for &value in pixels {
        let r = (value >> 16) as u8;
        let g = (value >> 8) as u8;
        let b = value as u8;
        r_lo = r_lo.min(r);
        r_hi = r_hi.max(r);
        g_lo = g_lo.min(g);
        g_hi = g_hi.max(g);
        b_lo = b_lo.min(b);
        b_hi = b_hi.max(b);
    }
    (r_hi - r_lo, g_hi - g_lo, b_hi - b_lo)
}

/// Median cut over packed RGB values, reordering `pixels` in place.
fn median_cut(pixels: &mut [u32], max_colors: usize) -> Vec<(u8, u8, u8)> {
    if pixels.is_empty() || max_colors == 0 {
        return Vec::new();
    }

    /// A half-open range of `pixels` that still has to become one colour.
    struct Box {
        start: usize,
        end: usize,
        spans: (u8, u8, u8),
    }

    let mut boxes = vec![Box {
        start: 0,
        end: pixels.len(),
        spans: channel_spans(pixels),
    }];

    while boxes.len() < max_colors {
        // Always split the box that still covers the most colour space.
        let Some(worst) = boxes
            .iter()
            .enumerate()
            .max_by_key(|(_, b)| b.spans.0.max(b.spans.1).max(b.spans.2))
            .map(|(i, _)| i)
        else {
            break;
        };
        if boxes[worst].spans == (0, 0, 0) {
            break;
        }

        let target = boxes.swap_remove(worst);
        let shift = if target.spans.0 >= target.spans.1 && target.spans.0 >= target.spans.2 {
            16
        } else if target.spans.1 >= target.spans.2 {
            8
        } else {
            0
        };

        let mid = target.start + partition_at_median(&mut pixels[target.start..target.end], shift);
        boxes.push(Box {
            start: target.start,
            end: mid,
            spans: channel_spans(&pixels[target.start..mid]),
        });
        boxes.push(Box {
            start: mid,
            end: target.end,
            spans: channel_spans(&pixels[mid..target.end]),
        });
    }

    boxes
        .iter()
        .map(|b| {
            let count = (b.end - b.start) as u32;
            let (mut r, mut g, mut bl) = (0u32, 0u32, 0u32);
            for &value in &pixels[b.start..b.end] {
                r += (value >> 16) & 0xff;
                g += (value >> 8) & 0xff;
                bl += value & 0xff;
            }
            ((r / count) as u8, (g / count) as u8, (bl / count) as u8)
        })
        .collect()
}

/// How many pixels feed the palette search.
///
/// Building the palette is the most expensive part of a quantized frame — it
/// walks the image once per median-cut level, about eight times for 255
/// colours — while the answer only needs to be statistically right: a palette
/// entry averages thousands of pixels either way. Every pixel is still mapped
/// through the finished palette, so this trades a little palette precision for
/// a large cut in the search cost.
const PALETTE_SAMPLE_BITS: u32 = 30;

/// Images below this many pixels are scanned in full.
///
/// Sampling exists to make large frames cheap, and a small image leaves too
/// few pixels to build a palette from: at 30 bits a 64-pixel thumbnail would
/// offer sixteen colours to choose from.
const PALETTE_SAMPLE_MIN: usize = 1 << 16;

/// Whether pixel `i` feeds the palette search.
///
/// A multiplicative Weyl sequence keeps an even, non-periodic share of the
/// raster. Taking `i % 4` instead would line up with stripes, checkerboards and
/// other content whose period divides four, and drop whole colours from the
/// palette.
#[inline(always)]
fn in_palette_sample(i: usize) -> bool {
    (i as u32).wrapping_mul(0x9e37_79b1) >> PALETTE_SAMPLE_BITS == 0
}

/// Pack the pixels that build the palette into `u32` colour keys.
fn pack_palette_source(data: &[u8], n: usize, stride: usize, out: &mut Vec<u32>) {
    let sample = n >= PALETTE_SAMPLE_MIN;
    out.clear();
    out.reserve(if sample {
        n >> (32 - PALETTE_SAMPLE_BITS)
    } else {
        n
    });
    for (i, px) in data.chunks_exact(stride).enumerate().take(n) {
        if sample && !in_palette_sample(i) {
            continue;
        }
        out.push(((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32);
    }
}

fn byte_stride(data: &[u8], n: usize) -> usize {
    let total = data.len();
    if total == n * 4 {
        return 4;
    }
    if total == n * 3 {
        return 3;
    }
    panic!(
        "data length {} does not match {} * 3 (RGB) or {} * 4 (RGBA)",
        total, n, n
    );
}

fn write_palette_defs(palette: &[(u8, u8, u8)], out: &mut String) {
    for (i, &(r, g, b)) in palette.iter().enumerate() {
        let rp = ((r as u32 * 100 + 127) / 255) as u8;
        let gp = ((g as u32 * 100 + 127) / 255) as u8;
        let bp = ((b as u32 * 100 + 127) / 255) as u8;
        out.push('#');
        itoa_writer(i as u32, out);
        out.push_str(";2;");
        itoa_writer(rp as u32, out);
        out.push(';');
        itoa_writer(gp as u32, out);
        out.push(';');
        itoa_writer(bp as u32, out);
    }
}

/// Buffers one thread needs while writing bands.
///
/// Bands are independent of each other, so splitting the frame between threads
/// only needs the scratch state kept apart — the palette index buffer is read
/// shared.
#[derive(Default)]
struct BandScratch {
    color_data: Vec<String>,
    used_colors: Vec<u16>,
    slot_map: Vec<i16>,
    last_code: Vec<u8>,
    run_start: Vec<u32>,
}

impl BandScratch {
    fn resize(&mut self, n_colors: usize) {
        self.slot_map.resize(n_colors + 1, -1);
        self.last_code.resize(n_colors + 1, 0);
        self.run_start.resize(n_colors + 1, 0);
    }
}

/// Build the sixel data for one 6-row band.
///
/// Only the colours actually present in a column are touched, so a band costs
/// `width * band_h` instead of `width * n_colors`: the previous version
/// re-zeroed and re-checked all 255 palette entries for every column, which
/// was most of what was left of the frame time once the quantizer was fixed.
fn emit_band_sixels(
    indices: &[u16],
    width: usize,
    band: usize,
    band_h: usize,
    n_colors: usize,
    out: &mut String,
    scratch: &mut BandScratch,
) {
    let BandScratch {
        color_data,
        used_colors,
        slot_map,
        last_code,
        run_start,
    } = scratch;

    debug_assert!(band_h <= 6, "a sixel band is at most six rows tall");

    // Empty the per-colour buffers instead of dropping them: a photo needs one
    // string per colour per band, which would otherwise be tens of thousands
    // of allocations for a single frame.
    for data in color_data.iter_mut() {
        data.clear();
    }
    used_colors.clear();
    slot_map.iter_mut().for_each(|s| *s = -1);
    last_code.iter_mut().for_each(|s| *s = 0);
    run_start.iter_mut().for_each(|s| *s = 0);

    // Colours lit in the previous and in the current column. A band is at most
    // six rows tall, so neither list can hold more than six entries.
    let mut previous = [0u16; 6];
    let mut previous_len = 0;
    let mut current = [0u16; 6];
    let mut current_bits = [0u8; 6];

    // Which entry of `current` already holds a palette index, packed as
    // `column << 3 | entry`. One array rather than a stamp plus a slot keeps
    // the per-pixel lookup to a single load: this loop is latency bound, not
    // bandwidth bound, and an index that still holds `u32::MAX` cannot be
    // mistaken for the current column because a real column is far smaller.
    let mut column = [u32::MAX; 256];

    for x in 0..width {
        let mut current_len = 0;
        for y in 0..band_h {
            let index = indices[(band + y) * width + x] as usize + 1;
            if index > n_colors {
                continue;
            }
            let entry = column[index];
            let slot = if entry >> 3 == x as u32 {
                (entry & 7) as usize
            } else {
                let slot = current_len;
                column[index] = ((x as u32) << 3) | slot as u32;
                current[slot] = index as u16;
                current_bits[slot] = 0;
                current_len += 1;
                slot
            };
            current_bits[slot] |= 1 << y;
        }

        for k in 0..current_len {
            let index = current[k] as usize;
            let slot = if slot_map[index] < 0 {
                let slot = used_colors.len();
                slot_map[index] = slot as i16;
                if slot == color_data.len() {
                    color_data.push(String::new());
                }
                used_colors.push(current[k]);
                slot
            } else {
                slot_map[index] as usize
            };

            let bits = current_bits[k];
            if bits != last_code[slot] {
                // Close the run that was open before this column. A colour
                // first seen part way across the band opens with a blank run
                // so the terminal's x position stays aligned.
                if x as u32 > run_start[slot] {
                    let run = x as u32 - run_start[slot];
                    code_to_sixel(last_code[slot], run, &mut color_data[slot]);
                }
                last_code[slot] = bits;
                run_start[slot] = x as u32;
            }
        }

        // A colour that lit a pixel in the previous column but none in this one
        // ends its run here; anything after that is a blank run.
        for &index in previous.iter().take(previous_len) {
            if current[..current_len].contains(&index) {
                continue;
            }
            let slot = slot_map[index as usize] as usize;
            if last_code[slot] != 0 {
                let run = x as u32 - run_start[slot];
                code_to_sixel(last_code[slot], run, &mut color_data[slot]);
                last_code[slot] = 0;
                run_start[slot] = x as u32;
            }
        }

        previous[..current_len].copy_from_slice(&current[..current_len]);
        previous_len = current_len;
    }

    for slot in 0..used_colors.len() {
        if last_code[slot] != 0 {
            let run = width as u32 - run_start[slot];
            code_to_sixel(last_code[slot], run, &mut color_data[slot]);
        }
    }

    for slot in 0..used_colors.len() {
        let data = &color_data[slot];
        if data.is_empty() {
            continue;
        }
        out.push('#');
        itoa_writer(used_colors[slot] as u32 - 1, out);
        out.push_str(data);
        out.push('$');
    }
}

/// Open addressed cache of the colours seen so far.
///
/// Sized for the largest palette `-c` accepts, so a frame that needs
/// quantizing overflows it immediately instead of growing a `HashMap` to the
/// number of distinct colours in a photo.
const COLOR_CACHE_SIZE: usize = 512;

struct ColorCache {
    keys: [u32; COLOR_CACHE_SIZE],
    indices: [u16; COLOR_CACHE_SIZE],
}

impl ColorCache {
    fn new() -> Self {
        Self {
            keys: [u32::MAX; COLOR_CACHE_SIZE],
            indices: [0; COLOR_CACHE_SIZE],
        }
    }

    fn reset(&mut self) {
        self.keys.fill(u32::MAX);
    }

    #[inline(always)]
    fn slot(key: u32) -> usize {
        // Multiplicative hash over the packed RGB value.
        ((key.wrapping_mul(0x9e37_79b1) >> 20) as usize) & (COLOR_CACHE_SIZE - 1)
    }

    #[inline(always)]
    fn probe(&self, key: u32) -> Option<u16> {
        let mut i = Self::slot(key);
        loop {
            let stored = self.keys[i];
            if stored == key {
                return Some(self.indices[i]);
            }
            if stored == u32::MAX {
                return None;
            }
            i = (i + 1) & (COLOR_CACHE_SIZE - 1);
        }
    }

    fn insert(&mut self, key: u32, index: u16) {
        let mut i = Self::slot(key);
        while self.keys[i] != u32::MAX && self.keys[i] != key {
            i = (i + 1) & (COLOR_CACHE_SIZE - 1);
        }
        self.keys[i] = key;
        self.indices[i] = index;
    }
}

pub struct SixelEncoder {
    max_colors: u8,
    background_select: u8,
    color_lut: ColorLut,
    // Reusable buffers across frames
    palette: Vec<(u8, u8, u8)>,
    indices: Vec<u16>,
    out: String,
    scratches: Vec<BandScratch>,
    cached_palette_len: usize,
    packed: Vec<u32>,
    color_cache: ColorCache,
}

/// How many rows or bands a worker needs before splitting the work pays off.
///
/// Thread start-up is cheap but not free, and a small frame would spend more
/// time coordinating than encoding.
const MIN_ITEMS_PER_WORKER: usize = 4;

/// How many threads to use for `items` pieces of work.
fn worker_count(items: usize) -> usize {
    // Asked once and remembered: on Linux this reads the cgroup files, which
    // costs milliseconds in a container — far too much to pay per frame.
    static AVAILABLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let available =
        *AVAILABLE.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    (items / MIN_ITEMS_PER_WORKER).clamp(1, available)
}

impl SixelEncoder {
    pub fn new(max_colors: u8) -> Self {
        Self {
            max_colors,
            background_select: 0,
            color_lut: ColorLut::new(),
            palette: Vec::new(),
            indices: Vec::new(),
            out: String::new(),
            scratches: vec![BandScratch::default()],
            cached_palette_len: 0,
            packed: Vec::new(),
            color_cache: ColorCache::new(),
        }
    }

    pub fn with_background_select(max_colors: u8, background_select: u8) -> Self {
        Self {
            max_colors,
            background_select,
            color_lut: ColorLut::new(),
            palette: Vec::new(),
            indices: Vec::new(),
            out: String::new(),
            scratches: vec![BandScratch::default()],
            cached_palette_len: 0,
            packed: Vec::new(),
            color_cache: ColorCache::new(),
        }
    }

    pub fn encode_frame(&mut self, width: usize, height: usize, data: &[u8]) -> String {
        if width == 0 || height == 0 || data.is_empty() {
            return String::new();
        }

        let n = width * height;
        let max_colors = self.max_colors as usize;
        let stride = byte_stride(data, n);

        // Collect the exact palette while it still fits in `max_colors`. The
        // table is fixed size and gives up as soon as the image turns out to
        // have more colours than that, so a photo costs a few hundred probes
        // instead of hashing all of its pixels.
        self.palette.clear();
        self.indices.resize(n, 0);
        self.color_cache.reset();
        let mut exact = true;
        for i in 0..n {
            let pi = i * stride;
            let key =
                ((data[pi] as u32) << 16) | ((data[pi + 1] as u32) << 8) | data[pi + 2] as u32;
            match self.color_cache.probe(key) {
                Some(index) => self.indices[i] = index,
                None => {
                    if self.palette.len() >= max_colors {
                        exact = false;
                        break;
                    }
                    let index = self.palette.len() as u16;
                    self.palette
                        .push(((key >> 16) as u8, (key >> 8) as u8, key as u8));
                    self.color_cache.insert(key, index);
                    self.indices[i] = index;
                }
            }
        }

        if !exact {
            pack_palette_source(data, n, stride, &mut self.packed);
            let palette = median_cut(&mut self.packed, max_colors);
            self.palette = palette;
            self.color_lut.rebuild(&self.palette);
            self.lookup_rows(width, height, stride, data);
        } else if self.palette.len() != self.cached_palette_len {
            self.color_lut.rebuild(&self.palette);
            self.cached_palette_len = self.palette.len();
        }

        let n_colors = self.palette.len();

        // encode sixel output
        self.out.clear();
        let capacity = width * height * 2 + 256;
        self.out
            .reserve(capacity.saturating_sub(self.out.capacity()));

        self.out.push_str(&introducer(self.background_select));
        self.out.push('"');
        itoa_writer(1, &mut self.out);
        self.out.push(';');
        itoa_writer(1, &mut self.out);
        self.out.push(';');
        itoa_writer(width as u32, &mut self.out);
        self.out.push(';');
        itoa_writer(height as u32, &mut self.out);
        write_palette_defs(&self.palette, &mut self.out);

        self.write_bands(width, height, n_colors);

        self.out.push_str(DCS_FINALIZER);
        std::mem::take(&mut self.out)
    }

    /// Map every pixel through the palette lookup table.
    ///
    /// Each worker owns a run of whole rows, so the split needs no locking and
    /// the result does not depend on the number of workers.
    fn lookup_rows(&mut self, width: usize, height: usize, stride: usize, data: &[u8]) {
        let workers = worker_count(height);
        let rows = height.div_ceil(workers);
        let lut = &self.color_lut;
        let indices = &mut self.indices;

        if workers == 1 {
            for (index, px) in indices.iter_mut().zip(data.chunks_exact(stride)) {
                *index = lut.lookup(px[0], px[1], px[2]);
            }
            return;
        }

        std::thread::scope(|scope| {
            for (index_rows, pixel_rows) in indices
                .chunks_mut(rows * width)
                .zip(data.chunks(rows * stride * width))
            {
                scope.spawn(move || {
                    for (index, px) in index_rows.iter_mut().zip(pixel_rows.chunks_exact(stride)) {
                        *index = lut.lookup(px[0], px[1], px[2]);
                    }
                });
            }
        });
    }

    /// Write the sixel bands, splitting them between workers when there are
    /// enough to be worth it.
    ///
    /// Bands are self-contained — each one defines the colours it uses before
    /// painting them — so they can be written in any order and concatenated.
    fn write_bands(&mut self, width: usize, height: usize, n_colors: usize) {
        let bands = height.div_ceil(6);
        let workers = worker_count(bands);
        while self.scratches.len() < workers {
            self.scratches.push(BandScratch::default());
        }
        for scratch in &mut self.scratches {
            scratch.resize(n_colors);
        }

        let indices = &self.indices;
        let scratches = &mut self.scratches[..workers];

        if workers == 1 {
            let scratch = &mut scratches[0];
            for band_index in 0..bands {
                if band_index > 0 {
                    self.out.push_str("-\n");
                }
                let band = band_index * 6;
                emit_band_sixels(
                    indices,
                    width,
                    band,
                    (height - band).min(6),
                    n_colors,
                    &mut self.out,
                    scratch,
                );
            }
            return;
        }

        let per_worker = bands.div_ceil(workers);
        let pieces: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = scratches
                .iter_mut()
                .enumerate()
                .map(|(worker, scratch)| {
                    let first = worker * per_worker;
                    let last = ((worker + 1) * per_worker).min(bands);
                    scope.spawn(move || {
                        let mut piece = String::new();
                        for band_index in first..last {
                            if band_index > first {
                                piece.push_str("-\n");
                            }
                            let band = band_index * 6;
                            emit_band_sixels(
                                indices,
                                width,
                                band,
                                (height - band).min(6),
                                n_colors,
                                &mut piece,
                                scratch,
                            );
                        }
                        piece
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("band worker panicked"))
                .collect()
        });

        // A worker with no bands contributes nothing, so skip empty pieces
        // rather than emitting a separator for them.
        let mut first = true;
        for piece in &pieces {
            if piece.is_empty() {
                continue;
            }
            if !first {
                self.out.push_str("-\n");
            }
            first = false;
            self.out.push_str(piece);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(pixels: &[(u8, u8, u8)]) -> Vec<u32> {
        pixels
            .iter()
            .map(|&(r, g, b)| ((r as u32) << 16) | ((g as u32) << 8) | b as u32)
            .collect()
    }

    #[test]
    fn median_cut_never_exceeds_the_colour_budget() {
        let mut pixels = pack(&[(10, 20, 30), (200, 10, 10), (0, 0, 0), (255, 255, 255)]);
        assert_eq!(median_cut(&mut pixels, 2).len(), 2);
        let mut pixels = pack(&[(10, 20, 30), (200, 10, 10), (0, 0, 0), (255, 255, 255)]);
        assert_eq!(median_cut(&mut pixels, 8).len(), 4);
    }

    #[test]
    fn median_cut_keeps_every_colour_inside_the_input_range() {
        let source: Vec<(u8, u8, u8)> = (0..64)
            .map(|i| (100 + i as u8, 50, 200 - i as u8))
            .collect();
        let mut pixels = pack(&source);
        let palette = median_cut(&mut pixels, 8);
        assert!(!palette.is_empty());
        for (r, g, b) in palette {
            assert!((100..164).contains(&r), "r={r}");
            assert_eq!(g, 50);
            assert!((136..201).contains(&b), "b={b}");
        }
    }

    #[test]
    fn a_single_colour_needs_a_single_entry() {
        let mut pixels = vec![0x00_11_22u32; 100];
        assert_eq!(median_cut(&mut pixels, 16), vec![(0, 17, 34)]);
    }

    #[test]
    fn partition_splits_a_slice_in_half() {
        let mut pixels: Vec<u32> = (0..100u32).map(|v| v << 16).collect();
        pixels.reverse();
        let boundary = partition_at_median(&mut pixels, 16);
        assert_eq!(boundary, 50);
        assert!(pixels[..boundary].iter().all(|v| (v >> 16) <= 49));
        assert!(pixels[boundary..].iter().all(|v| (v >> 16) >= 50));
    }

    #[test]
    fn the_colour_cache_remembers_what_it_stored() {
        let mut cache = ColorCache::new();
        cache.reset();
        assert_eq!(cache.probe(0x12_34_56), None);
        cache.insert(0x12_34_56, 7);
        assert_eq!(cache.probe(0x12_34_56), Some(7));
        assert_eq!(cache.probe(0x65_43_21), None);
    }

    #[test]
    fn the_colour_cache_holds_a_full_palette() {
        // Linear probing has to keep working up to the largest `-c` accepts.
        let mut cache = ColorCache::new();
        cache.reset();
        for i in 0..255u32 {
            cache.insert(i, i as u16);
        }
        for i in 0..255u32 {
            assert_eq!(cache.probe(i), Some(i as u16), "lost colour {i}");
        }
    }

    #[test]
    fn an_image_with_few_colours_is_reproduced_exactly() {
        // Two colours must not go through the palette search at all.
        let (w, h) = (16, 12);
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                if (x + y) % 2 == 0 {
                    data.extend_from_slice(&[0x10, 0x20, 0x30]);
                } else {
                    data.extend_from_slice(&[0xf0, 0xe0, 0xd0]);
                }
            }
        }
        let mut encoder = SixelEncoder::new(255);
        let out = encoder.encode_frame(w, h, &data);
        assert_eq!(encoder.palette.len(), 2);
        assert!(out.contains("#0;2;"), "{out}");
        assert!(out.contains("#1;2;"), "{out}");
    }

    #[test]
    fn rgba_input_is_accepted() {
        let (w, h) = (8, 8);
        let mut data = Vec::with_capacity(w * h * 4);
        for i in 0..w * h {
            data.extend_from_slice(&[(i * 7) as u8, 0x40, 0x80, 0xff]);
        }
        let mut encoder = SixelEncoder::new(16);
        let out = encoder.encode_frame(w, h, &data);
        assert!(out.starts_with("\x1bP0;0;q"), "{out}");
        assert!(out.ends_with("\x1b\\"), "{out}");
    }

    /// Minimal sixel reader, used to check what the encoder actually drew.
    ///
    /// Returns `width`, `height` and one palette index per pixel, `-1` meaning
    /// "never painted".
    fn decode(stream: &str) -> (usize, usize, Vec<i16>) {
        let bytes = stream.as_bytes();
        let mut i = stream.find('"').expect("raster attributes") + 1;
        let number = |i: &mut usize| -> usize {
            let start = *i;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
            }
            std::str::from_utf8(&bytes[start..*i])
                .unwrap()
                .parse()
                .unwrap()
        };

        let _pan = number(&mut i);
        i += 1;
        let _pad = number(&mut i);
        i += 1;
        let width = number(&mut i);
        i += 1;
        let height = number(&mut i);

        fn plot(
            pixels: &mut [i16],
            (width, height): (usize, usize),
            (x, band): (usize, usize),
            bits: u8,
            current: i16,
        ) {
            if x >= width {
                return;
            }
            for row in 0..6 {
                let y = band * 6 + row;
                if bits >> row & 1 == 1 && y < height {
                    pixels[y * width + x] = current;
                }
            }
        }

        let shape = (width, height);
        let mut pixels = vec![-1i16; width * height];
        let mut current = 0i16;
        let mut x = 0usize;
        let mut band = 0usize;

        while i < bytes.len() {
            match bytes[i] {
                b'#' => {
                    i += 1;
                    current = number(&mut i) as i16;
                    if i < bytes.len() && bytes[i] == b';' {
                        // A palette definition: `;2;r;g;b` paints nothing.
                        while i < bytes.len() && !matches!(bytes[i], b'#' | b'$' | b'-' | b'!') {
                            i += 1;
                        }
                    }
                }
                b'$' => {
                    x = 0;
                    i += 1;
                }
                b'-' => {
                    band += 1;
                    x = 0;
                    i += 1;
                }
                b'\n' | b'\r' => i += 1,
                b'!' => {
                    i += 1;
                    let count = number(&mut i);
                    let bits = bytes[i].wrapping_sub(63);
                    i += 1;
                    for _ in 0..count {
                        plot(&mut pixels, shape, (x, band), bits, current);
                        x += 1;
                    }
                }
                0x1b => break,
                c => {
                    plot(&mut pixels, shape, (x, band), c.wrapping_sub(63), current);
                    x += 1;
                    i += 1;
                }
            }
        }
        (width, height, pixels)
    }

    #[test]
    fn every_pixel_survives_a_round_trip() {
        // Values whose 0..100 palette encoding is lossless, so a decoded pixel
        // must match the source byte for byte.
        const LEVELS: [u8; 6] = [0, 51, 102, 153, 204, 255];
        let colour = |i: usize| {
            let n = LEVELS.len();
            (
                LEVELS[i % n],
                LEVELS[(i / n) % n],
                LEVELS[(i / (n * n)) % n],
            )
        };

        for (w, h) in [(1, 1), (1, 7), (5, 6), (7, 13), (33, 23)] {
            for colours in [1usize, 3, 6, 36, 255] {
                let mut data = Vec::with_capacity(w * h * 3);
                let mut expected = Vec::with_capacity(w * h);
                for y in 0..h {
                    for x in 0..w {
                        // A pattern that repeats horizontally and vertically, so
                        // runs of every length from 1 upwards appear.
                        let i = (x / 3 + y * 5) % colours;
                        let (r, g, b) = colour(i);
                        data.extend_from_slice(&[r, g, b]);
                        expected.push(i as u8);
                    }
                }

                let mut encoder = SixelEncoder::new(255);
                let out = encoder.encode_frame(w, h, &data);
                let (dw, dh, pixels) = decode(&out);
                assert_eq!((dw, dh), (w, h), "{w}x{h} colours={colours}");
                // Palette entries are written in first-appearance order, which
                // is not the order the pattern uses, so compare colours not
                // indices.
                let palette = encoder.palette.clone();
                let decoded: Vec<(u8, u8, u8)> = pixels
                    .iter()
                    .map(|&index| {
                        assert!(
                            index >= 0,
                            "pixel never painted at {w}x{h} colours={colours}"
                        );
                        palette[index as usize]
                    })
                    .collect();
                let source: Vec<(u8, u8, u8)> =
                    expected.iter().map(|&i| colour(i as usize)).collect();
                assert_eq!(decoded, source, "{w}x{h} colours={colours}");
            }
        }
    }
}
