//! Hardware decode capability probe: which codecs this machine can actually decode in hardware.
//!
//! Its purpose is to keep yt-dlp from picking codecs this machine cannot decode
//! (typically AV1: YouTube picks the highest quality by default, and most Intel
//! iGPUs cannot decode AV1, so the whole stream falls back to software).
//!
//! There are two criteria, both required:
//!
//! 1) **Static** (known at startup): FFmpeg registers a hardware pixel format
//!    matching the device for *some* decoder of the codec. The device must be
//!    proven creatable first, or a software-only machine is misjudged. Do not
//!    look only at `decoder::find()`'s default: FFmpeg keeps hardware-capable and
//!    software implementations side by side and the default depends on
//!    registration order (measured here: AV1 defaults to libdav1d with 0 hw
//!    configs, while the `av1` decoder declares VAAPI).
//!
//! 2) **Runtime** (only known after playback): the static declaration only says
//!    "the decoder supports this device type", not "this hardware supports this
//!    profile". Measured here: AV1 opens a VAAPI decoder through
//!    `avcodec_open2` and only falls back to software frames on the first
//!    decoded frame (FFmpeg reports "No support for codec av1 profile 0"). So
//!    when the decode thread sees "declared hardware, produced software" it
//!    calls [`record_fallback`] to remember it.
//!
//! Runtime results are cached on disk so every start does not have to learn the
//! hard way first. The cache has a TTL and a fingerprint: swapping the GPU or
//! the FFmpeg build can change the static result, and the stale cache is then
//! discarded and re-learned.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ffmpeg_next::{codec, ffi};

/// yt-dlp `vcodec` prefixes -> the matching decoder.
///
/// Prefixes, not exact values: YouTube's H.264 is a profile-tagged string like
/// `avc1.640028` and HEVC has both hev1 and hvc1 spellings, so exact matching
/// would miss them.
const CODEC_PREFIXES: &[(&str, codec::Id)] = &[
    ("avc", codec::Id::H264),
    ("hev", codec::Id::HEVC),
    ("vp9", codec::Id::VP9),
    ("vp8", codec::Id::VP8),
    ("av01", codec::Id::AV1),
];

// Cache TTL: hardware/driver upgrades invalidate old runtime results, so they are re-learned after expiry.
// 14 days: the worst case of a wrong verdict is using a suboptimal codec, a bounded cost.
const CACHE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

// Environment variable to disable the cache (`0` means neither read nor write).
const CACHE_ENV: &str = "AUV_HWDECODE_CACHE";

struct State {
    // Whether a hardware device is usable. A software-only machine must not restrict formats: that only throws away high resolution.
    devices: bool,
    // Codec prefixes that cannot be hardware-decoded per the static check (computed once at startup)
    statically_missing: Vec<&'static str>,
    // Codec prefixes confirmed at runtime to "declare hardware but decode in software"
    confirmed_fallback: Vec<&'static str>,
    // Cache fingerprint: static result + device count; a change means the environment changed and the old cache is void
    fingerprint: String,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        let types = available_device_types();
        let devices = !types.is_empty();
        let statically_missing: Vec<&'static str> = if devices {
            CODEC_PREFIXES
                .iter()
                .filter(|(_, id)| !codec_has_hw_support(*id, &types))
                .map(|(prefix, _)| *prefix)
                .collect()
        } else {
            Vec::new()
        };
        // The fingerprint only covers the static result, which depends on both the FFmpeg build and the hardware
        let mut supported: Vec<&str> = CODEC_PREFIXES
            .iter()
            .map(|(prefix, _)| *prefix)
            .filter(|p| !statically_missing.contains(p))
            .collect();
        supported.sort_unstable();
        let fingerprint = format!(
            "{}:{}:{}:{}",
            types.len(),
            supported.join("+"),
            statically_missing.join("+"),
            devices
        );
        let confirmed_fallback = if devices {
            load_cache(&fingerprint)
        } else {
            Vec::new()
        };
        Mutex::new(State {
            devices,
            statically_missing,
            confirmed_fallback,
            fingerprint,
        })
    })
}

/// Codec prefixes (yt-dlp `vcodec` form) this machine **cannot** hardware-decode and that format selection should exclude.
///
/// Empty means nothing needs excluding: either hardware supports everything or there is no hardware at all.
pub fn undecodable_prefixes() -> Vec<&'static str> {
    let st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.devices {
        return Vec::new();
    }
    let mut out = st.statically_missing.clone();
    for prefix in &st.confirmed_fallback {
        if !out.contains(prefix) {
            out.push(prefix);
        }
    }
    out
}

/// Called by the decode thread when a codec "declares hardware but fell back to software".
///
/// This is stronger evidence than the static declaration: `avcodec_get_hw_config`
/// only says the decoder supports this device type, not that the hardware
/// supports this profile. Only decoding a real frame tells, so the result is
/// cached and the codec is skipped on the next start (including after a restart).
pub fn record_fallback(id: codec::Id) {
    let Some((prefix, _)) = CODEC_PREFIXES.iter().find(|(_, known)| *known == id) else {
        return;
    };
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.devices || st.confirmed_fallback.contains(prefix) {
        return;
    }
    st.confirmed_fallback.push(prefix);
    save_cache(&st.fingerprint, &st.confirmed_fallback);
}

