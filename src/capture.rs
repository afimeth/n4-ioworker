//! Screen capture: KWin ScreenShot2.CaptureWorkspace into a pipe, then PNG or JPEG on disk.
//! Falls back to ~/.local/bin/new4-capture when the D-Bus grab itself fails.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use rayon::prelude::*;
use serde_json::{Value as J, json};
use zbus::zvariant::{Fd, OwnedValue, Value};

pub struct Raw {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub data: Vec<u8>,
}

/// QImage formats KWin hands out: 16/17/18 are RGBX/RGBA byte order, 4/5/6 are 32-bit
/// little-endian xRGB (bytes B,G,R,A).
fn rgba_order(format: u32) -> Option<bool> {
    match format {
        16 | 17 | 18 => Some(true),
        4 | 5 | 6 => Some(false),
        _ => None,
    }
}

fn num(v: Option<&OwnedValue>) -> Option<u32> {
    match &**v? {
        Value::U32(x) => Some(*x),
        Value::I32(x) => u32::try_from(*x).ok(),
        Value::U64(x) => u32::try_from(*x).ok(),
        Value::I64(x) => u32::try_from(*x).ok(),
        Value::U16(x) => Some(*x as u32),
        _ => None,
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub fn grab(conn: &zbus::blocking::Connection) -> Result<Raw, String> {
    let (r, w) = pipe().map_err(|e| format!("pipe: {e}"))?;
    // The reader owns the read end and closes it at EOF on every path, so a failed capture
    // cannot leak it and it is never closed under a live read.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut f = std::fs::File::from(r);
        let mut buf = Vec::with_capacity(16 << 20);
        let res = f.read_to_end(&mut buf).map(|_| buf);
        let _ = tx.send(res);
    });
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("include-cursor", Value::from(true));
    opts.insert("native-resolution", Value::from(true));
    let reply = conn.call_method(
        Some("org.kde.KWin"),
        "/org/kde/KWin/ScreenShot2",
        Some("org.kde.KWin.ScreenShot2"),
        "CaptureWorkspace",
        &(opts, Fd::from(w.as_fd())),
    );
    drop(w); // our copy of the write end: the reader sees EOF once KWin closes its dup
    let reply = reply.map_err(|e| format!("CaptureWorkspace: {e}"))?;
    let meta: HashMap<String, OwnedValue> =
        reply.body().deserialize().map_err(|e| format!("CaptureWorkspace reply: {e}"))?;
    let data = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => return Err(format!("capture stream: {e}")),
        Err(_) => return Err("capture stream did not finish".into()),
    };
    let field = |k: &str| num(meta.get(k)).ok_or_else(|| format!("CaptureWorkspace reply lacks {k}"));
    Ok(Raw { width: field("width")?, height: field("height")?, stride: field("stride")?, format: field("format")?, data })
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

fn deflate_raw(input: &[u8], last: bool) -> Vec<u8> {
    let mut c = Compress::new(Compression::new(1), false);
    // Sized to the input, not a fixed floor: a tiny slice must not pin a 64 KiB buffer.
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        let consumed = c.total_in() as usize;
        if out.capacity() - out.len() < 64 {
            out.reserve(out.capacity().max(64));
        }
        let st = c.compress_vec(&input[consumed..], &mut out, flush).expect("deflate");
        let done_input = c.total_in() as usize == input.len();
        match st {
            Status::StreamEnd => break,
            _ if done_input && !last && out.capacity() > out.len() => break,
            _ => {}
        }
    }
    // parallel_zlib keeps every body until it concatenates them: drop the slack.
    out.shrink_to_fit();
    out
}

