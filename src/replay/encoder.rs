use super::{
    config::{self, FrameSize, Rate, ReplayConfig},
    ring::Encoded,
};
use anyhow::{bail, ensure, Context, Result};
use ff::{codec, encoder, format, frame, sys as ffi, Packet, Rational};
use ffmpeg_next as ff;
use std::{ffi::CString, ptr, sync::Arc};

#[derive(Clone)]
pub struct ClipPayload {
    pub video: codec::Parameters,
    pub audio: codec::Parameters,
    pub packets: Vec<Arc<Encoded>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioWindow {
    pub start: i64,
    pub end: i64,
}

pub struct AudioExportSource {
    pub codec: codec::Parameters,
    pub packets: Vec<Arc<Encoded>>,
    pub window: AudioWindow,
}

fn check(code: i32) -> Result<()> {
    if code < 0 {
        bail!("{}", ff::Error::from(code));
    }
    Ok(())
}
struct Buffer(*mut ffi::AVBufferRef);
impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe {
            ffi::av_buffer_unref(&mut self.0);
        }
    }
}

fn video_options() -> ff::Dictionary<'static> {
    let mut options = ff::Dictionary::new();
    options.set("async_depth", "2");
    options.set("rc_mode", "VBR");
    options.set("b", &config::VIDEO_BITRATE.to_string());
    options.set("maxrate", &config::VIDEO_MAXRATE.to_string());
    options.set("bufsize", &config::VIDEO_BUFSIZE.to_string());
    options.set("profile", "high");
    options
}

fn conversion_threads() -> usize {
    // Leave CPU capacity for capture/playback. Created on the low-priority
    // recording worker, whose nice level the libswscale threads inherit.
    (std::thread::available_parallelism().map_or(1, |n| n.get()) / 2).clamp(1, 4)
}

/// The legacy sws_scale entry point only uses one slice context even when
/// threads are configured. Initialize a bounded pool and use sws_scale_frame
/// to actually dispatch the conversion across it.
struct RgbaConverter(*mut ffi::SwsContext);
impl RgbaConverter {
    fn new(size: FrameSize, threads: usize) -> Result<Self> {
        unsafe {
            let context = Self(ffi::sws_alloc_context());
            ensure!(!context.0.is_null(), "Cannot allocate replay converter");
            (*context.0).src_w = size.width as i32;
            (*context.0).src_h = size.height as i32;
            (*context.0).dst_w = size.width as i32;
            (*context.0).dst_h = size.height as i32;
            (*context.0).src_format = ffi::AVPixelFormat::AV_PIX_FMT_RGBA as i32;
            (*context.0).dst_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
            (*context.0).flags = ff::software::scaling::flag::Flags::BILINEAR.bits() as u32;
            (*context.0).threads = threads.clamp(1, 4) as i32;
            check(ffi::sws_init_context(
                context.0,
                ptr::null_mut(),
                ptr::null_mut(),
            ))?;
            let coeff = ffi::sws_getCoefficients(ffi::SWS_CS_ITU709);
            check(ffi::sws_setColorspaceDetails(
                context.0,
                coeff,
                1,
                coeff,
                0,
                0,
                1 << 16,
                1 << 16,
            ))?;
            Ok(context)
        }
    }
}
impl Drop for RgbaConverter {
    fn drop(&mut self) {
        unsafe {
            ffi::sws_freeContext(self.0);
        }
    }
}

pub struct VideoEncoder {
    encoder: encoder::Video,
    frames: Buffer,
    // Keep the VAAPI device alive until the encoder and frame pool are gone.
    _device: Buffer,
    sw: frame::Video,
    scaler: RgbaConverter,
    size: FrameSize,
    pub rate: Rate,
    timings: EncodeTimings,
    needs_drain: bool,
}
#[derive(Default)]
pub struct EncodeTimings {
    pub frames: u64,
    pub conversion_ms: f64,
    pub hardware_ms: f64,
}

fn init_vaapi_pool(render_device: &str, coded: FrameSize) -> Result<(Buffer, Buffer)> {
    let mut device = Buffer(ptr::null_mut());
    let device_name = CString::new(render_device)?;
    let frames = unsafe {
        check(ffi::av_hwdevice_ctx_create(
            &mut device.0,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            device_name.as_ptr(),
            ptr::null_mut(),
            0,
        ))
        .context("Cannot initialize VAAPI; select a supported render device")?;
        let frames = Buffer(ffi::av_hwframe_ctx_alloc(device.0));
        ensure!(!frames.0.is_null(), "Cannot allocate VAAPI frame pool");
        let pool = (*frames.0).data as *mut ffi::AVHWFramesContext;
        (*pool).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        (*pool).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
        (*pool).width = coded.width as i32;
        (*pool).height = coded.height as i32;
        (*pool).initial_pool_size = 4;
        check(ffi::av_hwframe_ctx_init(frames.0))?;
        frames
    };
    Ok((device, frames))
}

fn open_vaapi_video_encoder(coded: FrameSize, frames: &Buffer) -> Result<encoder::Video> {
    let codec = encoder::find_by_name(config::VIDEO_ENCODER)
        .context("Requested hardware encoder is unavailable in FFmpeg")?;
    let mut encoder = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    encoder.set_width(coded.width);
    encoder.set_height(coded.height);
    encoder.set_format(format::Pixel::VAAPI);
    encoder.set_time_base((1, 1_000_000));
    encoder.set_frame_rate(Some(Rational(config::OUTPUT_FPS as i32, 1)));
    encoder.set_gop(config::OUTPUT_FPS);
    encoder.set_max_b_frames(0);
    encoder.set_flags(codec::Flags::GLOBAL_HEADER);
    unsafe {
        (*encoder.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(frames.0);
        ensure!(
            !(*encoder.as_ptr()).hw_frames_ctx.is_null(),
            "Cannot retain VAAPI pool"
        );
        (*encoder.as_mut_ptr()).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
        (*encoder.as_mut_ptr()).colorspace = ffi::AVColorSpace::AVCOL_SPC_BT709;
        (*encoder.as_mut_ptr()).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
        (*encoder.as_mut_ptr()).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
    }
    encoder.open_with(video_options()).context(
        "Hardware encoder rejected the selected settings/rate-control mode; no unbounded or software fallback was started",
    )
}

impl VideoEncoder {
    pub fn take_timings(&mut self) -> EncodeTimings {
        std::mem::take(&mut self.timings)
    }
    pub fn conversion_threads(&self) -> usize {
        unsafe { (*self.scaler.0).threads as usize }
    }
    /// Runs only on the recording worker; never opens a capture device.
    pub fn new(config: &ReplayConfig, size: FrameSize) -> Result<Self> {
        ff::init()?;
        let rate = Rate::from_fps(config::OUTPUT_FPS);
        let coded = coded_size(size);
        let (device, frames) = init_vaapi_pool(config.render_device.as_str(), coded)?;
        let encoder = open_vaapi_video_encoder(coded, &frames)?;
        let scaler = RgbaConverter::new(size, conversion_threads())?;
        Ok(Self {
            encoder,
            frames,
            _device: device,
            sw: frame::Video::new(format::Pixel::NV12, coded.width, coded.height),
            scaler,
            size,
            rate,
            timings: EncodeTimings::default(),
            needs_drain: false,
        })
    }
    pub fn parameters(&self) -> Result<codec::Parameters> {
        let mut parameters = codec::Parameters::from(&self.encoder);
        set_display_crop(&mut parameters, self.size)?;
        Ok(parameters)
    }
    fn transfer_hardware_frame(&self) -> Result<frame::Video> {
        let mut hardware = frame::Video::empty();
        unsafe {
            check(ffi::av_hwframe_get_buffer(
                self.frames.0,
                hardware.as_mut_ptr(),
                0,
            ))?;
            check(ffi::av_hwframe_transfer_data(
                hardware.as_mut_ptr(),
                self.sw.as_ptr(),
                0,
            ))?;
        }
        Ok(hardware)
    }
    fn receive_encoded_packets(&mut self) -> Result<Vec<Encoded>> {
        let mut packets = Vec::new();
        loop {
            let mut packet = Packet::empty();
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {
                    packet.set_duration(self.rate.us(1));
                    packets.push(Encoded::new(packet, true));
                }
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => return Ok(packets),
                Err(ff::Error::Eof) => return Ok(packets),
                Err(e) => {
                    self.needs_drain = false;
                    return Err(e.into());
                }
            }
        }
    }
    fn send_hardware_frame(&mut self, pts: i64, key: bool) -> Result<Vec<Encoded>> {
        let hardware_started = std::time::Instant::now();
        let mut hardware = match self.transfer_hardware_frame() {
            Ok(frame) => frame,
            Err(err) => {
                self.needs_drain = false;
                return Err(err);
            }
        };
        hardware.set_pts(Some(pts));
        hardware.set_kind(if key {
            ff::picture::Type::I
        } else {
            ff::picture::Type::None
        });
        if let Err(err) = self.encoder.send_frame(&hardware) {
            self.needs_drain = false;
            return Err(err.into());
        }
        self.needs_drain = true;
        let packets = self.receive_encoded_packets()?;
        self.timings.hardware_ms += hardware_started.elapsed().as_secs_f64() * 1000.;
        self.timings.frames += 1;
        Ok(packets)
    }
    pub fn repeat(&mut self, pts: i64, key: bool) -> Result<Vec<Encoded>> {
        self.send_hardware_frame(pts, key)
    }
    pub fn encode(&mut self, rgba: &[u8], pts: i64, key: bool) -> Result<Vec<Encoded>> {
        ensure!(
            rgba.len() == self.size.width as usize * self.size.height as usize * 4,
            "Wrong replay surface length"
        );
        let conversion_started = std::time::Instant::now();
        unsafe {
            check(ffi::av_frame_make_writable(self.sw.as_mut_ptr()))?;
        }
        convert_rgba(&mut self.scaler, &mut self.sw, rgba, self.size)?;
        self.timings.conversion_ms += conversion_started.elapsed().as_secs_f64() * 1000.;
        self.send_hardware_frame(pts, key)
    }
}