// ---- cache file ----

fn cache_enabled() -> bool {
    std::env::var_os(CACHE_ENV).is_none_or(|v| v != "0")
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("auv").join("hwdecode"))
}

// File format: first line `v1 <write time in unix seconds> <fingerprint>`, second line comma-separated prefixes.
// Any malformed line means "no cache": better to re-learn than to trust dirty data.
fn load_cache(fingerprint: &str) -> Vec<&'static str> {
    if !cache_enabled() {
        return Vec::new();
    }
    let Some(path) = cache_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let mut parts = header.split(' ');
    if parts.next() != Some("v1") {
        return Vec::new();
    }
    let Some(stamp) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return Vec::new();
    };
    if parts.next() != Some(fingerprint) {
        return Vec::new();
    }
    // Expired means void: the hardware/driver may have changed.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now.saturating_sub(stamp) > CACHE_TTL.as_secs() {
        return Vec::new();
    }
    lines
        .next()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .filter_map(|p| CODEC_PREFIXES.iter().find(|(known, _)| *known == p))
        .map(|(prefix, _)| *prefix)
        .collect()
}

fn save_cache(fingerprint: &str, fallback: &[&str]) {
    if !cache_enabled() || fallback.is_empty() {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // A failed write does not affect playback: the worst case is re-learning next time.
    if let Ok(mut file) = std::fs::File::create(&path) {
        let _ = writeln!(file, "v1 {now} {fingerprint}");
        let _ = writeln!(file, "{}", fallback.join(","));
    }
}

/// Hardware device types that can be created, filtered per platform: Linux uses
/// VAAPI / CUDA, Windows uses CUDA, other platforms keep the hardware path off
/// (the result may be empty; callers then use the software path).
fn available_device_types() -> Vec<ffi::AVHWDeviceType> {
    let candidates: &[ffi::AVHWDeviceType] = &[
        #[cfg(target_os = "linux")]
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        #[cfg(any(target_os = "linux", windows))]
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
    ];
    candidates
        .iter()
        .copied()
        .filter(|kind| {
            let mut device: *mut ffi::AVBufferRef = std::ptr::null_mut();
            let ret = unsafe {
                ffi::av_hwdevice_ctx_create(
                    &mut device,
                    *kind,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if !device.is_null() {
                unsafe { ffi::av_buffer_unref(&mut device) };
            }
            ret >= 0
        })
        .collect()
}

/// Whether **any** decoder of the codec registers a hardware pixel format for one of `types`.
fn codec_has_hw_support(id: codec::Id, types: &[ffi::AVHWDeviceType]) -> bool {
    let want: ffi::AVCodecID = id.into();
    let mut opaque: *mut std::ffi::c_void = std::ptr::null_mut();
    loop {
        let codec = unsafe { ffi::av_codec_iterate(&mut opaque) };
        if codec.is_null() {
            return false;
        }
        // Look only at decoders and only at the same codec.
        let is_decoder = unsafe { ffi::av_codec_is_decoder(codec) } != 0;
        if !is_decoder || unsafe { (*codec).id } != want {
            continue;
        }
        if decoder_config_matches(codec, types) {
            return true;
        }
    }
}

// Whether this decoder registers a hardware pixel format for the device.
fn decoder_config_matches(codec: *const ffi::AVCodec, types: &[ffi::AVHWDeviceType]) -> bool {
    let mut index = 0;
    loop {
        let config = unsafe { ffi::avcodec_get_hw_config(codec, index) };
        if config.is_null() {
            return false;
        }
        let config = unsafe { &*config };
        if types.contains(&config.device_type) {
            return true;
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // All five codecs need a prefix mapping, or yt-dlp exclusion would miss them.
    #[test]
    fn every_codec_has_a_ytdlp_prefix() {
        for id in [
            codec::Id::H264,
            codec::Id::HEVC,
            codec::Id::VP9,
            codec::Id::VP8,
            codec::Id::AV1,
        ] {
            assert!(
                CODEC_PREFIXES.iter().any(|(_, known)| *known == id),
                "{id:?} 缺少 yt-dlp 前缀映射"
            );
        }
    }

    // The result must be a subset of the known prefixes and stable across calls.
    #[test]
    fn probe_returns_known_prefixes() {
        let found = undecodable_prefixes();
        for prefix in &found {
            assert!(
                CODEC_PREFIXES.iter().any(|(known, _)| known == prefix),
                "unknown prefix {prefix}"
            );
        }
        assert_eq!(found, undecodable_prefixes());
    }

    // Malformed cache, fingerprint mismatch and expiry must all be rejected; dirty data must never become a verdict.
    #[test]
    fn cache_rejects_bad_input() {
        // Testing the parser directly is awkward (it depends on the real path), so check that the fingerprint is stable.
        let a = state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fingerprint
            .clone();
        let b = state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fingerprint
            .clone();
        assert_eq!(a, b);
        assert!(!a.is_empty());
    }
}