/// One zlib stream from independently deflated slices (sync-flushed, last one finished).
pub fn parallel_zlib(data: &[u8], parts: usize) -> Vec<u8> {
    // At most one slice per 64 KiB: more parts only add per-slice overhead.
    let parts = parts.min(data.len() / (64 << 10));
    if parts <= 1 || data.len() < (1 << 20) {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), Compression::new(1));
        e.write_all(data).expect("zlib");
        return e.finish().expect("zlib");
    }
    let step = data.len().div_ceil(parts);
    let slices: Vec<&[u8]> = data.chunks(step).collect();
    let n = slices.len();
    let bodies: Vec<Vec<u8>> = slices.par_iter().enumerate().map(|(k, s)| deflate_raw(s, k == n - 1)).collect();
    let mut out = Vec::with_capacity(bodies.iter().map(Vec::len).sum::<usize>() + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    for b in &bodies {
        out.extend_from_slice(b);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(ty);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

/// Filtered PNG scanlines (filter type 0): RGBA for RGBX formats, RGB otherwise.
fn png_bytes(raw: &Raw, parts: usize) -> Result<Vec<u8>, String> {
    let rgba = rgba_order(raw.format).ok_or_else(|| format!("unsupported QImage format {}", raw.format))?;
    let (w, h, stride) = (raw.width as usize, raw.height as usize, raw.stride as usize);
    if raw.data.len() < stride * h {
        return Err("short frame".into());
    }
    let (ctype, bpp_out) = if rgba { (6u8, 4) } else { (2u8, 3) };
    let row = w * bpp_out;
    let mut filtered = vec![0u8; (row + 1) * h];
    filtered.par_chunks_mut(row + 1).enumerate().for_each(|(y, line)| {
        let src = &raw.data[y * stride..y * stride + w * 4];
        let dst = &mut line[1..];
        if rgba {
            dst.copy_from_slice(src);
        } else {
            for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            }
        }
    });
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&raw.width.to_be_bytes());
    ihdr.extend_from_slice(&raw.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, ctype, 0, 0, 0]);
    let idat = parallel_zlib(&filtered, parts);
    let mut png = Vec::with_capacity(idat.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &idat);
    chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn jpeg_bytes(raw: &Raw, quality: u8) -> Result<Vec<u8>, String> {
    let rgba = rgba_order(raw.format).ok_or_else(|| format!("unsupported QImage format {}", raw.format))?;
    let (w, h, stride) = (raw.width as usize, raw.height as usize, raw.stride as usize);
    if raw.data.len() < stride * h {
        return Err("short frame".into());
    }
    if let Some(r) = crate::turbo::encode(&raw.data, raw.width, raw.height, raw.stride, rgba, quality) {
        return r;
    }
    if w > u16::MAX as usize || h > u16::MAX as usize {
        return Err(format!("frame too large for JPEG: {w}x{h}"));
    }
    let compact;
    let pixels: &[u8] = if stride == w * 4 {
        &raw.data[..w * 4 * h]
    } else {
        compact = (0..h).flat_map(|y| raw.data[y * stride..y * stride + w * 4].iter().copied()).collect::<Vec<u8>>();
        &compact
    };
    let mut out = Vec::with_capacity(w * h / 4);
    let enc = jpeg_encoder::Encoder::new(&mut out, quality);
    let ct = if rgba { jpeg_encoder::ColorType::Rgba } else { jpeg_encoder::ColorType::Bgra };
    enc.encode(pixels, w as u16, h as u16, ct).map_err(|e| format!("jpeg: {e}"))?;
    Ok(out)
}

