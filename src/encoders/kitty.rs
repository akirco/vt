use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::borrow::Cow;
use std::ffi::CString;
use std::io::{self, Write};
use std::ptr;
use std::time::{Duration, Instant};

/// Base64 characters in one kitty chunk.
///
/// The protocol asks for at most 4096 bytes of base64 per escape code, with
/// every chunk but the last a multiple of 4 characters.
const CHUNK_CHARS: usize = 4096;
/// Raw bytes that encode into exactly one chunk of base64 characters.
const CHUNK_BYTES: usize = CHUNK_CHARS / 4 * 3;

/// Image id every frame is sent under.
///
/// Re-using one id makes the terminal replace the previous image instead of
/// allocating a fresh one per frame, which otherwise grows the terminal's
/// image store for as long as the video runs.
const IMAGE_ID: u32 = 1;
/// Placement id paired with [`IMAGE_ID`], so a new frame takes the place of
/// the old one rather than stacking on top of it.
const PLACEMENT_ID: u32 = 1;
/// Id for the capability probe, kept well away from [`IMAGE_ID`].
const PROBE_ID: u32 = 31_337;
/// Segments this many frames old are unlinked even if the terminal never did.
const STALE_AFTER: u64 = 8;
/// How long the terminal gets to answer the shared memory probe.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// How the pixels of a frame reach the terminal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transfer {
    /// Base64 inside the escape codes (`t=d`, the protocol default).
    Inline,
    /// Pixels go into a POSIX shared memory object and only its name is sent
    /// (`t=s`). Costs the same handful of bytes per frame no matter how large
    /// the image is.
    SharedMemory { pid: u32, seq: u64 },
}

pub struct KittyEncoder {
    transfer: Transfer,
    compress: bool,
    b64_buffer: Vec<u8>,
    /// Scratch for the base64 of a shared memory object name.
    name_buffer: Vec<u8>,
}

impl Default for KittyEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyEncoder {
    pub fn new() -> Self {
        Self {
            transfer: Transfer::Inline,
            compress: false,
            b64_buffer: vec![0; CHUNK_CHARS],
            name_buffer: Vec::new(),
        }
    }

    /// Deflate the payload before sending it (`o=z`).
    ///
    /// Only terminals that advertise the capability accept this, so it has to
    /// be requested explicitly. Shared memory transfers carry raw pixels, so
    /// compression does not apply to them.
    pub fn with_compression(compress: bool) -> Self {
        let mut encoder = Self::new();
        encoder.compress = compress;
        encoder
    }

    /// Whether frames are currently going out over shared memory.
    pub fn uses_shared_memory(&self) -> bool {
        matches!(self.transfer, Transfer::SharedMemory { .. })
    }

    /// Ask the terminal whether it accepts shared memory transfers (`t=s`).
    ///
    /// The answer comes back on stdin, so this only works when stdin is a
    /// terminal that is not itself carrying the media. Returns whether shared
    /// memory transfers are now enabled; on failure the encoder keeps using
    /// base64, which every kitty build understands.
    pub fn probe_shared_memory<W: Write + ?Sized>(&mut self, writer: &mut W) -> bool {
        if self.uses_shared_memory() {
            return true;
        }
        // Reading stdin while it carries the video would corrupt the stream, so
        // the guard refuses to touch anything that is not a terminal.
        let Some(_raw) = RawStdin::acquire() else {
            return false;
        };

        let name = format!("/vt_probe_{}", std::process::id());
        let Ok(c_name) = CString::new(name.as_str()) else {
            return false;
        };
        if !write_shared_memory(&c_name, &[0u8; 3]) {
            return false;
        }

        let encoded = match self.encode_name(name.as_bytes()) {
            Ok(len) => len,
            Err(()) => {
                unsafe { libc::shm_unlink(c_name.as_ptr()) };
                return false;
            }
        };

        // The trailing device-attributes request tells us the terminal is
        // alive and finished answering, so an unsupporting terminal costs one
        // round trip instead of the full timeout.
        let sent = writer
            .write_all(b"\x1b_Gi=31337,a=q,t=s,f=24,s=1,v=1;")
            .and_then(|()| writer.write_all(&self.name_buffer[..encoded]))
            .and_then(|()| writer.write_all(b"\x1b\\\x1b[c"))
            .and_then(|()| writer.flush())
            .is_ok();

        let supported = sent && wait_for_probe_reply(libc::STDIN_FILENO);

        unsafe { libc::shm_unlink(c_name.as_ptr()) };
        if supported {
            self.transfer = Transfer::SharedMemory {
                pid: std::process::id(),
                seq: 0,
            };
        }
        supported
    }

