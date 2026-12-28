//! libjpeg-turbo (TurboJPEG API), loaded with dlopen at first use: no link-time dependency, and
//! the pure-Rust jpeg-encoder stays as fallback when the library is missing. Same encoder PIL
//! uses, so previews match the Python worker in speed and output.

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::sync::OnceLock;

type Init = unsafe extern "C" fn() -> *mut c_void;
type Compress2 = unsafe extern "C" fn(
    *mut c_void, *const u8, c_int, c_int, c_int, c_int, *mut *mut u8, *mut c_ulong, c_int, c_int, c_int,
) -> c_int;
type Free = unsafe extern "C" fn(*mut u8);
type Destroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type ErrStr = unsafe extern "C" fn(*mut c_void) -> *const c_char;

struct Lib {
    init: Init,
    compress2: Compress2,
    free: Free,
    destroy: Destroy,
    err: ErrStr,
}

// TurboJPEG constants (turbojpeg.h).
const TJPF_RGBX: c_int = 2;
const TJPF_BGRX: c_int = 3;
const TJSAMP_420: c_int = 2; // PIL's default subsampling

fn lib() -> Option<&'static Lib> {
    static LIB: OnceLock<Option<Lib>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let h = ["libturbojpeg.so.0\0", "libturbojpeg.so\0"]
            .iter()
            .map(|n| libc::dlopen(n.as_ptr().cast(), libc::RTLD_NOW | libc::RTLD_LOCAL))
            .find(|h| !h.is_null())?;
        let sym = |name: &str| {
            let p = libc::dlsym(h, name.as_ptr().cast());
            (!p.is_null()).then_some(p)
        };
        Some(Lib {
            init: std::mem::transmute::<*mut c_void, Init>(sym("tjInitCompress\0")?),
            compress2: std::mem::transmute::<*mut c_void, Compress2>(sym("tjCompress2\0")?),
            free: std::mem::transmute::<*mut c_void, Free>(sym("tjFree\0")?),
            destroy: std::mem::transmute::<*mut c_void, Destroy>(sym("tjDestroy\0")?),
            err: std::mem::transmute::<*mut c_void, ErrStr>(sym("tjGetErrorStr2\0")?),
        })
    })
    .as_ref()
}

pub fn available() -> bool {
    std::env::var_os("N4IO_NO_TURBO").is_none() && lib().is_some()
}

/// Encode 32-bit pixels (RGBX if `rgba`, else BGRX byte order) with row pitch `stride`.
/// Returns None when libturbojpeg is unavailable.
pub fn encode(data: &[u8], w: u32, h: u32, stride: u32, rgba: bool, quality: u8) -> Option<Result<Vec<u8>, String>> {
    if !available() {
        return None;
    }
    let l = lib()?;
    if (data.len() as u64) < stride as u64 * h as u64 {
        return Some(Err("short frame".into()));
    }
    Some(unsafe {
        let hd = (l.init)();
        if hd.is_null() {
            return Some(Err("tjInitCompress failed".into()));
        }
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut size: c_ulong = 0;
        let rc = (l.compress2)(
            hd, data.as_ptr(), w as c_int, stride as c_int, h as c_int,
            if rgba { TJPF_RGBX } else { TJPF_BGRX },
            &mut buf, &mut size, TJSAMP_420, quality as c_int, 0,
        );
        let out = if rc == 0 && !buf.is_null() {
            Ok(std::slice::from_raw_parts(buf, size as usize).to_vec())
        } else {
            let msg = (l.err)(hd);
            Err(format!("tjCompress2: {}", if msg.is_null() { "unknown".into() } else { CStr::from_ptr(msg).to_string_lossy() }))
        };
        if !buf.is_null() {
            (l.free)(buf);
        }
        (l.destroy)(hd);
        out
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_padded_bgrx_when_available() {
        let (w, h, stride) = (64u32, 16u32, 64 * 4 + 12);
        let data = vec![128u8; (stride * h) as usize];
        match super::encode(&data, w, h, stride, false, 70) {
            None => eprintln!("libturbojpeg not present; pure-Rust path covers this"),
            Some(r) => {
                let j = r.unwrap();
                assert_eq!(&j[..2], &[0xFF, 0xD8]);
                assert_eq!(&j[j.len() - 2..], &[0xFF, 0xD9]);
            }
        }
    }
}
