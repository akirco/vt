use crate::audio;
use crate::config;
use crate::error::{Error, Result};
use crate::player;
use crate::protocol::ImageProtocol;
use crate::terminal::{fit_dimensions, is_fzf_preview};
use ffmpeg::{
    format::Pixel,
    software::scaling::{context::Context, flag::Flags},
};
use ffmpeg_next as ffmpeg;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

pub struct VideoDecoder {
    decoder: ffmpeg::codec::decoder::Video,
    scaler: Option<Context>,
    /// Pixel format and size the current scaler was built for.
    scaled_from: Option<(Pixel, u32, u32)>,
    target_width: u32,
    target_height: u32,
    orig_width: u32,
    orig_height: u32,
    decoded_frame: ffmpeg::util::frame::Video,
    rgb_frame: ffmpeg::util::frame::Video,
    eof_sent: bool,
}

impl VideoDecoder {
    pub fn new(stream: &ffmpeg::format::stream::Stream) -> Result<Self> {
        let context_decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .map_err(|e| Error::Ffmpeg(e.to_string()))?;
        let decoder = context_decoder
            .decoder()
            .video()
            .map_err(|e| Error::Ffmpeg(e.to_string()))?;
        let orig_width = decoder.width();
        let orig_height = decoder.height();

        Ok(Self {
            decoder,
            scaler: None,
            scaled_from: None,
            target_width: orig_width,
            target_height: orig_height,
            orig_width,
            orig_height,
            decoded_frame: ffmpeg::util::frame::Video::empty(),
            rgb_frame: ffmpeg::util::frame::Video::empty(),
            eof_sent: false,
        })
    }

    pub fn original_dimensions(&self) -> (u32, u32) {
        (self.orig_width, self.orig_height)
    }

    pub fn last_frame_pts(&self) -> Option<i64> {
        self.decoded_frame.pts()
    }

    /// Set the size frames are scaled to.
    ///
    /// The swscale context itself is built from the first decoded frame rather
    /// than here: stream parameters can arrive without a pixel format — a
    /// piped MP4 has no extradata until the first packet is decoded — and
    /// libswscale aborts the whole process instead of returning an error when
    /// asked to describe a format it does not know.
    pub fn set_scaling(&mut self, target_width: u32, target_height: u32) -> Result<()> {
        self.target_width = target_width;
        self.target_height = target_height;
        self.scaler = None;
        self.scaled_from = None;
        self.rgb_frame = ffmpeg::util::frame::Video::empty();
        Ok(())
    }

    /// Build the scaler for the frame that is about to be converted, or reuse
    /// the existing one when the source has not changed.
    fn ensure_scaler(&mut self) -> Result<()> {
        let source = (
            self.decoded_frame.format(),
            self.decoded_frame.width(),
            self.decoded_frame.height(),
        );
        if self.scaler.is_some() && self.scaled_from == Some(source) {
            return Ok(());
        }
        if source.0 == Pixel::None || source.1 == 0 || source.2 == 0 {
            return Err(Error::UndecodableFrame);
        }

        let scaler = Context::get(
            source.0,
            source.1,
            source.2,
            Pixel::RGB24,
            self.target_width,
            self.target_height,
            Flags::BILINEAR,
        )
        .map_err(|e| Error::Ffmpeg(e.to_string()))?;

        // A fresh context may write a different geometry, so the destination
        // frame has to be allocated again.
        self.rgb_frame = ffmpeg::util::frame::Video::empty();
        self.scaler = Some(scaler);
        self.scaled_from = Some(source);
        Ok(())
    }

    fn copy_frame(&self, output_buffer: &mut Vec<u8>) {
        let width = self.rgb_frame.width() as usize;
        let height = self.rgb_frame.height() as usize;
        let width_bytes = width * 3;
        let stride = self.rgb_frame.stride(0);
        let total = width_bytes * height;

        output_buffer.resize(total, 0);

        if stride == width_bytes {
            output_buffer.copy_from_slice(&self.rgb_frame.data(0)[..total]);
        } else {
            for y in 0..height {
                let src = y * stride;
                let dst = y * width_bytes;
                output_buffer[dst..dst + width_bytes]
                    .copy_from_slice(&self.rgb_frame.data(0)[src..src + width_bytes]);
            }
        }
    }

    fn scale_into(&mut self, output_buffer: &mut Vec<u8>) -> Result<()> {
        self.ensure_scaler()?;
        let Some(scaler) = self.scaler.as_mut() else {
            return Err(Error::ScalingNotSet);
        };
        scaler
            .run(&self.decoded_frame, &mut self.rgb_frame)
            .map_err(|e| Error::Ffmpeg(e.to_string()))?;
        self.copy_frame(output_buffer);
        Ok(())
    }