    pub fn encode_frame<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        width: usize,
        height: usize,
        rgb_data: &[u8],
        x_off: u32,
        y_off: u32,
    ) -> io::Result<()> {
        if width == 0 || height == 0 || rgb_data.is_empty() {
            return Ok(());
        }

        let segment = match &mut self.transfer {
            Transfer::SharedMemory { pid, seq } => {
                *seq += 1;
                Some((*pid, *seq))
            }
            Transfer::Inline => None,
        };

        match segment {
            Some((pid, seq)) => {
                self.encode_shared_memory(writer, width, height, rgb_data, x_off, y_off, pid, seq)
            }
            None => self.encode_inline(writer, width, height, rgb_data, x_off, y_off),
        }
    }

    /// Base64 of `name` into `self.name_buffer`, returning the used length.
    fn encode_name(&mut self, name: &[u8]) -> Result<usize, ()> {
        let needed = name.len().div_ceil(3) * 4;
        if self.name_buffer.len() < needed {
            self.name_buffer.resize(needed, 0);
        }
        BASE64
            .encode_slice(name, &mut self.name_buffer)
            .map_err(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_shared_memory<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        width: usize,
        height: usize,
        rgb_data: &[u8],
        x_off: u32,
        y_off: u32,
        pid: u32,
        seq: u64,
    ) -> io::Result<()> {
        let name = format!("/vt_{pid}_{seq}");
        let Ok(c_name) = CString::new(name.as_str()) else {
            return self.encode_inline(writer, width, height, rgb_data, x_off, y_off);
        };

        if !write_shared_memory(&c_name, rgb_data) {
            // No usable /dev/shm (container, noexec mount, exhausted space):
            // give up on the transport for the rest of the run rather than
            // paying a failing open() on every frame.
            self.transfer = Transfer::Inline;
            return self.encode_inline(writer, width, height, rgb_data, x_off, y_off);
        }

        let encoded = match self.encode_name(name.as_bytes()) {
            Ok(len) => len,
            Err(()) => {
                unsafe { libc::shm_unlink(c_name.as_ptr()) };
                return self.encode_inline(writer, width, height, rgb_data, x_off, y_off);
            }
        };

        write!(
            writer,
            "\x1b[{};{}H\x1b_Ga=T,t=s,f=24,s={},v={},i={},p={},C=1,q=2;",
            y_off + 1,
            x_off + 1,
            width,
            height,
            IMAGE_ID,
            PLACEMENT_ID
        )?;
        writer.write_all(&self.name_buffer[..encoded])?;
        writer.write_all(b"\x1b\\")?;

        // The terminal unlinks a segment after reading it, but a frame that
        // never reached the screen (resize, abort) would be left behind.
        if seq > STALE_AFTER
            && let Ok(stale) = CString::new(format!("/vt_{pid}_{}", seq - STALE_AFTER))
        {
            unsafe { libc::shm_unlink(stale.as_ptr()) };
        }

        Ok(())
    }

    fn encode_inline<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        width: usize,
        height: usize,
        rgb_data: &[u8],
        x_off: u32,
        y_off: u32,
    ) -> io::Result<()> {
        write!(writer, "\x1b[{};{}H", y_off + 1, x_off + 1)?;

        let payload: Cow<[u8]> = if self.compress {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(rgb_data)?;
            Cow::Owned(encoder.finish()?)
        } else {
            Cow::Borrowed(rgb_data)
        };
        let compression = if self.compress { "o=z," } else { "" };

        let chunks = payload.chunks(CHUNK_BYTES);
        let num_chunks = chunks.len();

        for (i, chunk) in chunks.enumerate() {
            let m = if i == num_chunks - 1 { 0 } else { 1 };
            if i == 0 {
                write!(
                    writer,
                    "\x1b_Ga=T,f=24,{compression}s={},v={},i={},p={},C=1,q=2,m={};",
                    width, height, IMAGE_ID, PLACEMENT_ID, m
                )?;
            } else {
                write!(writer, "\x1b_Gm={};", m)?;
            }
            let len = BASE64
                .encode_slice(chunk, &mut self.b64_buffer)
                .expect("buffer is exactly sized for one chunk");
            writer.write_all(&self.b64_buffer[..len])?;
            writer.write_all(b"\x1b\\")?;
        }

        Ok(())
    }
}