fn drain_video_encoder(encoder: &mut encoder::Video) -> usize {
    const MAX_DRAIN_PACKETS: usize = 64;
    if !matches!(encoder.send_eof(), Ok(()) | Err(ff::Error::Eof)) {
        return 0;
    }
    let mut drained = 0usize;
    let mut packet = Packet::empty();
    for _ in 0..MAX_DRAIN_PACKETS {
        if encoder.receive_packet(&mut packet).is_err() {
            break;
        }
        drained += 1;
    }
    drained
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        if !self.needs_drain {
            return;
        }
        // With `async_depth = 2`, frames submitted to `h264_vaapi` may still be
        // in flight on the hardware video engine when the session resets or
        // stops. Drain them cleanly before freeing the VAAPI context, surfaces,
        // and device.
        let _ = drain_video_encoder(&mut self.encoder);
    }
}

pub struct AudioEncoder {
    encoder: encoder::Audio,
    frame: frame::Audio,
}
impl AudioEncoder {
    pub fn new() -> Result<Self> {
        let codec = encoder::find_by_name("aac").context("FFmpeg aac encoder is unavailable")?;
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()?;
        encoder.set_rate(48000);
        encoder.set_channel_layout(ff::ChannelLayout::STEREO);
        encoder.set_format(format::Sample::F32(format::sample::Type::Planar));
        encoder.set_time_base((1, 48000));
        encoder.set_bit_rate(super::config::AUDIO_BITRATE);
        encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        let encoder = encoder.open()?;
        ensure!(
            encoder.frame_size() == super::config::AUDIO_FRAME_SIZE as u32,
            "Unexpected AAC frame size"
        );
        let mut frame = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            super::config::AUDIO_FRAME_SIZE,
            ff::ChannelLayout::STEREO,
        );
        frame.set_rate(48000);
        Ok(Self { encoder, frame })
    }
    pub fn parameters(&self) -> codec::Parameters {
        codec::Parameters::from(&self.encoder)
    }
    pub fn encode(&mut self, samples: &[[f32; 2]], pts: i64) -> Result<Vec<Encoded>> {
        ensure!(
            samples.len() == super::config::AUDIO_FRAME_SIZE,
            "Expected 1024 audio samples"
        );
        unsafe {
            check(ffi::av_frame_make_writable(self.frame.as_mut_ptr()))?;
        }
        self.frame.set_rate(48000);
        self.frame.set_pts(Some(pts));
        for channel in 0..2 {
            for (out, input) in self
                .frame
                .plane_mut::<f32>(channel)
                .iter_mut()
                .zip(samples.iter())
            {
                *out = input[channel];
            }
        }
        self.encoder.send_frame(&self.frame)?;
        let mut packets = Vec::new();
        loop {
            let mut packet = Packet::empty();
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {
                    packet.rescale_ts((1, 48000), (1, 1_000_000));
                    packets.push(Encoded::new(packet, false));
                }
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(packets)
    }
}

impl Drop for AudioEncoder {
    fn drop(&mut self) {
        // Live recording deliberately leaves the final delayed packet unsaved on
        // cancellation. Drain it on the worker so AAC closes cleanly.
        if self.encoder.send_eof().is_ok() {
            let mut packet = Packet::empty();
            while self.encoder.receive_packet(&mut packet).is_ok() {}
        }
    }
}

pub fn export(path: &std::path::Path, payload: ClipPayload) -> Result<()> {
    remux_mp4(path, payload, true)
}

pub fn remux_mp4(path: &std::path::Path, payload: ClipPayload, faststart: bool) -> Result<()> {
    export_output(format::output_as(path, "mp4")?, payload, faststart)
}

pub fn export_clipboard(
    path: &std::path::Path,
    limit: usize,
    payload: ClipPayload,
) -> Result<usize> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(path)?;
    let io = format::context::StreamIo::from_write_seek(super::clipboard::LimitedFile::new(
        file, limit,
    ))?;
    let output = format::output_to_stream(io, path.to_str(), Some("mp4"))?;
    if let Err(err) = export_output(output, payload, true) {
        truncate_file_best_effort(path);
        return Err(err);
    }
    let size = std::fs::metadata(path)?.len() as usize;
    if size > limit {
        truncate_file_best_effort(path);
        anyhow::bail!("Clipboard clip exceeded its RAM reservation ({size} > {limit})");
    }
    Ok(size)
}

fn truncate_file_best_effort(path: &std::path::Path) {
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_len(0));
}

fn add_output_streams(
    output: &mut format::context::Output,
    video: codec::Parameters,
    audio: codec::Parameters,
) -> Result<()> {
    for parameters in [video, audio] {
        let mut stream = output.add_stream(encoder::find(parameters.id()))?;
        if parameters.medium() == ff::media::Type::Video {
            let rate = unsafe { (*parameters.as_ptr()).framerate };
            if rate.num > 0 && rate.den > 0 {
                stream.set_rate(Rational(rate.num, rate.den));
                stream.set_avg_frame_rate(Rational(rate.num, rate.den));
            }
            stream.set_time_base((1, 15360));
        } else {
            stream.set_time_base((1, 48000));
        }
        stream.set_parameters(parameters);
    }
    Ok(())
}