    pub fn process_packet(
        &mut self,
        packet: &ffmpeg::packet::Packet,
        output_buffer: &mut Vec<u8>,
    ) -> Result<bool> {
        let mut drained = false;
        loop {
            match self.decoder.send_packet(packet) {
                Ok(()) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {
                    if self.decoder.receive_frame(&mut self.decoded_frame).is_ok() {
                        self.scale_into(output_buffer)?;
                        drained = true;
                    }
                }
                Err(e) => return Err(Error::Ffmpeg(e.to_string())),
            }
        }

        if !drained {
            if self.decoder.receive_frame(&mut self.decoded_frame).is_ok() {
                self.scale_into(output_buffer)?;
                return Ok(true);
            }
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// Signal end of stream and release the frames the decoder still holds.
    ///
    /// Returns true when a frame was written to `output_buffer`, false once the
    /// decoder is drained.
    pub fn flush(&mut self, output_buffer: &mut Vec<u8>) -> Result<bool> {
        if !self.eof_sent {
            match self.decoder.send_eof() {
                Ok(()) => self.eof_sent = true,
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {}
                Err(e) => return Err(Error::Ffmpeg(e.to_string())),
            }
        }

        if self.decoder.receive_frame(&mut self.decoded_frame).is_ok() {
            self.scale_into(output_buffer)?;
            return Ok(true);
        }

        Ok(false)
    }
}

pub fn run(config: &config::Config, protocol: ImageProtocol) -> Result<()> {
    ffmpeg::init()?;
    ffmpeg::log::set_level(ffmpeg::log::Level::Error);

    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();
    ctrlc::set_handler(move || {
        running_clone.store(false, Ordering::Release);
    })?;

    let is_pipe = config.path == "-";

    let ictx = if is_pipe {
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("analyzeduration", "5000000");
        opts.set("probesize", "5000000");
        ffmpeg::format::input_with_dictionary("pipe:0", opts)?
    } else {
        ffmpeg::format::input(&config.path)?
    };

    let video_stream = ictx
        .streams()
        .best(ffmpeg::media::Type::Video)
        .or_else(|| {
            ictx.streams().find(|s| {
                matches!(
                    s.parameters().id(),
                    ffmpeg::codec::Id::H264
                        | ffmpeg::codec::Id::HEVC
                        | ffmpeg::codec::Id::H265
                        | ffmpeg::codec::Id::VP8
                        | ffmpeg::codec::Id::VP9
                        | ffmpeg::codec::Id::AV1
                        | ffmpeg::codec::Id::MPEG4
                )
            })
        })
        .ok_or_else(|| {
            if is_pipe {
                Error::Ffmpeg(
                    "Cannot detect video stream from pipe. \
                     The container format may not support this codec via pipe. \
                     Try: yt-dlp -o - --remux-video mp4 <URL> | vt"
                        .to_string(),
                )
            } else {
                Error::NoVideoStream
            }
        })?;
    let video_stream_index = video_stream.index();

    let decoder = VideoDecoder::new(&video_stream)?;
    let (orig_width, orig_height) = decoder.original_dimensions();

    let (target_width, target_height) =
        fit_dimensions(orig_width, orig_height, config.scale, config.size, protocol);

    let mut audio_player = None;
    let mut audio_stream = None;
    let audio_stream_info = if config.audio {
        ictx.streams()
            .best(ffmpeg::media::Type::Audio)
            .map(|s| (s.index(), s.parameters()))
    } else {
        None
    };

    if let Some((audio_stream_index, audio_params)) = audio_stream_info {
        let decoder = ffmpeg::codec::context::Context::from_parameters(audio_params)
            .ok()
            .and_then(|ctx| ctx.decoder().audio().ok())
            .and_then(audio::AudioDecoder::new);

        if let Some(audio_decoder) = decoder {
            let (tx, rx) = mpsc::sync_channel(audio::AUDIO_QUEUE_CAPACITY);

            let player = audio::AudioPlayer::new(
                audio::AudioPlayerConfig {
                    sample_rate: audio_decoder.sample_rate(),
                    channels: audio_decoder.channels(),
                },
                rx,
                running.clone(),
            );

            if let Some(player) = player {
                audio_player = Some(player);
                audio_stream = Some(player::AudioStream {
                    sender: tx,
                    stream_index: audio_stream_index,
                    decoder: audio_decoder,
                });
            } else {
                eprintln!("Failed to create audio player, continuing without audio");
            }
        } else {
            eprintln!("Failed to initialize audio decoder, continuing without audio");
        }
    }

    let preview_mode = is_fzf_preview();
    let mut player = player::Player::new(
        &video_stream,
        player::PlayerConfig {
            target_width,
            target_height,
            protocol,
            colors: config.colors,
            verbose: config.verbose,
            preview_mode,
            center: config.center,
            pipe_input: is_pipe,
            #[cfg(feature = "sixel-rs")]
            diffusion: config.diffusion.clone(),
            #[cfg(feature = "sixel-rs")]
            quality: config.quality.clone(),
        },
    )?;

    if preview_mode && config.verbose {
        eprintln!("fzf preview mode: limiting to first 5 seconds");
    }

    player.run(ictx, video_stream_index, audio_stream, running.clone())?;

    if let Some(mut audio) = audio_player {
        audio.finish();
    }

    Ok(())
}
