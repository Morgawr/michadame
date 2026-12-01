use std::ptr;

use ffmpeg_next::sys::{
    av_buffer_ref, av_buffer_unref, av_frame_copy_props, av_frame_move_ref, av_frame_unref,
    av_hwdevice_ctx_create, av_hwframe_transfer_data, av_pix_fmt_desc_get, avcodec_get_hw_config,
    AVBufferRef, AVCodecContext, AVHWDeviceType, AVPixelFormat,
    AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX, AV_PIX_FMT_FLAG_HWACCEL,
};

const MAX_STARTUP_FALLBACK_PACKETS: usize = 32;

const HW_DEVICE_CANDIDATES: &[(AVHWDeviceType, &str)] = &[
    (AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, "VAAPI"),
    (AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, "NVDEC"),
    (AVHWDeviceType::AV_HWDEVICE_TYPE_DRM, "DRM"),
];

/// Returns `true` if `codec_id` is compressed video eligible for GPU hardware decoding,
/// skipping uncompressed V4L2/raw formats (`RAWVIDEO`, etc.).
pub fn is_hwdec_eligible_codec(codec_id: ffmpeg_next::codec::Id) -> bool {
    matches!(
        codec_id,
        ffmpeg_next::codec::Id::H264
            | ffmpeg_next::codec::Id::HEVC
            | ffmpeg_next::codec::Id::AV1
            | ffmpeg_next::codec::Id::VP9
            | ffmpeg_next::codec::Id::VP8
            | ffmpeg_next::codec::Id::MPEG2VIDEO
            | ffmpeg_next::codec::Id::VC1
            | ffmpeg_next::codec::Id::MJPEG
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeAcceleration {
    HardwarePreferred,
    SoftwareOnly,
}

impl DecodeAcceleration {
    fn from_allow_hwdec(allow_hwdec: bool) -> Self {
        if allow_hwdec {
            Self::HardwarePreferred
        } else {
            Self::SoftwareOnly
        }
    }

    fn allows_hardware(self) -> bool {
        matches!(self, Self::HardwarePreferred)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LatencyMode {
    Standard,
    #[cfg(feature = "ps5-remote-play")]
    LowDelay,
}

impl LatencyMode {
    fn is_low_delay(self) -> bool {
        match self {
            Self::Standard => false,
            #[cfg(feature = "ps5-remote-play")]
            Self::LowDelay => true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DecoderOpenOptions {
    acceleration: DecodeAcceleration,
    latency: LatencyMode,
}

#[derive(Debug, Clone, Copy)]
struct HardwareBackendCandidate {
    dev_type: AVHWDeviceType,
    backend_name: &'static str,
}

struct HardwareResources {
    hw_device_ctx: *mut AVBufferRef,
    hw_pix_fmt: AVPixelFormat,
    opaque_pix_fmt: *mut AVPixelFormat,
    backend_name: &'static str,
}

unsafe fn find_target_pix_fmt(
    target_hw_fmt: AVPixelFormat,
    pix_fmts: *const AVPixelFormat,
) -> Option<AVPixelFormat> {
    if target_hw_fmt == AVPixelFormat::AV_PIX_FMT_NONE {
        return None;
    }
    let mut idx = 0usize;
    loop {
        let candidate = unsafe { *pix_fmts.add(idx) };
        if candidate == AVPixelFormat::AV_PIX_FMT_NONE {
            return None;
        }
        if candidate == target_hw_fmt {
            return Some(candidate);
        }
        idx += 1;
    }
}

unsafe fn find_first_software_pix_fmt(pix_fmts: *const AVPixelFormat) -> Option<AVPixelFormat> {
    let mut idx = 0usize;
    loop {
        let candidate = unsafe { *pix_fmts.add(idx) };
        if candidate == AVPixelFormat::AV_PIX_FMT_NONE {
            return None;
        }
        let desc = unsafe { av_pix_fmt_desc_get(candidate) };
        if !desc.is_null() && (unsafe { (*desc).flags } & (AV_PIX_FMT_FLAG_HWACCEL as u64)) == 0 {
            return Some(candidate);
        }
        idx += 1;
    }
}

unsafe fn select_hw_or_sw_format(
    target_hw_fmt: AVPixelFormat,
    pix_fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    if pix_fmts.is_null() {
        return AVPixelFormat::AV_PIX_FMT_NONE;
    }
    if let Some(hw_fmt) = unsafe { find_target_pix_fmt(target_hw_fmt, pix_fmts) } {
        return hw_fmt;
    }
    if let Some(sw_fmt) = unsafe { find_first_software_pix_fmt(pix_fmts) } {
        return sw_fmt;
    }
    unsafe { *pix_fmts }
}

unsafe extern "C" fn get_hw_format(
    ctx: *mut AVCodecContext,
    pix_fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    let target_hw_fmt = if !ctx.is_null() && !unsafe { (*ctx).opaque }.is_null() {
        unsafe { *((*ctx).opaque as *const AVPixelFormat) }
    } else {
        AVPixelFormat::AV_PIX_FMT_NONE
    };
    unsafe { select_hw_or_sw_format(target_hw_fmt, pix_fmts) }
}

fn find_hw_pix_fmt(
    codec_ptr: *const ffmpeg_next::sys::AVCodec,
    dev_type: AVHWDeviceType,
) -> Option<AVPixelFormat> {
    let mut cfg_idx: libc::c_int = 0;
    loop {
        let hw_cfg = unsafe { avcodec_get_hw_config(codec_ptr, cfg_idx) };
        if hw_cfg.is_null() {
            return None;
        }
        let methods = unsafe { (*hw_cfg).methods as u32 };
        let cfg_dev_type = unsafe { (*hw_cfg).device_type };
        if (methods & (AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as u32)) != 0
            && cfg_dev_type == dev_type
        {
            let pix_fmt = unsafe { (*hw_cfg).pix_fmt };
            return (pix_fmt != AVPixelFormat::AV_PIX_FMT_NONE).then_some(pix_fmt);
        }
        cfg_idx += 1;
    }
}

fn create_hw_device_ctx(dev_type: AVHWDeviceType) -> Option<*mut AVBufferRef> {
    let mut hw_device_ctx: *mut AVBufferRef = ptr::null_mut();
    let create_ret = unsafe {
        av_hwdevice_ctx_create(
            &mut hw_device_ctx,
            dev_type,
            ptr::null(),
            ptr::null_mut(),
            0,
        )
    };
    if create_ret >= 0 && !hw_device_ctx.is_null() {
        return Some(hw_device_ctx);
    }
    if !hw_device_ctx.is_null() {
        unsafe { av_buffer_unref(&mut hw_device_ctx) };
    }
    None
}

fn configure_hw_codec_context(
    ctx: &mut ffmpeg_next::codec::context::Context,
    resources: &HardwareResources,
    latency: LatencyMode,
) -> bool {
    let ctx_hw_ref = unsafe { av_buffer_ref(resources.hw_device_ctx) };
    if ctx_hw_ref.is_null() {
        return false;
    }
    unsafe {
        let ctx_ptr = ctx.as_mut_ptr();
        (*ctx_ptr).opaque = resources.opaque_pix_fmt as *mut libc::c_void;
        (*ctx_ptr).get_format = Some(get_hw_format);
        (*ctx_ptr).hw_device_ctx = ctx_hw_ref;
        (*ctx_ptr).thread_count = 1;
        if latency.is_low_delay() {
            (*ctx_ptr).flags |= ffmpeg_next::sys::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
        }
    }
    true
}

/// Video decoder session wrapping `ffmpeg_next::decoder::Video` with optional VAAPI / NVDEC / DRM
/// hardware acceleration and automatic runtime fallback to CPU software decoding.
pub struct VideoDecoderSession {
    decoder: Option<ffmpeg_next::decoder::Video>,
    hw_device_ctx: *mut AVBufferRef,
    hw_pix_fmt: AVPixelFormat,
    opaque_pix_fmt: *mut AVPixelFormat,
    raw_decoded: ffmpeg_next::frame::Video,
    sw_transfer_frame: ffmpeg_next::frame::Video,
    hw_backend_name: Option<&'static str>,
    saved_params: ffmpeg_next::codec::Parameters,
    latency: LatencyMode,
    confirmed_working: bool,
    saw_eof: bool,
    startup_packets: Vec<ffmpeg_next::Packet>,
    #[cfg(test)]
    sim_fail_on_send: bool,
    #[cfg(test)]
    sim_fail_on_transfer: bool,
}

// SAFETY: `VideoDecoderSession` exclusively owns its `AVCodecContext`, `AVBufferRef` hardware
// device handle, heap-allocated `opaque_pix_fmt`, and internal `AVFrame`s, and is only accessed
// via `&mut self` on a single decoding thread at a time.
unsafe impl Send for VideoDecoderSession {}

impl VideoDecoderSession {
    pub fn open(
        params: ffmpeg_next::codec::Parameters,
        allow_hwdec: bool,
    ) -> Result<Self, ffmpeg_next::Error> {
        Self::open_internal(
            params,
            DecoderOpenOptions {
                acceleration: DecodeAcceleration::from_allow_hwdec(allow_hwdec),
                latency: LatencyMode::Standard,
            },
        )
    }

    /// Opens a raw Annex-B video decoder (e.g. H.264 / HEVC for PS5 Remote Play) configured
    /// for low-latency decoding with optional VAAPI / NVDEC / DRM hardware acceleration.
    #[cfg(feature = "ps5-remote-play")]
    pub fn open_raw_codec_low_latency(
        codec_id: ffmpeg_next::codec::Id,
        allow_hwdec: bool,
    ) -> Result<Self, ffmpeg_next::Error> {
        let mut params = ffmpeg_next::codec::Parameters::new();
        unsafe {
            let p = params.as_mut_ptr();
            (*p).codec_type = ffmpeg_next::sys::AVMediaType::AVMEDIA_TYPE_VIDEO;
            (*p).codec_id = codec_id.into();
        }
        Self::open_internal(
            params,
            DecoderOpenOptions {
                acceleration: DecodeAcceleration::from_allow_hwdec(allow_hwdec),
                latency: LatencyMode::LowDelay,
            },
        )
    }

    fn new_software_session(
        decoder: ffmpeg_next::decoder::Video,
        saved_params: ffmpeg_next::codec::Parameters,
        latency: LatencyMode,
    ) -> Self {
        Self {
            decoder: Some(decoder),
            hw_device_ctx: ptr::null_mut(),
            hw_pix_fmt: AVPixelFormat::AV_PIX_FMT_NONE,
            opaque_pix_fmt: ptr::null_mut(),
            raw_decoded: ffmpeg_next::frame::Video::empty(),
            sw_transfer_frame: ffmpeg_next::frame::Video::empty(),
            hw_backend_name: None,
            saved_params,
            latency,
            confirmed_working: true,
            saw_eof: false,
            startup_packets: Vec::new(),
            #[cfg(test)]
            sim_fail_on_send: false,
            #[cfg(test)]
            sim_fail_on_transfer: false,
        }
    }

    fn new_hardware_session(
        decoder: ffmpeg_next::decoder::Video,
        resources: HardwareResources,
        saved_params: ffmpeg_next::codec::Parameters,
        latency: LatencyMode,
    ) -> Self {
        Self {
            decoder: Some(decoder),
            hw_device_ctx: resources.hw_device_ctx,
            hw_pix_fmt: resources.hw_pix_fmt,
            opaque_pix_fmt: resources.opaque_pix_fmt,
            raw_decoded: ffmpeg_next::frame::Video::empty(),
            sw_transfer_frame: ffmpeg_next::frame::Video::empty(),
            hw_backend_name: Some(resources.backend_name),
            saved_params,
            latency,
            confirmed_working: false,
            saw_eof: false,
            startup_packets: Vec::new(),
            #[cfg(test)]
            sim_fail_on_send: false,
            #[cfg(test)]
            sim_fail_on_transfer: false,
        }
    }

    fn open_internal(
        params: ffmpeg_next::codec::Parameters,
        options: DecoderOpenOptions,
    ) -> Result<Self, ffmpeg_next::Error> {
        let codec_id = params.id();
        if options.acceleration.allows_hardware() && is_hwdec_eligible_codec(codec_id) {
            if let Some(hw_session) =
                Self::try_open_hardware(params.clone(), codec_id, options.latency)
            {
                return Ok(hw_session);
            }
        }

        let decoder = Self::open_software_decoder(params.clone(), options.latency)?;
        Ok(Self::new_software_session(decoder, params, options.latency))
    }

    fn open_software_decoder(
        params: ffmpeg_next::codec::Parameters,
        latency: LatencyMode,
    ) -> Result<ffmpeg_next::decoder::Video, ffmpeg_next::Error> {
        let mut ctx = ffmpeg_next::codec::context::Context::from_parameters(params)?;
        if latency.is_low_delay() {
            unsafe {
                let ctx_ptr = ctx.as_mut_ptr();
                (*ctx_ptr).flags |= ffmpeg_next::sys::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
                (*ctx_ptr).thread_type = ffmpeg_next::sys::FF_THREAD_SLICE as libc::c_int;
            }
        }
        ctx.decoder().video()
    }

    fn prepare_hw_context(
        params: &ffmpeg_next::codec::Parameters,
        codec: ffmpeg_next::Codec,
        candidate: HardwareBackendCandidate,
        latency: LatencyMode,
    ) -> Option<(ffmpeg_next::codec::context::Context, HardwareResources)> {
        let hw_pix_fmt = find_hw_pix_fmt(unsafe { codec.as_ptr() }, candidate.dev_type)?;
        let mut hw_device_ctx = create_hw_device_ctx(candidate.dev_type)?;
        let Ok(mut ctx) = ffmpeg_next::codec::context::Context::from_parameters(params.clone())
        else {
            unsafe { av_buffer_unref(&mut hw_device_ctx) };
            return None;
        };

        let resources = HardwareResources {
            hw_device_ctx,
            hw_pix_fmt,
            opaque_pix_fmt: Box::into_raw(Box::new(hw_pix_fmt)),
            backend_name: candidate.backend_name,
        };
        if !configure_hw_codec_context(&mut ctx, &resources, latency) {
            Self::free_failed_hw_resources(resources);
            return None;
        }
        Some((ctx, resources))
    }

    fn try_open_hardware_backend(
        params: &ffmpeg_next::codec::Parameters,
        codec: ffmpeg_next::Codec,
        candidate: HardwareBackendCandidate,
        latency: LatencyMode,
    ) -> Option<Self> {
        let (ctx, resources) = Self::prepare_hw_context(params, codec, candidate, latency)?;
        match ctx.decoder().open_as(codec).and_then(|o| o.video()) {
            Ok(decoder) => {
                tracing::info!(
                    codec = ?params.id(),
                    backend = resources.backend_name,
                    hw_pix_fmt = ?resources.hw_pix_fmt,
                    "Opened hardware-accelerated FFmpeg video decoder"
                );
                Some(Self::new_hardware_session(
                    decoder,
                    resources,
                    params.clone(),
                    latency,
                ))
            }
            Err(err) => {
                tracing::debug!(
                    codec = ?params.id(),
                    backend = resources.backend_name,
                    error = %err,
                    "Hardware decoder open failed; probing next backend"
                );
                Self::free_failed_hw_resources(resources);
                None
            }
        }
    }

    fn free_failed_hw_resources(mut resources: HardwareResources) {
        // `ctx` was dropped before calling this helper, so `AVCodecContext` no longer
        // references `opaque_pix_fmt`.
        unsafe {
            drop(Box::from_raw(resources.opaque_pix_fmt));
            av_buffer_unref(&mut resources.hw_device_ctx);
        }
    }

    fn try_open_hardware(
        params: ffmpeg_next::codec::Parameters,
        codec_id: ffmpeg_next::codec::Id,
        latency: LatencyMode,
    ) -> Option<Self> {
        let codec = ffmpeg_next::decoder::find(codec_id)?;
        if unsafe { codec.as_ptr() }.is_null() {
            return None;
        }

        HW_DEVICE_CANDIDATES
            .iter()
            .copied()
            .map(|(dev_type, backend_name)| HardwareBackendCandidate {
                dev_type,
                backend_name,
            })
            .find_map(|candidate| {
                Self::try_open_hardware_backend(&params, codec, candidate, latency)
            })
    }

    pub fn is_hardware(&self) -> bool {
        self.hw_backend_name.is_some()
    }

    #[cfg(any(feature = "ps5-remote-play", test))]
    pub fn hw_backend_name(&self) -> Option<&'static str> {
        self.hw_backend_name
    }

    pub fn width(&self) -> u32 {
        self.decoder.as_ref().map_or(0, |d| d.width())
    }

    pub fn height(&self) -> u32 {
        self.decoder.as_ref().map_or(0, |d| d.height())
    }

    pub fn flush(&mut self) {
        self.saw_eof = false;
        if !self.confirmed_working {
            self.startup_packets.clear();
        }
        unsafe {
            av_frame_unref(self.raw_decoded.as_mut_ptr());
            av_frame_unref(self.sw_transfer_frame.as_mut_ptr());
        }
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.flush();
        }
    }

    fn release_hw_resources(&mut self) {
        // Drop the `AVCodecContext` BEFORE freeing `opaque_pix_fmt` or `hw_device_ctx`.
        self.decoder = None;
        unsafe {
            av_frame_unref(self.raw_decoded.as_mut_ptr());
            av_frame_unref(self.sw_transfer_frame.as_mut_ptr());
            if !self.opaque_pix_fmt.is_null() {
                drop(Box::from_raw(self.opaque_pix_fmt));
                self.opaque_pix_fmt = ptr::null_mut();
            }
            if !self.hw_device_ctx.is_null() {
                av_buffer_unref(&mut self.hw_device_ctx);
                self.hw_device_ctx = ptr::null_mut();
            }
        }
        self.hw_pix_fmt = AVPixelFormat::AV_PIX_FMT_NONE;
        self.hw_backend_name = None;
    }

    fn fallback_to_software_and_replay(&mut self) -> Result<(), ffmpeg_next::Error> {
        self.release_hw_resources();
        let mut sw_decoder = Self::open_software_decoder(self.saved_params.clone(), self.latency)?;
        let queued = std::mem::take(&mut self.startup_packets);
        for pkt in &queued {
            let _ = sw_decoder.send_packet(pkt);
        }
        self.decoder = Some(sw_decoder);
        self.confirmed_working = true;
        #[cfg(test)]
        {
            self.sim_fail_on_send = false;
            self.sim_fail_on_transfer = false;
        }
        Ok(())
    }

    fn send_packet_to_active_decoder(
        &mut self,
        packet: &ffmpeg_next::Packet,
    ) -> Result<(), ffmpeg_next::Error> {
        #[cfg(test)]
        if self.sim_fail_on_send {
            return Err(ffmpeg_next::Error::InvalidData);
        }
        self.decoder
            .as_mut()
            .expect("decoder present")
            .send_packet(packet)
    }

    fn send_startup_hw_packet(
        &mut self,
        packet: &ffmpeg_next::Packet,
    ) -> Result<(), ffmpeg_next::Error> {
        match self.send_packet_to_active_decoder(packet) {
            Ok(()) => {
                if self.startup_packets.len() < MAX_STARTUP_FALLBACK_PACKETS {
                    self.startup_packets.push(packet.clone());
                }
                Ok(())
            }
            Err(ffmpeg_next::Error::Other { errno }) if errno == libc::EAGAIN => {
                Err(ffmpeg_next::Error::Other { errno })
            }
            Err(err) => {
                tracing::warn!(
                    backend = self.hw_backend_name.unwrap_or("hwdec"),
                    error = %err,
                    "Hardware video decoder rejected initial packet; falling back to software decoding"
                );
                self.fallback_to_software_and_replay()?;
                self.decoder
                    .as_mut()
                    .expect("software fallback decoder present")
                    .send_packet(packet)
            }
        }
    }

    pub fn send_packet(&mut self, packet: &ffmpeg_next::Packet) -> Result<(), ffmpeg_next::Error> {
        self.saw_eof = false;
        if self.is_hardware() && !self.confirmed_working {
            return self.send_startup_hw_packet(packet);
        }
        self.decoder
            .as_mut()
            .expect("decoder present")
            .send_packet(packet)
    }

    pub fn send_eof(&mut self) -> Result<(), ffmpeg_next::Error> {
        self.saw_eof = true;
        self.decoder.as_mut().expect("decoder present").send_eof()
    }

    fn receive_software_frame(
        &mut self,
        out: &mut ffmpeg_next::frame::Video,
    ) -> Result<bool, ffmpeg_next::Error> {
        match self
            .decoder
            .as_mut()
            .expect("decoder present")
            .receive_frame(out)
        {
            Ok(()) => Ok(true),
            Err(ffmpeg_next::Error::Other { errno }) if errno == libc::EAGAIN => Ok(false),
            Err(ffmpeg_next::Error::Eof) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn receive_raw_hw_frame(&mut self) -> Result<bool, ffmpeg_next::Error> {
        match self
            .decoder
            .as_mut()
            .expect("decoder present")
            .receive_frame(&mut self.raw_decoded)
        {
            Ok(()) => Ok(true),
            Err(ffmpeg_next::Error::Other { errno }) if errno == libc::EAGAIN => Ok(false),
            Err(ffmpeg_next::Error::Eof) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn handle_initial_hw_failure(
        &mut self,
        err: ffmpeg_next::Error,
        reason: &str,
        out: &mut ffmpeg_next::frame::Video,
    ) -> Result<bool, ffmpeg_next::Error> {
        if self.confirmed_working {
            return Err(err);
        }
        tracing::warn!(
            backend = self.hw_backend_name.unwrap_or("hwdec"),
            error = %err,
            "{reason}"
        );
        self.fallback_to_software_and_replay()?;
        if self.saw_eof {
            let _ = self.send_eof();
        }
        self.receive_decoded_frame(out)
    }

    fn needs_hw_transfer(&self) -> bool {
        let decoded_av_fmt = AVPixelFormat::from(self.raw_decoded.format());
        #[cfg(test)]
        {
            decoded_av_fmt == self.hw_pix_fmt || self.sim_fail_on_transfer
        }
        #[cfg(not(test))]
        {
            decoded_av_fmt == self.hw_pix_fmt
        }
    }

    fn execute_hw_frame_transfer(&mut self) -> libc::c_int {
        #[cfg(test)]
        if self.sim_fail_on_transfer {
            return -libc::ENOSYS;
        }
        unsafe {
            av_hwframe_transfer_data(
                self.sw_transfer_frame.as_mut_ptr(),
                self.raw_decoded.as_ptr(),
                0,
            )
        }
    }

    fn transfer_hw_frame_to_out(
        &mut self,
        out: &mut ffmpeg_next::frame::Video,
    ) -> Result<(), ffmpeg_next::Error> {
        unsafe { av_frame_unref(self.sw_transfer_frame.as_mut_ptr()) };
        let ret = self.execute_hw_frame_transfer();
        if ret < 0 {
            unsafe {
                av_frame_unref(self.raw_decoded.as_mut_ptr());
                av_frame_unref(self.sw_transfer_frame.as_mut_ptr());
            }
            return Err(ffmpeg_next::Error::from(ret));
        }

        unsafe {
            let _ = av_frame_copy_props(
                self.sw_transfer_frame.as_mut_ptr(),
                self.raw_decoded.as_ptr(),
            );
            (*self.sw_transfer_frame.as_mut_ptr()).width = (*self.raw_decoded.as_ptr()).width;
            (*self.sw_transfer_frame.as_mut_ptr()).height = (*self.raw_decoded.as_ptr()).height;
            av_frame_unref(self.raw_decoded.as_mut_ptr());
            av_frame_unref(out.as_mut_ptr());
            av_frame_move_ref(out.as_mut_ptr(), self.sw_transfer_frame.as_mut_ptr());
        }
        Ok(())
    }

    fn move_raw_frame_to_out(&mut self, out: &mut ffmpeg_next::frame::Video) {
        // FFmpeg negotiated a software pixel format inside `get_hw_format`.
        unsafe {
            av_frame_unref(out.as_mut_ptr());
            av_frame_move_ref(out.as_mut_ptr(), self.raw_decoded.as_mut_ptr());
        }
    }

    fn confirm_hw_working(&mut self) {
        if !self.confirmed_working {
            self.confirmed_working = true;
            self.startup_packets.clear();
            self.startup_packets.shrink_to_fit();
        }
    }

    /// Receives the next decoded software-accessible video frame into `out`.
    /// Returns `Ok(true)` when a frame was produced, or `Ok(false)` on `EAGAIN` / `EOF`.
    pub fn receive_decoded_frame(
        &mut self,
        out: &mut ffmpeg_next::frame::Video,
    ) -> Result<bool, ffmpeg_next::Error> {
        if !self.is_hardware() {
            return self.receive_software_frame(out);
        }
        match self.receive_raw_hw_frame() {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(err) => {
                return self.handle_initial_hw_failure(
                    err,
                    "Hardware video decoder failed on initial frame; falling back to software decoding",
                    out,
                );
            }
        }

        if self.needs_hw_transfer() {
            if let Err(err) = self.transfer_hw_frame_to_out(out) {
                return self.handle_initial_hw_failure(
                    err,
                    "Hardware frame transfer failed on initial frame; falling back to software decoding",
                    out,
                );
            }
        } else {
            self.move_raw_frame_to_out(out);
        }

        self.confirm_hw_working();
        Ok(true)
    }
}

impl Drop for VideoDecoderSession {
    fn drop(&mut self) {
        self.release_hw_resources();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test_video_packets() -> (ffmpeg_next::codec::Parameters, Vec<ffmpeg_next::Packet>) {
        ffmpeg_next::init().unwrap();
        let codec = ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::H264)
            .or_else(|| ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::MPEG4))
            .expect("H264 or MPEG4 encoder must be available");

        let mut enc_ctx = ffmpeg_next::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        enc_ctx.set_width(64);
        enc_ctx.set_height(64);
        enc_ctx.set_format(ffmpeg_next::format::Pixel::YUV420P);
        enc_ctx.set_time_base(ffmpeg_next::Rational(1, 30));
        enc_ctx.set_gop(30);
        enc_ctx.set_max_b_frames(0);
        let mut encoder = enc_ctx.open_as(codec).unwrap();

        let mut packets = Vec::new();
        for i in 0..4i64 {
            let mut frame =
                ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 64, 64);
            frame.set_pts(Some(i));
            frame.data_mut(0).fill(32 + (i as u8) * 30);
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            encoder.send_frame(&frame).unwrap();
            let mut pkt = ffmpeg_next::Packet::empty();
            while encoder.receive_packet(&mut pkt).is_ok() {
                packets.push(pkt.clone());
            }
        }
        encoder.send_eof().unwrap();
        let mut pkt = ffmpeg_next::Packet::empty();
        while encoder.receive_packet(&mut pkt).is_ok() {
            packets.push(pkt.clone());
        }
        assert!(!packets.is_empty());
        let params = ffmpeg_next::codec::Parameters::from(encoder);
        (params, packets)
    }

    #[test]
    fn test_is_hwdec_eligible_codec() {
        use ffmpeg_next::codec::Id;
        assert!(is_hwdec_eligible_codec(Id::H264));
        assert!(is_hwdec_eligible_codec(Id::HEVC));
        assert!(is_hwdec_eligible_codec(Id::AV1));
        assert!(is_hwdec_eligible_codec(Id::VP9));
        assert!(is_hwdec_eligible_codec(Id::VP8));
        assert!(is_hwdec_eligible_codec(Id::MPEG2VIDEO));
        assert!(is_hwdec_eligible_codec(Id::VC1));
        assert!(is_hwdec_eligible_codec(Id::MJPEG));

        assert!(!is_hwdec_eligible_codec(Id::RAWVIDEO));
        assert!(!is_hwdec_eligible_codec(Id::PNG));
        assert!(!is_hwdec_eligible_codec(Id::PCM_S16LE));
    }

    #[test]
    fn test_get_hw_format_selects_matching_hw_or_first_software_format() {
        ffmpeg_next::init().unwrap();
        let offered = [
            AVPixelFormat::AV_PIX_FMT_CUDA,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
            AVPixelFormat::AV_PIX_FMT_YUV420P,
            AVPixelFormat::AV_PIX_FMT_NONE,
        ];

        let chosen_hw =
            unsafe { select_hw_or_sw_format(AVPixelFormat::AV_PIX_FMT_VAAPI, offered.as_ptr()) };
        assert_eq!(chosen_hw, AVPixelFormat::AV_PIX_FMT_VAAPI);

        // When target hardware format (DRM_PRIME) is not offered, foreign hwaccel formats
        // (CUDA, VAAPI) must be skipped in favor of the first software format (YUV420P).
        let chosen_sw = unsafe {
            select_hw_or_sw_format(AVPixelFormat::AV_PIX_FMT_DRM_PRIME, offered.as_ptr())
        };
        assert_eq!(chosen_sw, AVPixelFormat::AV_PIX_FMT_YUV420P);
    }

    #[test]
    fn test_video_decoder_session_software_and_hwdec_probe() {
        let (params, packets) = encode_test_video_packets();

        for allow_hwdec in [false, true] {
            let mut session = VideoDecoderSession::open(params.clone(), allow_hwdec).unwrap();
            if !allow_hwdec {
                assert!(!session.is_hardware());
                assert!(session.hw_backend_name().is_none());
            }

            let mut out = ffmpeg_next::frame::Video::empty();
            let mut decoded_count = 0usize;
            for pkt in &packets {
                session.send_packet(pkt).unwrap();
                while session.receive_decoded_frame(&mut out).unwrap() {
                    assert_eq!((out.width(), out.height()), (64, 64));
                    decoded_count += 1;
                }
            }
            session.send_eof().unwrap();
            while session.receive_decoded_frame(&mut out).unwrap() {
                assert_eq!((out.width(), out.height()), (64, 64));
                decoded_count += 1;
            }
            assert_eq!(decoded_count, 4);
        }
    }

    #[test]
    fn test_seamless_runtime_software_fallback_recovers_initial_frames() {
        let (params, packets) = encode_test_video_packets();

        // 1. Simulate hardware decoder rejecting the very first packet in `send_packet`.
        let mut session_send_fail = VideoDecoderSession::open(params.clone(), false).unwrap();
        session_send_fail.hw_backend_name = Some("SIMULATED_VAAPI");
        session_send_fail.confirmed_working = false;
        session_send_fail.sim_fail_on_send = true;
        assert!(session_send_fail.is_hardware());

        let mut out = ffmpeg_next::frame::Video::empty();
        let mut count_send_fail = 0usize;
        for pkt in &packets {
            session_send_fail.send_packet(pkt).unwrap();
            while session_send_fail.receive_decoded_frame(&mut out).unwrap() {
                count_send_fail += 1;
            }
        }
        session_send_fail.send_eof().unwrap();
        while session_send_fail.receive_decoded_frame(&mut out).unwrap() {
            count_send_fail += 1;
        }
        assert!(!session_send_fail.is_hardware());
        assert_eq!(count_send_fail, 4);

        // 2. Simulate hardware surface transfer (`av_hwframe_transfer_data`) failing on frame 0
        // after packets were already queued into the hardware decoder.
        let mut session_xfer_fail = VideoDecoderSession::open(params, false).unwrap();
        session_xfer_fail.hw_backend_name = Some("SIMULATED_VAAPI");
        session_xfer_fail.confirmed_working = false;
        session_xfer_fail.sim_fail_on_transfer = true;

        let mut count_xfer_fail = 0usize;
        for pkt in &packets {
            session_xfer_fail.send_packet(pkt).unwrap();
            while session_xfer_fail.receive_decoded_frame(&mut out).unwrap() {
                count_xfer_fail += 1;
            }
        }
        session_xfer_fail.send_eof().unwrap();
        while session_xfer_fail.receive_decoded_frame(&mut out).unwrap() {
            count_xfer_fail += 1;
        }
        assert!(!session_xfer_fail.is_hardware());
        assert_eq!(
            count_xfer_fail, 4,
            "all 4 frames including initial IDR keyframe must be replayed on software fallback"
        );
    }
}