fn write_interleaved_packets(
    output: &mut format::context::Output,
    packets: Vec<Arc<Encoded>>,
    start: i64,
) -> Result<()> {
    for p in packets {
        let mut packet = p.packet.clone();
        let index = usize::from(!p.video);
        packet.set_stream(index);
        packet.set_position(-1);
        packet.set_pts(packet.pts().map(|t| t - start));
        packet.set_dts(packet.dts().map(|t| t - start));
        packet.rescale_ts((1, 1_000_000), output.stream(index).unwrap().time_base());
        packet.write_interleaved(output)?;
    }
    Ok(())
}

fn flush_output_io(output: &mut format::context::Output) -> Result<()> {
    // Surface custom-IO errors, including a reservation exceeded during the trailer.
    unsafe {
        let pb = (*output.as_mut_ptr()).pb;
        if !pb.is_null() {
            ffi::avio_flush(pb);
            check((*pb).error)?;
        }
    }
    Ok(())
}

fn export_output(
    mut output: format::context::Output,
    mut payload: ClipPayload,
    faststart: bool,
) -> Result<()> {
    ensure!(!payload.packets.is_empty(), "No replay packets");
    let start = payload
        .packets
        .iter()
        .filter(|p| p.key)
        .map(|p| p.start)
        .min()
        .context("No replay keyframe")?;
    payload
        .packets
        .sort_by_key(|p| (p.packet.dts().unwrap_or(p.start), !p.video));
    add_output_streams(&mut output, payload.video, payload.audio)?;
    let mut options = ff::Dictionary::new();
    if faststart {
        options.set("movflags", "+faststart");
    }
    output.write_header_with(options)?;
    write_interleaved_packets(&mut output, payload.packets, start)?;
    output.write_trailer()?;
    flush_output_io(&mut output)
}

pub const MP3_BITRATE: usize = 192_000;

fn open_mp3_encoder() -> Result<(encoder::Audio, ff::Codec)> {
    let codec =
        encoder::find_by_name("libmp3lame").context("FFmpeg libmp3lame encoder is unavailable")?;
    let mut mp3 = codec::context::Context::new_with_codec(codec)
        .encoder()
        .audio()?;
    mp3.set_rate(48000);
    mp3.set_channel_layout(ff::ChannelLayout::STEREO);
    mp3.set_format(format::Sample::F32(format::sample::Type::Planar));
    mp3.set_time_base((1, 48000));
    mp3.set_bit_rate(MP3_BITRATE);
    Ok((mp3.open()?, codec))
}