/// Write `bytes` to `path` atomically, mode 0600.
pub fn write_atomic(path: &str, bytes: &[u8]) -> Result<(), String> {
    let tmp = format!("{path}.part");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("chmod: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))
}

fn ms(d: Duration) -> u64 {
    (d.as_secs_f64() * 1000.0).round() as u64
}

pub fn encode(raw: &Raw, path: &str, jpeg: bool, quality: u8, parts: usize, t_grab: Duration) -> Result<J, String> {
    let t1 = Instant::now();
    let bytes = if jpeg { jpeg_bytes(raw, quality)? } else { png_bytes(raw, parts)? };
    let t2 = Instant::now();
    write_atomic(path, &bytes)?;
    Ok(json!({
        "backend": "kwin-screenshot2", "format": if jpeg { "jpeg" } else { "png" },
        "width": raw.width, "height": raw.height, "bytes": bytes.len(),
        "grab_ms": ms(t_grab), "convert_ms": ms(t2 - t1), "encode_ms": ms(t2.elapsed()),
    }))
}

/// Fallback when the D-Bus grab fails: the one-shot new4-capture helper (PNG), re-encoded to
/// JPEG when a preview was asked for.
pub fn via_helper(path: &str, jpeg: bool, quality: u8) -> Result<J, String> {
    let t0 = Instant::now();
    let helper = format!("{}/.local/bin/new4-capture", std::env::var("HOME").unwrap_or_default());
    let png_path = if jpeg { format!("{path}.src.png") } else { path.to_string() };
    let result = (|| {
        let out = crate::run_with_timeout(&helper, &[png_path.as_str()], &[], Duration::from_secs(15))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() { format!("new4-capture failed rc={:?}", out.status.code()) } else { err });
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let info: J = serde_json::from_str(stdout.trim().lines().last().unwrap_or("")).map_err(|e| format!("new4-capture output: {e}"))?;
        let (w, h) = (info["width"].as_u64().unwrap_or(0), info["height"].as_u64().unwrap_or(0));
        let backend = info.get("backend").cloned().unwrap_or(J::from("kwin-screencast-pipewire"));
        if jpeg {
            let t2 = Instant::now();
            let dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&png_path).map_err(|e| e.to_string())?));
            let mut reader = dec.read_info().map_err(|e| format!("png decode: {e}"))?;
            let mut buf = vec![0; reader.output_buffer_size().ok_or("png too large")?];
            let fi = reader.next_frame(&mut buf).map_err(|e| format!("png decode: {e}"))?;
            let ct = match fi.color_type {
                png::ColorType::Rgba => jpeg_encoder::ColorType::Rgba,
                png::ColorType::Rgb => jpeg_encoder::ColorType::Rgb,
                c => return Err(format!("unsupported PNG color type {c:?}")),
            };
            let mut outb = Vec::new();
            jpeg_encoder::Encoder::new(&mut outb, quality)
                .encode(&buf[..fi.buffer_size()], fi.width as u16, fi.height as u16, ct)
                .map_err(|e| format!("jpeg: {e}"))?;
            write_atomic(path, &outb)?;
            return Ok(json!({"backend": backend, "format": "jpeg", "width": w, "height": h, "bytes": outb.len(),
                "grab_ms": info.get("grab_ms").cloned().unwrap_or(J::from(ms(t2 - t0))),
                "convert_ms": 0, "encode_ms": ms(t2.elapsed())}));
        }
        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        Ok(json!({"backend": backend, "format": "png", "width": w, "height": h, "bytes": bytes,
            "grab_ms": info.get("grab_ms").cloned().unwrap_or(J::from(ms(t0.elapsed()))),
            "convert_ms": 0, "encode_ms": info.get("encode_ms").cloned().unwrap_or(J::from(0))}))
    })();
    if jpeg {
        let _ = std::fs::remove_file(&png_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn inflate(z: &[u8]) -> Vec<u8> {
        let mut d = flate2::read::ZlibDecoder::new(z);
        let mut out = Vec::new();
        d.read_to_end(&mut out).expect("valid zlib stream");
        out
    }

    #[test]
    fn adler_matches_known_value() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(b""), 1);
    }

    #[test]
    fn parallel_zlib_is_one_valid_stream() {
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 & 0x3f).collect();
        for parts in [1, 2, 3, 8] {
            assert_eq!(inflate(&parallel_zlib(&data, parts)), data, "parts={parts}");
        }
    }

    #[test]
    fn parallel_zlib_huge_parts_stays_bounded() {
        // Regression: parts = 1<<20 on 5 MB once asked for ~65 GB (64 KiB floor per slice).
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        for parts in [1usize << 20, usize::MAX] {
            assert_eq!(inflate(&parallel_zlib(&data, parts)), data, "parts={parts}");
        }
        assert_eq!(inflate(&parallel_zlib(&data[..(1 << 20) + 7], 1 << 20)), &data[..(1 << 20) + 7]);
    }

    #[test]
    fn deflate_raw_small_slices_keep_small_buffers() {
        for n in [0usize, 1, 5, 300, 4096] {
            let d: Vec<u8> = (0..n).map(|i| (i * 31) as u8).collect();
            for last in [false, true] {
                let b = deflate_raw(&d, last);
                assert!(b.capacity() <= b.len() + 64, "n={n} cap={} len={}", b.capacity(), b.len());
            }
        }
    }

    fn frame(format: u32, w: u32, h: u32, stride: u32) -> Raw {
        let mut data = vec![0u8; (stride * h) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = y * stride as usize + x * 4;
                data[p..p + 4].copy_from_slice(&[x as u8, y as u8, 200, 255]);
            }
        }
        Raw { width: w, height: h, stride, format, data }
    }

    #[test]
    fn png_roundtrips_both_byte_orders_with_padding() {
        for format in [16, 4] {
            let raw = frame(format, 300, 7, 300 * 4 + 16);
            let png = png_bytes(&raw, 4).unwrap();
            let mut r = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
            let mut buf = vec![0; r.output_buffer_size().unwrap()];
            let fi = r.next_frame(&mut buf).unwrap();
            assert_eq!((fi.width, fi.height), (300, 7));
            let px = &buf[(3 * 300 + 5) * fi.color_type.samples()..];
            if format == 16 {
                assert_eq!(&px[..4], &[5, 3, 200, 255]);
            } else {
                assert_eq!(&px[..3], &[200, 3, 5]); // source bytes x,y,200 are B,G,R
            }
        }
    }

    #[test]
    fn jpeg_encodes_padded_frame() {
        let raw = frame(5, 64, 32, 64 * 4 + 8);
        let j = jpeg_bytes(&raw, 70).unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn rejects_unknown_format_and_short_frame() {
        let mut raw = frame(16, 4, 4, 16);
        raw.format = 99;
        assert!(png_bytes(&raw, 1).unwrap_err().contains("unsupported QImage format 99"));
        let mut raw = frame(16, 4, 4, 16);
        raw.data.truncate(10);
        assert_eq!(png_bytes(&raw, 1).unwrap_err(), "short frame");
    }
}
