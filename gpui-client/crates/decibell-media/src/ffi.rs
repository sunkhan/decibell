//! Small FFmpeg helpers shared by the demuxer and the audio decoder.

use std::ffi::{CStr, c_char, c_int};

use ffmpeg_sys_next as ff;

pub(crate) const MICROS: ff::AVRational = ff::AVRational {
    num: 1,
    den: 1_000_000,
};

pub(crate) fn av_error(code: c_int) -> String {
    let mut buffer = [0 as c_char; 128];
    // Safety: the buffer is writable for its length; av_strerror terminates it.
    unsafe {
        ff::av_strerror(code, buffer.as_mut_ptr(), buffer.len());
        CStr::from_ptr(buffer.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// `value` in `base` units as microseconds (rounded to nearest).
pub(crate) fn to_micros(value: i64, base: ff::AVRational) -> i64 {
    // Safety: pure arithmetic.
    unsafe { ff::av_rescale_q(value, base, MICROS) }
}

pub(crate) fn from_micros(micros: i64, base: ff::AVRational) -> i64 {
    // Safety: pure arithmetic.
    unsafe { ff::av_rescale_q(micros, MICROS, base) }
}

/// FFmpeg's name of a codec ("h264", "mpeg4"), for messages.
pub(crate) fn codec_name(id: ff::AVCodecID) -> String {
    // Safety: returns a static string for any id.
    unsafe {
        CStr::from_ptr(ff::avcodec_get_name(id))
            .to_string_lossy()
            .into_owned()
    }
}

/// FFmpeg's name of a pixel format ("gbrp", "yuva420p"); "unknown" for one it does not name.
pub(crate) fn pixel_format_name(format: std::ffi::c_int) -> String {
    if format < 0 || format >= ff::AVPixelFormat::AV_PIX_FMT_NB as std::ffi::c_int {
        return "unknown".into();
    }
    // Safety: a value inside the enum's range; the name is static or null.
    unsafe {
        let name = ff::av_get_pix_fmt_name(std::mem::transmute::<std::ffi::c_int, ff::AVPixelFormat>(format));
        if name.is_null() { "unknown".into() } else { CStr::from_ptr(name).to_string_lossy().into_owned() }
    }
}
