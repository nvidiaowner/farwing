//! Safe Rust bindings to Rockchip RGA3 + RKMPP hardware encoder shim (`csrc/rk_media_shim.c`).

pub use crate::encoder::{EncodedFrame, FrameControl, HwCodec, PixelFormat};
use anyhow::{Result, bail};
use std::ffi::c_int;

#[cfg(target_os = "linux")]
mod ffi {
    use std::ffi::c_int;

    #[repr(C)]
    pub struct RkEncoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct RkEncodedPacket {
        pub data: *mut u8,
        pub len: usize,
        pub is_idr: c_int,
    }

    unsafe extern "C" {
        pub fn rk_enc_create(
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            codec: c_int,
        ) -> *mut RkEncoder;
        pub fn rk_enc_destroy(enc: *mut RkEncoder);
        pub fn rk_enc_set_bitrate(enc: *mut RkEncoder, bitrate_bps: u32, fps: u32) -> c_int;
        pub fn rk_enc_request_idr(enc: *mut RkEncoder) -> c_int;
        pub fn rk_enc_encode_dmabuf(
            enc: *mut RkEncoder,
            src_fd: c_int,
            src_w: u32,
            src_h: u32,
            src_stride_bytes: u32,
            src_pix_fmt: c_int,
            y_invert: c_int,
            force_idr: c_int,
            mark_ltr: c_int,
            use_ltr: c_int,
            out_pkt: *mut RkEncodedPacket,
        ) -> c_int;
        pub fn rk_enc_pipeline_dmabuf(
            enc: *mut RkEncoder,
            src_fd: c_int,
            src_w: u32,
            src_h: u32,
            src_stride_bytes: u32,
            src_pix_fmt: c_int,
            y_invert: c_int,
            force_idr: c_int,
            mark_ltr: c_int,
            use_ltr: c_int,
            out_pkt: *mut RkEncodedPacket,
        ) -> c_int;
        pub fn rk_enc_encode_bgr3_dmabuf(
            enc: *mut RkEncoder,
            src_fd: c_int,
            src_w: u32,
            src_h: u32,
            src_stride_bytes: u32,
            force_idr: c_int,
            mark_ltr: c_int,
            use_ltr: c_int,
            out_pkt: *mut RkEncodedPacket,
        ) -> c_int;
        pub fn rk_enc_encode_shm(
            enc: *mut RkEncoder,
            src_ptr: *const u8,
            src_w: u32,
            src_h: u32,
            src_stride_bytes: u32,
            src_pix_fmt: c_int,
            y_invert: c_int,
            force_idr: c_int,
            mark_ltr: c_int,
            use_ltr: c_int,
            out_pkt: *mut RkEncodedPacket,
        ) -> c_int;
        pub fn rk_enc_reencode_last(
            enc: *mut RkEncoder,
            force_idr: c_int,
            mark_ltr: c_int,
            use_ltr: c_int,
            out_pkt: *mut RkEncodedPacket,
        ) -> c_int;
        pub fn rk_enc_flush_pending(enc: *mut RkEncoder, out_pkt: *mut RkEncodedPacket) -> c_int;
        pub fn rk_enc_free_packet(pkt: *mut RkEncodedPacket);
    }
}

#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub struct RkmppEncoder {
    raw: *mut ffi::RkEncoder,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: HwCodec,
}

#[cfg(target_os = "linux")]
unsafe impl Send for RkmppEncoder {}