impl Drop for KittyEncoder {
    fn drop(&mut self) {
        let Transfer::SharedMemory { pid, .. } = self.transfer else {
            return;
        };
        let prefix = format!("vt_{pid}_");
        let Ok(entries) = std::fs::read_dir("/dev/shm") else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(&prefix) {
                continue;
            }
            if let Ok(c_name) = CString::new(format!("/{name}")) {
                unsafe { libc::shm_unlink(c_name.as_ptr()) };
            }
        }
    }
}

/// Create a POSIX shared memory object holding `data`.
///
/// The mapping is unmapped and the descriptor closed straight away; the object
/// itself stays alive under its name until the terminal reads and unlinks it.
fn write_shared_memory(c_name: &CString, data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    unsafe {
        let fd = libc::shm_open(
            c_name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o600,
        );
        if fd < 0 {
            return false;
        }
        if libc::ftruncate(fd, data.len() as libc::off_t) != 0 {
            libc::close(fd);
            libc::shm_unlink(c_name.as_ptr());
            return false;
        }
        let mapped = libc::mmap(
            ptr::null_mut(),
            data.len(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        libc::close(fd);
        if mapped == libc::MAP_FAILED {
            libc::shm_unlink(c_name.as_ptr());
            return false;
        }
        ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast::<u8>(), data.len());
        libc::munmap(mapped, data.len());
        true
    }
}

/// Puts stdin into non-canonical mode for the duration of the probe.
///
/// Without it a `read` would block until a newline, and the terminal's reply
/// never contains one.
struct RawStdin {
    saved: libc::termios,
}

impl RawStdin {
    fn acquire() -> Option<Self> {
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return None;
            }
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut saved) != 0 {
                return None;
            }
            let mut raw = saved;
            // Keep ISIG so Ctrl-C still interrupts during the probe.
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { saved })
        }
    }
}

impl Drop for RawStdin {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved);
        }
    }
}

