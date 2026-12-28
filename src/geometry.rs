//! Multi-monitor geometry: capture pixels <-> KWin logical coordinates.
//!
//! Capture is KWin CaptureWorkspace at native resolution: the bounding box of the outputs it
//! covers, rendered at one factor S. Cursor reads and relative moves live in KWin logical
//! coordinates. Clients only ever see capture pixels.
//!
//! The capture may cover fewer outputs than kscreen lists: kscreen-doctor -j omits "enabled"
//! both for a disabled virtual output (a mini PC) and for a live one (workstation
//! Virtual-N4-Moonlight), so the frame is the output set whose bbox at its scale equals the
//! last capture size.

/// One output in KWin logical coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Output {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub scale: f64,
    /// `enabled` was explicitly true in kscreen-doctor -j (absent counts as false here).
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub outs: Vec<Output>,
    pub x0: f64,
    pub y0: f64,
    pub s: f64,
}

/// Python's round(): ties to even, so results match the Python worker exactly.
pub fn py_round(v: f64) -> i64 {
    v.round_ties_even() as i64
}

fn bbox(sub: &[Output]) -> (f64, f64, f64, f64) {
    let x0 = sub.iter().map(|o| o.x).fold(f64::INFINITY, f64::min);
    let y0 = sub.iter().map(|o| o.y).fold(f64::INFINITY, f64::min);
    let x1 = sub.iter().map(|o| o.x + o.w).fold(f64::NEG_INFINITY, f64::max);
    let y1 = sub.iter().map(|o| o.y + o.h).fold(f64::NEG_INFINITY, f64::max);
    (x0, y0, x1, y1)
}

/// `last` is the (width, height) of the most recent capture, if any.
pub fn frame(outs: &[Output], last: Option<(u32, u32)>) -> Option<Frame> {
    if outs.is_empty() {
        return None;
    }
    if let Some((w, h)) = last.filter(|&(w, h)| w > 0 && h > 0) {
        let (w, h) = (w as f64, h as f64);
        let mut cands: Vec<Vec<usize>> = vec![(0..outs.len()).collect()];
        cands.push((0..outs.len()).filter(|&i| outs[i].enabled).collect());
        cands.extend((0..outs.len()).map(|i| vec![i]));
        let mut seen: Vec<Vec<usize>> = Vec::new();
        for idx in cands {
            if idx.is_empty() || seen.contains(&idx) {
                continue;
            }
            let sub: Vec<Output> = idx.iter().map(|&i| outs[i]).collect();
            seen.push(idx);
            let (x0, y0, x1, y1) = bbox(&sub);
            let mut scales: Vec<f64> = sub.iter().map(|o| o.scale).collect();
            scales.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            scales.dedup();
            for sc in scales {
                if ((x1 - x0) * sc - w).abs() <= 2.0 && ((y1 - y0) * sc - h).abs() <= 2.0 {
                    return Some(Frame { outs: sub, x0, y0, s: w / (x1 - x0) });
                }
            }
        }
    }
    let (x0, y0, x1, _) = bbox(outs);
    let s = match last {
        Some((w, _)) if w > 0 => w as f64 / (x1 - x0),
        _ => outs.iter().map(|o| o.scale).fold(f64::NEG_INFINITY, f64::max),
    };
    Some(Frame { outs: outs.to_vec(), x0, y0, s })
}

#[derive(Debug, PartialEq)]
pub enum GeoError {
    OutsideSurface,
    Gap,
}

impl std::fmt::Display for GeoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GeoError::OutsideSurface => "outside configured surface",
            GeoError::Gap => "outside every monitor (gap between outputs)",
        })
    }
}