#[cfg(target_os = "linux")]
impl RkmppEncoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: HwCodec,
    ) -> Result<Self> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let raw = unsafe { ffi::rk_enc_create(w, h, fps, bitrate_bps, codec.as_c()) };
        if raw.is_null() {
            bail!("rk_enc_create failed ({w}x{h}@{fps} {:?})", codec);
        }
        Ok(Self {
            raw,
            width: w,
            height: h,
            fps,
            bitrate_bps,
            codec,
        })
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32, fps: u32) -> Result<()> {
        let rc = unsafe { ffi::rk_enc_set_bitrate(self.raw, bitrate_bps, fps) };
        if rc != 0 {
            bail!("rk_enc_set_bitrate failed ({rc})");
        }
        self.bitrate_bps = bitrate_bps;
        self.fps = fps;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn request_idr(&mut self) -> Result<()> {
        let rc = unsafe { ffi::rk_enc_request_idr(self.raw) };
        if rc != 0 {
            bail!("rk_enc_request_idr failed ({rc})");
        }
        Ok(())
    }

    pub fn encode_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
    ) -> Result<EncodedFrame> {
        if src_w == 0 || src_h == 0 || src_stride_bytes % 4 != 0 || src_stride_bytes < src_w.saturating_mul(4) {
            bail!("invalid dmabuf geometry {src_w}x{src_h} stride={src_stride_bytes}");
        }
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let (mark_ltr, use_ltr) = ltr_args(control);
        let rc = unsafe {
            ffi::rk_enc_encode_dmabuf(
                self.raw,
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt as c_int,
                i32::from(y_invert),
                i32::from(control.keyframe),
                mark_ltr,
                use_ltr,
                &mut pkt,
            )
        };
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_encode_dmabuf failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        })
    }

    pub fn pipeline_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
    ) -> Result<Option<EncodedFrame>> {
        if src_w == 0 || src_h == 0 || src_stride_bytes % 4 != 0 || src_stride_bytes < src_w.saturating_mul(4) {
            bail!("invalid dmabuf geometry {src_w}x{src_h} stride={src_stride_bytes}");
        }
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let (mark_ltr, use_ltr) = ltr_args(control);
        let rc = unsafe {
            ffi::rk_enc_pipeline_dmabuf(
                self.raw,
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt as c_int,
                i32::from(y_invert),
                i32::from(control.keyframe),
                mark_ltr,
                use_ltr,
                &mut pkt,
            )
        };
        if rc == 1 {
            return Ok(None);
        }
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_pipeline_dmabuf failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(Some(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        }))
    }

    pub fn encode_bgr3_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        control: FrameControl,
    ) -> Result<EncodedFrame> {
        if src_fd < 0
            || src_w == 0
            || src_h == 0
            || src_stride_bytes % 3 != 0
            || src_stride_bytes < src_w.saturating_mul(3)
        {
            bail!("invalid BGR3 dmabuf geometry {src_w}x{src_h} stride={src_stride_bytes}");
        }
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let (mark_ltr, use_ltr) = ltr_args(control);
        let rc = unsafe {
            ffi::rk_enc_encode_bgr3_dmabuf(
                self.raw,
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                i32::from(control.keyframe),
                mark_ltr,
                use_ltr,
                &mut pkt,
            )
        };
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_encode_bgr3_dmabuf failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        })
    }

    pub fn encode_shm(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
    ) -> Result<EncodedFrame> {
        if src_w == 0 || src_h == 0 || src_stride_bytes % 4 != 0 || src_stride_bytes < src_w.saturating_mul(4) {
            bail!("invalid shm geometry {src_w}x{src_h} stride={src_stride_bytes}");
        }
        let needed = (src_stride_bytes as usize)
            .checked_mul(src_h as usize)
            .ok_or_else(|| anyhow::anyhow!("shm buffer size overflow"))?;
        if src.len() < needed {
            bail!("shm buffer too small ({} < {needed})", src.len());
        }
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let (mark_ltr, use_ltr) = ltr_args(control);
        let rc = unsafe {
            ffi::rk_enc_encode_shm(
                self.raw,
                src.as_ptr(),
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt as c_int,
                i32::from(y_invert),
                i32::from(control.keyframe),
                mark_ltr,
                use_ltr,
                &mut pkt,
            )
        };
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_encode_shm failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        })
    }

    pub fn reencode_last(&mut self, force_idr: bool) -> Result<Option<EncodedFrame>> {
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let rc = unsafe { ffi::rk_enc_reencode_last(self.raw, i32::from(force_idr), -1, -1, &mut pkt) };
        if rc == -2 {
            return Ok(None);
        }
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_reencode_last failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(Some(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        }))
    }

    pub fn flush_pending(&mut self) -> Result<Option<EncodedFrame>> {
        let mut pkt = ffi::RkEncodedPacket {
            data: std::ptr::null_mut(),
            len: 0,
            is_idr: 0,
        };
        let rc = unsafe { ffi::rk_enc_flush_pending(self.raw, &mut pkt) };
        if rc == -2 {
            return Ok(None);
        }
        if rc != 0 || pkt.data.is_null() || pkt.len == 0 {
            unsafe { ffi::rk_enc_free_packet(&mut pkt) };
            bail!("rk_enc_flush_pending failed ({rc})");
        }
        let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.len) };
        let data = slice.to_vec();
        let is_idr = pkt.is_idr != 0;
        unsafe { ffi::rk_enc_free_packet(&mut pkt) };
        Ok(Some(EncodedFrame {
            data,
            is_idr,
            codec: self.codec,
        }))
    }
}

#[cfg(target_os = "linux")]
fn ltr_args(control: FrameControl) -> (c_int, c_int) {
    (
        control.mark_ltr.map_or(-1, i32::from),
        control.use_ltr.map_or(-1, i32::from),
    )
}

#[cfg(target_os = "linux")]
impl Drop for RkmppEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::rk_enc_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

#[cfg(all(test, rk3588))]
mod tests {
    use super::*;

    #[test]
    fn rkmpp_ltr_control_produces_keyframe_candidate_and_recovery_frames() {
        for codec in [HwCodec::H264, HwCodec::Hevc] {
            let mut enc = RkmppEncoder::new(320, 240, 30, 1_000_000, codec).unwrap();
            let src = vec![0u8; 320 * 240 * 4];
            let encode = |enc: &mut RkmppEncoder, control: FrameControl| {
                enc.encode_shm(&src, 320, 240, 320 * 4, PixelFormat::Xrgb8888, false, control)
                    .unwrap()
            };
            let key = encode(
                &mut enc,
                FrameControl {
                    keyframe: true,
                    mark_ltr: Some(0),
                    use_ltr: None,
                },
            );
            assert!(key.is_idr, "{codec:?} keyframe must be IDR");
            for _ in 0..4 {
                let frame = encode(&mut enc, FrameControl::default());
                assert!(!frame.is_idr, "{codec:?} delta must be inter");
                assert!(!frame.data.is_empty());
            }
            let candidate = encode(
                &mut enc,
                FrameControl {
                    keyframe: false,
                    mark_ltr: Some(1),
                    use_ltr: None,
                },
            );
            assert!(!candidate.is_idr, "{codec:?} LTR candidate is an inter frame");
            for _ in 0..8 {
                let _ = encode(&mut enc, FrameControl::default());
            }
            let recovery = encode(
                &mut enc,
                FrameControl {
                    keyframe: false,
                    mark_ltr: None,
                    use_ltr: Some(1),
                },
            );
            assert!(
                !recovery.is_idr,
                "{codec:?} LTR recovery must not be an IDR keyframe"
            );
            assert!(!recovery.data.is_empty());
        }
    }
}