/// Wait for the terminal's verdict on the shared memory probe.
fn wait_for_probe_reply(fd: libc::c_int) -> bool {
    /// How long to keep listening after the device attributes arrive without
    /// an answer to the query. Terminals answer queries before device
    /// attributes, so this is only a grace period for the odd one that does
    /// not.
    const GRACE: Duration = Duration::from_millis(40);

    let mut deadline = Instant::now() + PROBE_TIMEOUT;
    let accepted = format!("\x1b_Gi={PROBE_ID};OK\x1b\\");
    let answered = format!("\x1b_Gi={PROBE_ID};");
    let mut seen = Vec::with_capacity(256);

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_millis().min(50) as i32;
        let mut polled = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut polled, 1, timeout_ms) };
        if ready <= 0 || polled.revents & libc::POLLIN == 0 {
            continue;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        seen.extend_from_slice(&buf[..n as usize]);
        let text = String::from_utf8_lossy(&seen);
        if text.contains(&accepted) {
            return true;
        }
        // The query itself was rejected, so the transport is not available.
        if text.contains(&answered) {
            return false;
        }
        // Device attributes with no answer to the query means the terminal
        // does not implement graphics queries at all.
        if text.contains("\x1b[?") {
            deadline = deadline.min(Instant::now() + GRACE);
        }
        if seen.len() > 1024 {
            break;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn rgb(width: usize, height: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                data.push((x % 256) as u8);
                data.push((y % 256) as u8);
                data.push(((x * 3 + y * 7) % 256) as u8);
            }
        }
        data
    }

    /// Split the escape stream into (control data, base64 payload) pairs.
    fn chunks(stream: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut rest = stream;
        while let Some(start) = rest.windows(3).position(|w| w == b"\x1b_G") {
            let body = &rest[start + 3..];
            let end = body
                .windows(2)
                .position(|w| w == b"\x1b\\")
                .expect("chunk terminator");
            let chunk = &body[..end];
            let (control, payload) = match chunk.iter().position(|b| *b == b';') {
                Some(i) => (
                    String::from_utf8_lossy(&chunk[..i]).into_owned(),
                    chunk[i + 1..].to_vec(),
                ),
                None => (String::from_utf8_lossy(chunk).into_owned(), Vec::new()),
            };
            out.push((control, payload));
            rest = &body[end..];
        }
        out
    }

    fn encode(width: usize, height: usize, data: &[u8], compress: bool) -> Vec<u8> {
        let mut enc = KittyEncoder::with_compression(compress);
        let mut buf = Vec::new();
        enc.encode_frame(&mut buf, width, height, data, 0, 0)
            .unwrap();
        buf
    }

    #[test]
    fn plain_payload_roundtrips() {
        let data = rgb(200, 100);
        let stream = encode(200, 100, &data, false);
        let parsed = chunks(&stream);
        assert!(parsed.len() > 1, "60000 bytes need several chunks");

        let mut decoded = Vec::new();
        for (_, payload) in &parsed {
            decoded.extend(BASE64.decode(payload).unwrap());
        }
        assert_eq!(decoded, data);
    }

    #[test]
    fn compressed_payload_roundtrips() {
        let data = rgb(200, 100);
        let stream = encode(200, 100, &data, true);
        let parsed = chunks(&stream);
        assert!(parsed[0].0.contains("o=z"), "{}", parsed[0].0);

        let mut zlib = Vec::new();
        for (_, payload) in &parsed {
            zlib.extend(BASE64.decode(payload).unwrap());
        }
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(&zlib[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn chunks_stay_within_the_protocol_limits() {
        let data = rgb(200, 100);
        let stream = encode(200, 100, &data, false);
        let parsed = chunks(&stream);

        assert!(parsed[0].0.contains("s=200"), "{}", parsed[0].0);
        assert!(parsed[0].0.contains("v=100"), "{}", parsed[0].0);
        for (i, (control, payload)) in parsed.iter().enumerate() {
            assert!(
                payload.len() <= 4096,
                "chunk {i} is {} chars",
                payload.len()
            );
            assert_eq!(payload.len() % 4, 0, "chunk {i} is not a multiple of 4");
            let last = i == parsed.len() - 1;
            assert!(
                control.contains(&format!("m={}", u8::from(!last))),
                "chunk {i}: {control}"
            );
            if i > 0 {
                assert_eq!(control.trim_end_matches(|c: char| c.is_ascii_digit()), "m=");
            }
        }
        // every chunk but the last is full
        for (_, payload) in parsed.iter().take(parsed.len() - 1) {
            assert_eq!(payload.len(), 4096);
        }
    }

    #[test]
    fn an_empty_frame_writes_nothing() {
        let mut enc = KittyEncoder::new();
        let mut buf = Vec::new();
        enc.encode_frame(&mut buf, 0, 0, &[], 0, 0).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn every_frame_reuses_one_image_id() {
        // A new id per frame would make the terminal keep every frame of the
        // video in its image store.
        let data = rgb(32, 16);
        let mut enc = KittyEncoder::new();
        let mut buf = Vec::new();
        for _ in 0..3 {
            enc.encode_frame(&mut buf, 32, 16, &data, 0, 0).unwrap();
        }
        let ids: Vec<String> = chunks(&buf)
            .into_iter()
            .map(|(control, _)| control)
            .filter(|control| control.contains("a=T"))
            .collect();
        assert_eq!(ids.len(), 3);
        for control in ids {
            assert!(control.contains(&format!("i={IMAGE_ID}")), "{control}");
            assert!(control.contains(&format!("p={PLACEMENT_ID}")), "{control}");
        }
    }

    #[test]
    fn shared_memory_frames_put_the_pixels_in_the_segment() {
        let data = rgb(40, 24);
        let mut enc = KittyEncoder::new();
        // The pid only names the segment, so a per-test value keeps the tests
        // from racing on the same name.
        let pid = std::process::id() + 1;
        enc.transfer = Transfer::SharedMemory { pid, seq: 0 };

        let mut buf = Vec::new();
        enc.encode_frame(&mut buf, 40, 24, &data, 0, 0).unwrap();

        let parsed = chunks(&buf);
        assert_eq!(parsed.len(), 1, "a shared memory frame is one escape code");
        let (control, payload) = &parsed[0];
        assert!(control.contains("a=T"), "{control}");
        assert!(control.contains("t=s"), "{control}");
        assert!(control.contains("s=40"), "{control}");
        assert!(control.contains("v=24"), "{control}");
        // No chunking: the whole frame is a single escape code.
        assert!(!control.contains("m="), "{control}");
        // ~30 bytes on the wire instead of 40*24*3 bytes of base64.
        assert!(
            buf.len() < 128,
            "shared memory frame took {} bytes",
            buf.len()
        );

        let name = String::from_utf8(BASE64.decode(payload).unwrap()).unwrap();
        let path = format!("/dev/shm{name}");
        let stored = std::fs::read(&path).expect("segment exists");
        assert_eq!(stored, data);

        unsafe { libc::shm_unlink(CString::new(name).unwrap().as_ptr()) };
    }

    #[test]
    fn a_missing_shared_memory_segment_falls_back_to_base64() {
        let data = rgb(16, 8);
        let mut enc = KittyEncoder::new();
        let pid = std::process::id() + 2;
        // A sequence number that is already taken makes shm_open(O_EXCL) fail,
        // which is what a full or read-only /dev/shm looks like.
        let name = format!("/vt_{pid}_1");
        let c_name = CString::new(name.as_str()).unwrap();
        assert!(write_shared_memory(&c_name, &[0u8; 4]));

        enc.transfer = Transfer::SharedMemory { pid, seq: 0 };
        let mut buf = Vec::new();
        enc.encode_frame(&mut buf, 16, 8, &data, 0, 0).unwrap();

        assert!(
            !enc.uses_shared_memory(),
            "a failing segment must disable the transport"
        );
        let parsed = chunks(&buf);
        assert!(parsed[0].0.contains("f=24"), "{}", parsed[0].0);
        assert!(parsed[0].0.contains("m=0"), "{}", parsed[0].0);

        unsafe { libc::shm_unlink(c_name.as_ptr()) };
    }

    /// Feed `data` to `wait_for_probe_reply` through a pipe, then close it so
    /// a missing answer terminates instead of waiting out the timeout.
    fn probe_reply_to(data: &[u8]) -> bool {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let written = unsafe { libc::write(fds[1], data.as_ptr().cast(), data.len()) };
        assert_eq!(written as usize, data.len());
        unsafe { libc::close(fds[1]) };
        let verdict = wait_for_probe_reply(fds[0]);
        unsafe { libc::close(fds[0]) };
        verdict
    }

    #[test]
    fn a_shared_memory_acknowledgement_enables_the_transport() {
        assert!(probe_reply_to(b"\x1b_Gi=31337;OK\x1b\\"));
    }

    #[test]
    fn a_rejected_query_keeps_the_base64_transport() {
        assert!(!probe_reply_to(b"\x1b_Gi=31337;ENOENT:no such file\x1b\\"));
    }

    #[test]
    fn device_attributes_without_a_reply_mean_no_graphics_support() {
        // A terminal that answers `\x1b[c` but not the query does not
        // implement the graphics protocol at all.
        assert!(!probe_reply_to(b"\x1b[?62;c"));
    }

    #[test]
    fn an_answer_arriving_after_the_device_attributes_is_still_accepted() {
        // Terminals are supposed to answer the query first, but the verdict
        // must not depend on that ordering.
        assert!(probe_reply_to(b"\x1b[?62;c\x1b_Gi=31337;OK\x1b\\"));
    }

    #[test]
    fn dropping_the_encoder_cleans_up_leftover_segments() {
        let pid = std::process::id() + 3;
        let c_name = CString::new(format!("/vt_{pid}_99")).unwrap();
        assert!(write_shared_memory(&c_name, &[0u8; 8]));

        let mut enc = KittyEncoder::new();
        enc.transfer = Transfer::SharedMemory { pid, seq: 0 };
        drop(enc);

        assert!(
            !std::path::Path::new(&format!("/dev/shm/vt_{pid}_99")).exists(),
            "segment outlived the encoder"
        );
    }
}