/// Capture pixel -> logical point, clamped inside the output it falls on.
pub fn to_logical(f: Option<&Frame>, px: i64, py: i64, surface: (i64, i64)) -> Result<(i64, i64), GeoError> {
    let Some(f) = f else {
        if !(0 <= px && px < surface.0 && 0 <= py && py < surface.1) {
            return Err(GeoError::OutsideSurface);
        }
        return Ok((px, py));
    };
    let (lx, ly) = (f.x0 + px as f64 / f.s, f.y0 + py as f64 / f.s);
    let hit = f
        .outs
        .iter()
        .find(|o| o.x <= lx && lx < o.x + o.w && o.y <= ly && ly < o.y + o.h)
        .ok_or(GeoError::Gap)?;
    let clamp = |v: f64, lo: f64, span: f64| -> i64 {
        let lo_i = lo as i64; // output origins are integral in kscreen
        let hi = (lo + span) as i64 - 1; // int() truncation, like the Python worker
        py_round(v).max(lo_i).min(hi)
    };
    Ok((clamp(lx, hit.x, hit.w), clamp(ly, hit.y, hit.h)))
}

/// Logical point -> capture pixel.
pub fn to_capture(f: Option<&Frame>, x: f64, y: f64) -> Option<(i64, i64)> {
    f.map(|f| (py_round((x - f.x0) * f.s), py_round((y - f.y0) * f.s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(x: f64, y: f64, w: f64, h: f64, scale: f64, enabled: bool) -> Output {
        Output { x, y, w, h, scale, enabled }
    }

    // mini-node: disabled headless output at x=1920 without an "enabled" key; capture = HDMI only.
    fn mini_node() -> Vec<Output> {
        vec![o(1920.0, 0.0, 1264.0, 585.0, 2.0, false), o(0.0, 0.0, 1264.0, 585.0, 2.0, true)]
    }
    // workstation: eDP + live Moonlight virtual output (no "enabled" key, 1544x720), capture covers both.
    fn workstation() -> Vec<Output> {
        vec![o(1920.0, 0.0, 1544.0, 720.0, 1.0, false), o(0.0, 0.0, 1920.0, 1080.0, 1.0, true)]
    }
    const SURF: (i64, i64) = (1920, 1080);

    #[test]
    fn mini_node_centre_and_corner() {
        let f = frame(&mini_node(), Some((2528, 1170)));
        assert_eq!(to_logical(f.as_ref(), 1264, 600, SURF), Ok((632, 300)));
        assert_eq!(to_logical(f.as_ref(), 2527, 1169, SURF), Ok((1263, 584)));
        assert_eq!(to_logical(f.as_ref(), 1630, 285, SURF), Ok((815, 142))); // live-verified
    }

    #[test]
    fn mini_node_pointer_back_to_capture() {
        let f = frame(&mini_node(), Some((2528, 1170)));
        assert_eq!(to_capture(f.as_ref(), 632.0, 300.0), Some((1264, 600)));
    }

    #[test]
    fn workstation_both_screens_and_real_gap() {
        let f = frame(&workstation(), Some((3464, 1080)));
        assert_eq!(to_logical(f.as_ref(), 915, 831, SURF), Ok((915, 831)));
        assert_eq!(to_logical(f.as_ref(), 3000, 500, SURF), Ok((3000, 500))); // live-verified
        // Below the 720-high Moonlight output: a real gap, rejected (live-observed).
        assert_eq!(to_logical(f.as_ref(), 3000, 940, SURF), Err(GeoError::Gap));
    }

    #[test]
    fn no_capture_yet_uses_max_scale() {
        let f = frame(&mini_node(), None).unwrap();
        assert_eq!(f.s, 2.0);
        assert_eq!(f.outs.len(), 2);
    }

    #[test]
    fn no_layout_uses_surface() {
        assert_eq!(to_logical(None, 10, 10, SURF), Ok((10, 10)));
        assert_eq!(to_logical(None, 1920, 10, SURF), Err(GeoError::OutsideSurface));
    }

    #[test]
    fn python_round_ties_to_even() {
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(3.5), 4);
        assert_eq!(py_round(-0.5), 0);
        assert_eq!(py_round(142.5), 142);
    }

    #[test]
    fn mismatched_capture_falls_back_to_whole_bbox() {
        let f = frame(&workstation(), Some((1000, 500))).unwrap();
        assert_eq!(f.outs.len(), 2);
        assert!((f.s - 1000.0 / 3464.0).abs() < 1e-12);
    }
}