fn drain_mp3_packets(
    mp3: &mut encoder::Audio,
    output: &mut format::context::Output,
    stream_tb: Rational,
) -> Result<()> {
    loop {
        let mut packet = Packet::empty();
        match mp3.receive_packet(&mut packet) {
            Ok(()) => {
                packet.set_stream(0);
                packet.set_position(-1);
                packet.rescale_ts((1, 48000), stream_tb);
                packet.write_interleaved(output)?;
            }
            Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => return Ok(()),
            Err(ff::Error::Eof) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

fn encode_mp3_samples(
    mp3: &mut encoder::Audio,
    output: &mut format::context::Output,
    samples: &[[f32; 2]],
) -> Result<()> {
    let sample_format = format::Sample::F32(format::sample::Type::Planar);
    let frame_size = (mp3.frame_size() as usize).max(1);
    let stream_tb = output.stream(0).unwrap().time_base();
    for (index, chunk) in samples.chunks(frame_size).enumerate() {
        let mut frame = frame::Audio::new(sample_format, chunk.len(), ff::ChannelLayout::STEREO);
        frame.set_rate(48000);
        frame.set_pts(Some((index * frame_size) as i64));
        for channel in 0..2 {
            for (out, input) in frame.plane_mut::<f32>(channel).iter_mut().zip(chunk) {
                *out = input[channel];
            }
        }
        mp3.send_frame(&frame)?;
        drain_mp3_packets(mp3, output, stream_tb)?;
    }
    mp3.send_eof()?;
    drain_mp3_packets(mp3, output, stream_tb)
}

/// Decode replay AAC packets and write `[start, end)` (microseconds, capture
/// clock) as a 48 kHz stereo CBR MP3. Gaps become silence and overlaps are
/// dropped, so the file keeps the original timeline. If less history exists
/// than requested, the file starts at the first decoded sample instead of
/// with leading silence.
pub fn export_audio_mp3(
    file: std::fs::File,
    limit: usize,
    source: AudioExportSource,
) -> Result<f64> {
    ensure!(
        !source.packets.is_empty() && source.window.end > source.window.start,
        "No replay audio"
    );
    let samples = decode_audio_timeline(&source)?;
    ensure!(!samples.is_empty(), "No decodable replay audio");
    let io = format::context::StreamIo::from_write_seek(super::clipboard::LimitedFile::new(
        file, limit,
    ))?;
    let mut output = format::output_to_stream(io, None, Some("mp3"))?;
    let (mut mp3, codec) = open_mp3_encoder()?;
    {
        let mut stream = output.add_stream(codec)?;
        stream.set_parameters(codec::Parameters::from(&mp3));
        stream.set_time_base((1, 48000));
    }
    output.write_header()?;
    encode_mp3_samples(&mut mp3, &mut output, &samples)?;
    output.write_trailer()?;
    flush_output_io(&mut output)?;
    Ok(samples.len() as f64 / 48000.)
}

fn decode_stereo_samples(frame: &frame::Audio) -> Result<Vec<[f32; 2]>> {
    let count = frame.samples();
    ensure!(frame.rate() == 48000, "Unexpected decoded audio rate");
    let channels = frame.channels() as usize;
    ensure!(channels > 0, "Decoded audio has no channels");
    let right = usize::from(channels > 1);
    match frame.format() {
        format::Sample::F32(format::sample::Type::Planar) => Ok(frame
            .plane::<f32>(0)
            .iter()
            .zip(frame.plane::<f32>(right))
            .map(|(l, r)| [*l, *r])
            .collect()),
        format::Sample::F32(format::sample::Type::Packed) => {
            let data: &[f32] = bytemuck::cast_slice(&frame.data(0)[..count * channels * 4]);
            Ok(data
                .chunks_exact(channels)
                .map(|s| [s[0], s[right]])
                .collect())
        }
        format::Sample::I16(format::sample::Type::Packed) => {
            let data: &[i16] = bytemuck::cast_slice(&frame.data(0)[..count * channels * 2]);
            Ok(data
                .chunks_exact(channels)
                .map(|s| [s[0] as f32 / 32768., s[right] as f32 / 32768.])
                .collect())
        }
        other => anyhow::bail!("Unexpected decoded audio format {other:?}"),
    }
}

struct AudioTimelineBuilder {
    window: AudioWindow,
    origin: Option<i64>,
    limit: usize,
    next_pts: Option<i64>,
    output: Vec<[f32; 2]>,
}

impl AudioTimelineBuilder {
    fn new(window: AudioWindow) -> Self {
        Self {
            window,
            origin: None,
            limit: 0,
            next_pts: None,
            output: Vec::new(),
        }
    }

    fn push_frame(&mut self, frame: &frame::Audio) -> Result<()> {
        let count = frame.samples();
        if count == 0 {
            return Ok(());
        }
        let decoded = decode_stereo_samples(frame)?;
        let at = frame
            .pts()
            .or(self.next_pts)
            .context("Decoded audio has no timestamp")?;
        let frame_end = at + count as i64 * 1_000_000 / 48000;
        self.next_pts = Some(frame_end);
        if frame_end <= self.window.start || at >= self.window.end {
            return Ok(());
        }
        let origin = *self.origin.get_or_insert_with(|| {
            let origin = at.max(self.window.start);
            self.limit = ((self.window.end - origin) * 48000 / 1_000_000) as usize;
            origin
        });
        let position = ((at - origin) as f64 * 48000. / 1e6).round() as i64;
        self.append_samples(position, decoded);
        Ok(())
    }

    fn append_samples(&mut self, position: i64, decoded: Vec<[f32; 2]>) {
        for (i, sample) in decoded.into_iter().enumerate() {
            let index = position + i as i64;
            if index < self.output.len() as i64 {
                continue; // Before the clip start, or overlaps earlier audio.
            }
            if index as usize >= self.limit {
                break;
            }
            // Missing packets become silence instead of compressing time.
            self.output.resize(index as usize, [0.; 2]);
            self.output.push(sample);
        }
    }
}

fn decode_audio_timeline(source: &AudioExportSource) -> Result<Vec<[f32; 2]>> {
    let mut decoder = codec::context::Context::from_parameters(source.codec.clone())?
        .decoder()
        .audio()?;
    unsafe {
        // Lets libavcodec keep frame timestamps correct across Opus pre-skip.
        (*decoder.as_mut_ptr()).pkt_timebase = Rational(1, 1_000_000).into();
    }
    let mut builder = AudioTimelineBuilder::new(source.window);
    let mut frame = frame::Audio::empty();
    for p in &source.packets {
        decoder.send_packet(&p.packet)?;
        while decoder.receive_frame(&mut frame).is_ok() {
            builder.push_frame(&frame)?;
        }
    }
    decoder.send_eof()?;
    while decoder.receive_frame(&mut frame).is_ok() {
        builder.push_frame(&frame)?;
    }
    Ok(builder.output)
}

fn coded_size(size: FrameSize) -> FrameSize {
    // NV12/YUV420 requires even dimensions for 2:1 chroma subsampling.
    FrameSize {
        width: size.width.div_ceil(2) * 2,
        height: size.height.div_ceil(2) * 2,
    }
}

fn set_display_crop(parameters: &mut codec::Parameters, size: FrameSize) -> Result<()> {
    unsafe {
        let p = parameters.as_mut_ptr();
        ensure!(
            (*p).width as u32 >= size.width && (*p).height as u32 >= size.height,
            "Invalid display crop"
        );
        let right = (*p).width as u32 - size.width;
        let bottom = (*p).height as u32 - size.height;
        if right == 0 && bottom == 0 {
            return Ok(());
        }
        let data = ffi::av_packet_side_data_new(
            &mut (*p).coded_side_data,
            &mut (*p).nb_coded_side_data,
            ffi::AVPacketSideDataType::AV_PKT_DATA_FRAME_CROPPING,
            16,
            0,
        );
        ensure!(!data.is_null(), "Cannot allocate display crop metadata");
        let bytes = std::slice::from_raw_parts_mut((*data).data, 16);
        for (out, n) in bytes
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip([0, bottom, 0, right])
        {
            out.copy_from_slice(&n.to_le_bytes());
        }
        // Square pixels in the cropped display rectangle.
        (*p).sample_aspect_ratio = ffi::AVRational { num: 1, den: 1 };
    }
    Ok(())
}

unsafe fn build_borrowed_rgba_frame(rgba: &[u8], size: FrameSize) -> Result<frame::Video> {
    // Borrow the already-owned queue storage only for the synchronous swscale call.
    // Refcounted headers avoid swscale copying a non-refcounted RGBA frame;
    // the callback never frees the borrowed Vec.
    unsafe extern "C" fn borrowed_buffer(_: *mut libc::c_void, _: *mut u8) {}
    let mut input = frame::Video::empty();
    input.set_format(format::Pixel::RGBA);
    input.set_width(size.width);
    input.set_height(size.height);
    let source = input.as_mut_ptr();
    (*source).buf[0] = ffi::av_buffer_create(
        rgba.as_ptr().cast_mut(),
        rgba.len(),
        Some(borrowed_buffer),
        ptr::null_mut(),
        ffi::AV_BUFFER_FLAG_READONLY,
    );
    ensure!(
        !(*source).buf[0].is_null(),
        "Cannot reference replay RGBA buffer"
    );
    // OpenGL is bottom-up; negative stride flips without a full RGBA copy.
    (*source).data[0] = rgba
        .as_ptr()
        .add((size.height as usize - 1) * size.width as usize * 4)
        .cast_mut();
    (*source).linesize[0] = -(size.width as i32 * 4);
    Ok(input)
}

fn scale_flipped_rgba(
    scaler: &mut RgbaConverter,
    sw: &mut frame::Video,
    rgba: &[u8],
    size: FrameSize,
) -> Result<()> {
    unsafe {
        let mut input = build_borrowed_rgba_frame(rgba, size)?;
        let mut output = frame::Video::empty();
        check(ffi::av_frame_ref(output.as_mut_ptr(), sw.as_ptr()))?;
        // Convert the visible rectangle into the larger, aligned allocation.
        output.set_width(size.width);
        output.set_height(size.height);
        let result = ffi::sws_scale_frame(scaler.0, output.as_mut_ptr(), input.as_mut_ptr());
        ffi::sws_frame_end(scaler.0);
        check(result).context("RGB conversion failed")?;
    }
    Ok(())
}

fn pad_coded_nv12_edges(sw: &mut frame::Video, size: FrameSize) {
    // Extend edge pixels into coded padding. MP4 clean-aperture metadata removes it
    // on presentation, including odd window dimensions; content is never resized.
    let coded_height = sw.height() as usize;
    let coded_width = sw.width() as usize;
    for plane in 0..2 {
        let stride = sw.stride(plane);
        let (w, h, full_h, unit) = if plane == 0 {
            (size.width as usize, size.height as usize, coded_height, 1)
        } else {
            (
                size.width.div_ceil(2) as usize * 2,
                size.height.div_ceil(2) as usize,
                coded_height / 2,
                2,
            )
        };
        let bytes = sw.data_mut(plane);
        for row in 0..h {
            let start = row * stride;
            for x in w..coded_width {
                bytes[start + x] = bytes[start + w - unit + (x - w) % unit];
            }
        }
        for row in h..full_h {
            bytes.copy_within(
                (h - 1) * stride..(h - 1) * stride + coded_width,
                row * stride,
            );
        }
    }
}

fn convert_rgba(
    scaler: &mut RgbaConverter,
    sw: &mut frame::Video,
    rgba: &[u8],
    size: FrameSize,
) -> Result<()> {
    ensure!(
        size.width > 0
            && size.height > 0
            && rgba.len() == size.width as usize * size.height as usize * 4,
        "Invalid RGBA surface"
    );
    scale_flipped_rgba(scaler, sw, rgba, size)?;
    pad_coded_nv12_edges(sw, size);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_clip_transcodes_to_mp3_with_gaps_preserved_and_bounded_size() {
        ff::init().unwrap();
        let mut audio = AudioEncoder::new().unwrap();
        let mut history = super::super::ring::History::new(60);
        let epoch = 3_000_000i64;
        // History eviction is anchored on video keyframes, as in a real recording.
        let mut key = Packet::copy(&[0; 16]);
        key.set_pts(Some(epoch));
        key.set_dts(Some(epoch));
        key.set_duration(1);
        key.set_flags(ff::packet::Flags::KEY);
        history.push(Encoded::new(key, true), usize::MAX);
        // 20 s of 440 Hz; packets for 10.0–10.5 s are lost.
        for block in 0..1000i64 {
            let at = block * 1024;
            let samples: Vec<[f32; 2]> = (0..1024)
                .map(|i| {
                    let v = (((at + i) as f32 / 48000.) * 440. * std::f32::consts::TAU).sin() * 0.3;
                    [v, v]
                })
                .collect();
            for mut p in audio.encode(&samples, at).unwrap() {
                p.packet.set_pts(p.packet.pts().map(|t| t + epoch));
                p.packet.set_dts(p.packet.dts().map(|t| t + epoch));
                p.start += epoch;
                p.end += epoch;
                let t = p.start - epoch;
                if !(10_000_000..10_500_000).contains(&t) {
                    history.push(p, usize::MAX);
                }
            }
        }
        let crate::replay::ring::AudioClip {
            packets,
            start,
            end,
        } = history
            .audio_clip(crate::replay::ring::AudioClipRequest {
                window: crate::replay::ring::ClipWindow {
                    seconds: 15,
                    requested_end: epoch + 19_000_000,
                },
                preroll_us: 120_000,
            })
            .unwrap();
        assert_eq!(end - start, 15_000_000);
        let temporary = tempfile::NamedTempFile::new().unwrap();
        let limit = 15 * MP3_BITRATE / 8 * 11 / 10 + 256 * 1024;
        let duration = export_audio_mp3(
            temporary.as_file().try_clone().unwrap(),
            limit,
            AudioExportSource {
                codec: audio.parameters(),
                packets: packets.clone(),
                window: AudioWindow { start, end },
            },
        )
        .unwrap();
        assert!((duration - 15.).abs() < 0.01, "duration {duration}");
        let size = temporary.as_file().metadata().unwrap().len() as usize;
        assert!(size > 300_000 && size <= limit, "size {size}");
        // Too small a reservation must fail instead of writing past it.
        let small = tempfile::NamedTempFile::new().unwrap();
        assert!(export_audio_mp3(
            small.as_file().try_clone().unwrap(),
            4096,
            AudioExportSource {
                codec: audio.parameters(),
                packets,
                window: AudioWindow { start, end },
            },
        )
        .is_err());
        assert!(small.as_file().metadata().unwrap().len() <= 4096);

        let mut input = format::input(&temporary.path()).unwrap();
        assert_eq!(input.format().name(), "mp3");
        let stream = input.streams().best(ff::media::Type::Audio).unwrap();
        let index = stream.index();
        assert_eq!(stream.parameters().id(), codec::Id::MP3);
        let mut decoder = codec::context::Context::from_parameters(stream.parameters())
            .unwrap()
            .decoder()
            .audio()
            .unwrap();
        let mut left = Vec::<f32>::new();
        let mut frame = frame::Audio::empty();
        for (s, packet) in input.packets() {
            if s.index() != index {
                continue;
            }
            decoder.send_packet(&packet).unwrap();
            while decoder.receive_frame(&mut frame).is_ok() {
                assert_eq!(frame.rate(), 48000);
                match frame.format() {
                    format::Sample::F32(format::sample::Type::Planar) => {
                        left.extend_from_slice(frame.plane::<f32>(0))
                    }
                    other => panic!("Unexpected MP3 decoder format {other:?}"),
                }
            }
        }
        assert!(
            (left.len() as f64 / 48000. - 15.).abs() < 0.1,
            "decoded {} samples",
            left.len()
        );
        let rms = |range: std::ops::Range<f64>| {
            let window = &left[(range.start * 48000.) as usize..(range.end * 48000.) as usize];
            (window.iter().map(|v| v * v).sum::<f32>() / window.len() as f32).sqrt()
        };
        // Clip covers 4–19 s of the source; the 10.0–10.5 s gap sits at 6.0–6.5 s.
        assert!(rms(1.0..5.5) > 0.15, "audible tone expected");
        assert!(
            rms(7.0..14.0) > 0.15,
            "audio after the gap kept its timeline"
        );
        assert!(rms(6.1..6.4) < 0.02, "lost packets must be silence");
    }
    #[test]
    fn replay_rate_control_options_parse_without_opening_hardware() {
        ff::init().unwrap();
        let options = video_options();
        let encoder = encoder::find_by_name(config::VIDEO_ENCODER).unwrap();
        let mut context = codec::context::Context::new_with_codec(encoder);
        for (key, value) in options.iter() {
            let key = CString::new(key).unwrap();
            let value = CString::new(value).unwrap();
            unsafe {
                check(ffi::av_opt_set(
                    context.as_mut_ptr().cast(),
                    key.as_ptr(),
                    value.as_ptr(),
                    ffi::AV_OPT_SEARCH_CHILDREN,
                ))
                .unwrap();
            }
        }
        unsafe {
            let ctx = &*context.as_ptr();
            assert_eq!(ctx.flags & ffi::AV_CODEC_FLAG_QSCALE as i32, 0);
            assert_eq!(ctx.bit_rate, config::VIDEO_BITRATE as i64);
            assert_eq!(ctx.rc_max_rate, config::VIDEO_MAXRATE as i64);
            assert_eq!(ctx.rc_buffer_size, config::VIDEO_BUFSIZE as i32);
        }
    }
    #[test]
    fn coded_size_preserves_even_resolutions_and_aligns_odd_to_two() {
        assert_eq!(
            coded_size(FrameSize {
                width: 3024,
                height: 2160
            }),
            FrameSize {
                width: 3024,
                height: 2160
            }
        );
        assert_eq!(
            coded_size(FrameSize {
                width: 1920,
                height: 1080
            }),
            FrameSize {
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            coded_size(FrameSize {
                width: 1440,
                height: 1080
            }),
            FrameSize {
                width: 1440,
                height: 1080
            }
        );
        assert_eq!(
            coded_size(FrameSize {
                width: 63,
                height: 47
            }),
            FrameSize {
                width: 64,
                height: 48
            }
        );
        assert_eq!(
            coded_size(FrameSize {
                width: 1441,
                height: 1079
            }),
            FrameSize {
                width: 1442,
                height: 1080
            }
        );
    }
    #[test]
    fn parallel_conversion_matches_original_pixels_including_chroma_and_odd_sizes() {
        for (w, h) in [(63, 47), (321, 241), (3024, 2160)] {
            let size = FrameSize {
                width: w,
                height: h,
            };
            let coded = coded_size(size);
            let rgba: Vec<u8> = (0..w as usize * h as usize * 4)
                .map(|i| ((i * 37 + i / 17) % 256) as u8)
                .collect();
            let mut reference = frame::Video::new(format::Pixel::NV12, coded.width, coded.height);
            let mut original = ff::software::scaling::context::Context::get(
                format::Pixel::RGBA,
                w,
                h,
                format::Pixel::NV12,
                w,
                h,
                ff::software::scaling::flag::Flags::BILINEAR,
            )
            .unwrap();
            unsafe {
                let coeff = ffi::sws_getCoefficients(ffi::SWS_CS_ITU709);
                check(ffi::sws_setColorspaceDetails(
                    original.as_mut_ptr(),
                    coeff,
                    1,
                    coeff,
                    0,
                    0,
                    1 << 16,
                    1 << 16,
                ))
                .unwrap();
                let source = [
                    rgba.as_ptr().add((h as usize - 1) * w as usize * 4),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                ];
                let stride = [-(w as i32 * 4), 0, 0, 0];
                let out = reference.as_mut_ptr();
                assert_eq!(
                    ffi::sws_scale(
                        original.as_mut_ptr(),
                        source.as_ptr(),
                        stride.as_ptr(),
                        0,
                        h as i32,
                        (*out).data.as_ptr(),
                        (*out).linesize.as_ptr()
                    ),
                    h as i32
                );
            }
            for threads in [1, 2, 4] {
                let mut converter = RgbaConverter::new(size, threads).unwrap();
                let mut output = frame::Video::new(format::Pixel::NV12, coded.width, coded.height);
                // Reuse the same converter and output buffer, as the worker does.
                for _ in 0..2 {
                    convert_rgba(&mut converter, &mut output, &rgba, size).unwrap();
                    assert!(
                        unsafe { ffi::av_frame_is_writable(output.as_mut_ptr()) } > 0,
                        "Conversion retained output references and would force a copy next frame"
                    );
                    for plane in 0..2 {
                        let width = if plane == 0 {
                            w as usize
                        } else {
                            w.div_ceil(2) as usize * 2
                        };
                        let height = if plane == 0 {
                            h as usize
                        } else {
                            h.div_ceil(2) as usize
                        };
                        for row in 0..height {
                            let expected =
                                &reference.data(plane)[row * reference.stride(plane)..][..width];
                            let actual = &output.data(plane)[row * output.stride(plane)..][..width];
                            assert_eq!(
                                actual, expected,
                                "{w}x{h}, {threads} threads, plane {plane}, row {row}"
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn bottom_up_rgba_is_flipped_and_padded_without_scaling() {
        ff::init().unwrap();
        let size = FrameSize {
            width: 63,
            height: 47,
        };
        let (w, h) = (size.width, size.height);
        let coded = coded_size(size);
        let mut rgba = vec![0u8; w as usize * h as usize * 4];
        // GL's bottom row is white, top row black.
        for y in 0..h as usize {
            for x in 0..w as usize {
                let value = if y < h as usize / 2 { 255 } else { 0 };
                rgba[(y * w as usize + x) * 4..(y * w as usize + x) * 4 + 4]
                    .copy_from_slice(&[value, value, value, 255]);
            }
        }
        let mut scaler = RgbaConverter::new(size, 2).unwrap();
        let mut output = frame::Video::new(format::Pixel::NV12, coded.width, coded.height);
        convert_rgba(&mut scaler, &mut output, &rgba, size).unwrap();
        let stride = output.stride(0);
        let luma = output.data(0);
        assert!(luma[0] < 25);
        assert!(luma[(h as usize - 1) * stride] > 225);
        assert_eq!(luma[62], luma[63]);
        assert_eq!(luma[(h as usize - 1) * stride], luma[h as usize * stride]);
    }

    /// A fully local media test: software-generated video fixtures exercise the
    /// actual history/export/Opus path without a display, GPU or capture device.
    #[test]
    fn exported_replay_demuxes_decodes_and_preserves_timing_and_crop() {
        for codec in ["libx264", "libx265", "libaom-av1"] {
            export_fixture(false, codec, false);
        }
    }

    #[test]
    #[ignore = "Local CPU-only conversion benchmark; no GPU or capture device"]
    fn benchmark_replay_conversion() {
        let size = FrameSize {
            width: 3024,
            height: 2160,
        };
        let (w, h) = (size.width, size.height);
        let rgba: Vec<u8> = (0..w as usize * h as usize * 4)
            .map(|i| (i % 251) as u8)
            .collect();
        let coded = coded_size(size);
        let mut out = frame::Video::new(format::Pixel::NV12, coded.width, coded.height);
        for threads in [1, 2, 4] {
            let mut scaler = RgbaConverter::new(size, threads).unwrap();
            let mut times = Vec::new();
            for i in 0..130 {
                let start = std::time::Instant::now();
                convert_rgba(&mut scaler, &mut out, &rgba, size).unwrap();
                if i >= 10 {
                    times.push(start.elapsed().as_secs_f64() * 1000.);
                }
            }
            times.sort_by(f64::total_cmp);
            eprintln!(
                "Replay CPU conversion {w}x{h}, {threads} threads: mean {:.2} ms, p95 {:.2} ms",
                times.iter().sum::<f64>() / times.len() as f64,
                times[times.len() * 95 / 100]
            );
        }
    }
    #[test]
    fn exported_replay_keeps_audio_and_video_before_and_after_dropped_frame_bursts() {
        for codec in ["libx264", "libx265", "libaom-av1"] {
            export_fixture(true, codec, false);
        }
    }
    #[test]
    fn exported_replay_preserves_subframe_timestamps_without_speeding_up_catchup() {
        for codec in ["libx264", "libx265", "libaom-av1"] {
            export_fixture(false, codec, true);
        }
    }
    fn export_fixture(drop_frames: bool, codec_name: &str, jitter: bool) {
        ff::init().unwrap();
        let codec = encoder::find_by_name(codec_name)
            .expect("Synthetic MP4 fixtures need software H.264/HEVC/AV1 encoders");
        let expected_codec = codec.id();
        let mut video = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        video.set_width(64);
        video.set_height(48);
        video.set_format(format::Pixel::YUV420P);
        video.set_time_base((1, 1_000_000));
        video.set_frame_rate(Some(Rational(30, 1)));
        video.set_gop(15);
        video.set_flags(codec::Flags::GLOBAL_HEADER);
        video.set_max_b_frames(0);
        video.set_threading(codec::threading::Config {
            count: 1,
            ..Default::default()
        });
        let mut options = ff::Dictionary::new();
        match codec_name {
            "libx264" => {
                options.set("preset", "ultrafast");
                options.set("tune", "zerolatency");
                options.set("qp", "0");
            }
            "libx265" => {
                options.set("preset", "ultrafast");
                options.set("tune", "zerolatency");
                options.set(
                    "x265-params",
                    "lossless=1:pools=none:frame-threads=1:log-level=error",
                );
            }
            "libaom-av1" => {
                options.set("cpu-used", "8");
                options.set("usage", "realtime");
                options.set("lag-in-frames", "0");
                options.set("crf", "0");
            }
            _ => unreachable!(),
        }
        let mut video = video.open_with(options).unwrap();
        let mut audio = AudioEncoder::new().unwrap();
        let mut history = super::super::ring::History::new(10);
        let epoch = 4_000_000i64;
        let mut schedule = super::super::worker::VideoSchedule::new(epoch);
        let mut audio_samples_emitted = 0i64;
        for tick in 0..90 {
            let missing = drop_frames
                && (tick == 6
                    || (13..16).contains(&tick)
                    || (19..28).contains(&tick)
                    || (30..70).contains(&tick));
            if !missing {
                let at = epoch + tick * 1_000_000 / 30
                    - if jitter && tick % 2 == 1 { 24_000 } else { 0 };
                let output = schedule.accept(at).unwrap();
                let pts = output.pts;
                let key = output.key;
                let mut f = frame::Video::new(format::Pixel::YUV420P, 64, 48);
                f.data_mut(0).fill(if tick < 45 { 40 } else { 180 });
                f.data_mut(1).fill(128);
                f.data_mut(2).fill(128);
                f.set_pts(Some(pts));
                f.set_kind(if key {
                    ff::picture::Type::I
                } else {
                    ff::picture::Type::None
                });
                video.send_frame(&f).unwrap();
                let mut p = Packet::empty();
                while video.receive_packet(&mut p).is_ok() {
                    p.set_duration(1_000_000 / 30);
                    history.push(Encoded::new(p, true), 10_000_000);
                    p = Packet::empty();
                }
            }
            let target_samples = ((tick + 1) * 48_000 + 29) / 30;
            while audio_samples_emitted + super::config::AUDIO_FRAME_SIZE as i64 <= target_samples {
                let audio_block_at = audio_samples_emitted;
                let samples: Vec<[f32; 2]> = (0..super::config::AUDIO_FRAME_SIZE)
                    .map(|i| {
                        let v = (((audio_block_at + i as i64) as f32 / 48000.)
                            * 440.
                            * std::f32::consts::TAU)
                            .sin()
                            * 0.2;
                        [v, v]
                    })
                    .collect();
                for mut p in audio.encode(&samples, audio_block_at).unwrap() {
                    p.packet.set_pts(p.packet.pts().map(|t| t + epoch));
                    p.packet.set_dts(p.packet.dts().map(|t| t + epoch));
                    p.start += epoch;
                    p.end += epoch;
                    history.push(p, 10_000_000);
                }
                audio_samples_emitted += super::config::AUDIO_FRAME_SIZE as i64;
            }
        }
        let clip = history
            .clip(crate::replay::ring::ClipWindow {
                seconds: if drop_frames { 3 } else { 2 },
                requested_end: epoch + 2_900_000,
            })
            .unwrap();
        let expected_frames = clip.iter().filter(|p| p.video).count();
        if drop_frames {
            assert_eq!(
                clip[0].start, epoch,
                "Earlier history must survive multiple gaps"
            );
            assert!(clip
                .iter()
                .filter(|p| p.video)
                .any(|p| p.packet.duration() > 1_000_000));
            assert_eq!(
                clip.iter().filter(|p| p.video).count(),
                34,
                "Encode only received frames before the cutoff"
            );
        }
        let mut vp = codec::Parameters::from(&video);
        set_display_crop(
            &mut vp,
            FrameSize {
                width: 63,
                height: 47,
            },
        )
        .unwrap();
        let expected_start = clip[0].start;
        let expected_intervals: Vec<_> = clip
            .iter()
            .filter(|p| p.video)
            .map(|p| {
                (
                    (p.start - expected_start) as f64 / 1e6,
                    p.packet.duration() as f64 / 1e6,
                )
            })
            .collect();
        let expected_duration = clip.iter().map(|p| p.end).max().unwrap() - expected_start;
        // Production saves use a temporary suffix before publishing .mp4.
        // The explicit muxer must work independently of the filename extension.
        let path = std::env::temp_dir().join(format!(
            "michadame-replay-test-{}-{}.partial",
            std::process::id(),
            super::super::now_us()
        ));
        let payload = ClipPayload {
            video: vp.clone(),
            audio: audio.parameters(),
            packets: clip.clone(),
        };
        export(&path, payload.clone()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // Exercise the actual bounded clipboard muxer without touching any clipboard.
        let temporary = tempfile::NamedTempFile::new_in("/tmp").unwrap();
        export_clipboard(temporary.path(), bytes.len() + 1024, payload.clone()).unwrap();
        assert_eq!(
            std::fs::read(temporary.path()).unwrap(),
            bytes,
            "Clipboard and disk export must preserve identical A/V, timestamps and crop"
        );
        let too_small = tempfile::NamedTempFile::new_in("/tmp").unwrap();
        assert!(export_clipboard(too_small.path(), 128, payload).is_err());
        assert!(too_small.as_file().metadata().unwrap().len() <= 128);
        assert_eq!(
            &bytes[4..8],
            b"ftyp",
            "Must write an MP4 container, not just rename Matroska"
        );
        let moov_pos = bytes
            .windows(4)
            .position(|w| w == b"moov")
            .expect("must have moov");
        let mdat_pos = bytes
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("must have mdat");
        assert!(
            moov_pos < mdat_pos,
            "moov box must precede mdat box (+faststart)"
        );
        let mut input = format::input(&path).unwrap();
        assert_eq!(input.nb_streams(), 2);
        let vs = input.streams().best(ff::media::Type::Video).unwrap();
        let vi = vs.index();
        let vtb = vs.time_base();
        let parameters = vs.parameters();
        assert_eq!(parameters.id(), expected_codec);
        unsafe {
            let p = parameters.as_ptr();
            let crop = ffi::av_packet_side_data_get(
                (*p).coded_side_data,
                (*p).nb_coded_side_data,
                ffi::AVPacketSideDataType::AV_PKT_DATA_FRAME_CROPPING,
            );
            assert!(!crop.is_null(), "MP4 must preserve crop metadata");
            let crop = std::slice::from_raw_parts((*crop).data, 16);
            assert_eq!(&crop[4..8], &1u32.to_le_bytes());
            assert_eq!(&crop[12..16], &1u32.to_le_bytes());
        }
        let mut vd = codec::context::Context::from_parameters(parameters)
            .unwrap()
            .decoder()
            .video()
            .unwrap();
        let audio_stream = input.streams().best(ff::media::Type::Audio).unwrap();
        let ai = audio_stream.index();
        let atb = audio_stream.time_base();
        assert_eq!(audio_stream.parameters().id(), codec::Id::AAC);
        let mut ad = codec::context::Context::from_parameters(audio_stream.parameters())
            .unwrap()
            .decoder()
            .audio()
            .unwrap();
        unsafe {
            (*ad.as_mut_ptr()).pkt_timebase = atb.into();
        }
        let mut video_frames = 0;
        let mut audio_samples = 0;
        let mut first_v = None;
        let mut first_a = None;
        let mut intervals = Vec::new();
        let mut audio_end = 0f64;
        for (stream, packet) in input.packets() {
            if stream.index() == vi {
                let expected = expected_intervals[intervals.len()];
                assert!(
                    (packet.pts().unwrap() as f64 * f64::from(vtb) - expected.0).abs() < 0.000002
                );
                assert!((packet.duration() as f64 * f64::from(vtb) - expected.1).abs() < 0.000002);
                intervals.push((
                    packet.pts().unwrap() as f64 * f64::from(vtb),
                    packet.duration() as f64 * f64::from(vtb),
                ));
                vd.send_packet(&packet).unwrap();
                let mut f = frame::Video::empty();
                while vd.receive_frame(&mut f).is_ok() {
                    video_frames += 1;
                    first_v.get_or_insert(f.timestamp().unwrap_or(0) as f64 * f64::from(vtb));
                    assert!(f.data(0)[0] < 60 || f.data(0)[0] > 160);
                    if drop_frames {
                        let elapsed = f.timestamp().unwrap() as f64 * f64::from(vtb);
                        assert_eq!(
                            f.data(0)[0],
                            if elapsed < 2.3 { 40 } else { 180 },
                            "Recovered picture appeared at the wrong time"
                        );
                    }
                }
            } else if stream.index() == ai {
                ad.send_packet(&packet).unwrap();
                let mut f = frame::Audio::empty();
                while ad.receive_frame(&mut f).is_ok() {
                    first_a.get_or_insert(f.timestamp().unwrap_or(0) as f64 * f64::from(atb));
                    audio_samples += f.samples();
                    audio_end = f.timestamp().unwrap_or(0) as f64 * f64::from(atb)
                        + f.samples() as f64 / f.rate() as f64;
                }
            }
        }
        assert_eq!(video_frames, expected_frames);
        if drop_frames {
            assert!(
                intervals.iter().any(|(_, duration)| *duration > 1.),
                "Held-frame duration lost during muxing"
            );
            for pair in intervals.windows(2) {
                assert!(
                    (pair[0].0 + pair[0].1 - pair[1].0).abs() < 0.002,
                    "Gap or overlap in recovered video timeline"
                );
            }
            assert!(intervals[0].0 < 0.01);
            assert!(
                intervals.last().unwrap().0 > 2.8,
                "Did not resume after the video stall"
            );
        }
        assert!(audio_samples > 48000);
        let last_video = intervals.last().unwrap();
        assert!(
            (last_video.0 + last_video.1 - audio_end).abs() < 0.03,
            "Audio/video ends drifted after recovery"
        );
        assert!(
            (first_v.unwrap() - first_a.unwrap()).abs() < 0.03,
            "Audio/video start differs by >30ms"
        );
        assert!(
            (input.duration() - expected_duration).abs() < 50_000,
            "Export duration changed"
        );
        drop(input);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn remux_mp4_without_faststart_skips_second_pass_and_produces_playable_mp4() {
        ff::init().unwrap();
        let codec = encoder::find_by_name("libx264")
            .expect("Synthetic MP4 fixture needs software libx264 encoder");
        let mut video = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        video.set_width(64);
        video.set_height(48);
        video.set_format(format::Pixel::YUV420P);
        video.set_time_base((1, 1_000_000));
        video.set_frame_rate(Some(Rational(30, 1)));
        video.set_gop(15);
        video.set_flags(codec::Flags::GLOBAL_HEADER);
        video.set_max_b_frames(0);
        let mut opts = ff::Dictionary::new();
        opts.set("preset", "ultrafast");
        opts.set("tune", "zerolatency");
        let mut video = video.open_with(opts).unwrap();
        let mut audio = AudioEncoder::new().unwrap();

        let mut history = super::super::ring::History::new(10);
        let epoch = 1_000_000i64;
        for tick in 0..30i64 {
            let pts = epoch + tick * 1_000_000 / 30;
            let mut f = frame::Video::new(format::Pixel::YUV420P, 64, 48);
            f.data_mut(0).fill(90);
            f.data_mut(1).fill(128);
            f.data_mut(2).fill(128);
            f.set_pts(Some(pts));
            f.set_kind(if tick % 15 == 0 {
                ff::picture::Type::I
            } else {
                ff::picture::Type::None
            });
            video.send_frame(&f).unwrap();
            let mut p = Packet::empty();
            while video.receive_packet(&mut p).is_ok() {
                p.set_duration(1_000_000 / 30);
                history.push(Encoded::new(p, true), usize::MAX);
                p = Packet::empty();
            }
        }
        for block in 0..48i64 {
            let at = block * 1024;
            let samples = vec![[0.1f32, -0.1f32]; super::config::AUDIO_FRAME_SIZE];
            for mut p in audio.encode(&samples, at).unwrap() {
                p.packet.set_pts(p.packet.pts().map(|t| t + epoch));
                p.packet.set_dts(p.packet.dts().map(|t| t + epoch));
                p.start += epoch;
                p.end += epoch;
                history.push(p, usize::MAX);
            }
        }

        let clip = history
            .clip(crate::replay::ring::ClipWindow {
                seconds: 1,
                requested_end: epoch + 1_000_000,
            })
            .unwrap();
        let expected_video_packets = clip.iter().filter(|p| p.video).count();
        let preview_tmp = tempfile::Builder::new()
            .prefix("michadame-faststart-off-")
            .suffix(".mp4")
            .tempfile()
            .unwrap();

        remux_mp4(
            preview_tmp.path(),
            ClipPayload {
                video: codec::Parameters::from(&video),
                audio: audio.parameters(),
                packets: clip,
            },
            false,
        )
        .unwrap();

        let bytes = std::fs::read(preview_tmp.path()).unwrap();
        assert_eq!(&bytes[4..8], b"ftyp");
        let moov_pos = bytes
            .windows(4)
            .position(|w| w == b"moov")
            .expect("MP4 must contain moov box");
        let mdat_pos = bytes
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("MP4 must contain mdat box");
        assert!(
            mdat_pos < moov_pos,
            "faststart=false must leave mdat before moov without rewriting the file"
        );

        let mut input = format::input(preview_tmp.path()).unwrap();
        assert_eq!(input.nb_streams(), 2);
        let vs = input.streams().best(ff::media::Type::Video).unwrap();
        let vi = vs.index();
        let mut vd = codec::context::Context::from_parameters(vs.parameters())
            .unwrap()
            .decoder()
            .video()
            .unwrap();
        let as_stream = input.streams().best(ff::media::Type::Audio).unwrap();
        let ai = as_stream.index();
        let mut ad = codec::context::Context::from_parameters(as_stream.parameters())
            .unwrap()
            .decoder()
            .audio()
            .unwrap();

        let mut decoded_video_frames = 0usize;
        let mut decoded_audio_samples = 0usize;
        for (stream, pkt) in input.packets() {
            if stream.index() == vi {
                vd.send_packet(&pkt).unwrap();
                let mut vf = frame::Video::empty();
                while vd.receive_frame(&mut vf).is_ok() {
                    decoded_video_frames += 1;
                }
            } else if stream.index() == ai {
                ad.send_packet(&pkt).unwrap();
                let mut af = frame::Audio::empty();
                while ad.receive_frame(&mut af).is_ok() {
                    decoded_audio_samples += af.samples();
                }
            }
        }
        vd.send_eof().unwrap();
        let mut vf = frame::Video::empty();
        while vd.receive_frame(&mut vf).is_ok() {
            decoded_video_frames += 1;
        }
        ad.send_eof().unwrap();
        let mut af = frame::Audio::empty();
        while ad.receive_frame(&mut af).is_ok() {
            decoded_audio_samples += af.samples();
        }

        assert_eq!(decoded_video_frames, expected_video_packets);
        assert!(decoded_audio_samples > 0);
    }

    #[test]
    fn drain_video_encoder_flushes_delayed_frames_and_is_idempotent() {
        ff::init().unwrap();
        let codec = encoder::find_by_name("libx264")
            .expect("Software libx264 encoder required for drain unit test");
        let mut video = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        video.set_width(64);
        video.set_height(48);
        video.set_format(format::Pixel::YUV420P);
        video.set_time_base((1, 1_000_000));
        video.set_frame_rate(Some(Rational(30, 1)));
        video.set_gop(30);
        video.set_max_b_frames(0);
        let mut opts = ff::Dictionary::new();
        opts.set("preset", "ultrafast");
        opts.set("rc-lookahead", "4");
        let mut encoder = video.open_with(opts).unwrap();

        let mut received_before_drain = 0usize;
        for i in 0..4i64 {
            let mut f = frame::Video::new(format::Pixel::YUV420P, 64, 48);
            f.data_mut(0).fill(40 + i as u8 * 20);
            f.data_mut(1).fill(128);
            f.data_mut(2).fill(128);
            f.set_pts(Some(i * 33_333));
            encoder.send_frame(&f).unwrap();
            let mut pkt = Packet::empty();
            while encoder.receive_packet(&mut pkt).is_ok() {
                received_before_drain += 1;
            }
        }
        assert!(
            received_before_drain < 4,
            "Expected buffered delayed frames before drain"
        );

        let drained = drain_video_encoder(&mut encoder);
        assert_eq!(
            received_before_drain + drained,
            4,
            "Draining must flush every in-flight frame"
        );
        assert_eq!(
            drain_video_encoder(&mut encoder),
            0,
            "Draining an already-flushed encoder must be a safe no-op"
        );
    }
}
