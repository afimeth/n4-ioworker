//! Pointer: live KWin cursor telemetry file, one-shot KWin script fallback, ydotoold relative
//! motion, verified closed-loop move, click.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value as J, json};

const LIVE_MAX_AGE: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pos {
    pub x: f64,
    pub y: f64,
}

impl Pos {
    pub fn json(&self) -> J {
        json!({"x": num(self.x), "y": num(self.y)})
    }
}

/// Integral values print as integers, like the Python worker's JSON.
pub fn num(v: f64) -> J {
    if v.fract() == 0.0 && v.abs() < 9.0e15 { J::from(v as i64) } else { J::from(v) }
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn read_live(file: &Path) -> Option<J> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn xy(s: &J) -> Option<Pos> {
    Some(Pos { x: s.get("x")?.as_f64()?, y: s.get("y")?.as_f64()? })
}

/// Fresh telemetry from the KWin cursor script, newer than `after` (epoch seconds) if given.
pub fn live(file: &Path, after: Option<f64>, wait: f64) -> Option<Pos> {
    let until = Instant::now() + Duration::from_secs_f64(wait);
    loop {
        if let Some(s) = read_live(file) {
            let fresh = s.get("tag").and_then(J::as_str) == Some("live")
                && now() - s.get("alive_at").and_then(J::as_f64).unwrap_or(0.0) < LIVE_MAX_AGE
                && after.is_none_or(|a| s.get("time").and_then(J::as_f64).unwrap_or(0.0) > a);
            if fresh {
                if let Some(p) = xy(&s) {
                    return Some(p);
                }
            }
        }
        if Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

fn hex_tag() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Fallback: one-shot KWin script (same mechanism as new4-pointer).
pub fn pos_query(conn: &zbus::blocking::Connection, runtime: &Path, file: &Path) -> Result<Pos, String> {
    let tag = hex_tag();
    let name = format!("new4cursor_{tag}");
    let script: PathBuf = runtime.join(format!("{name}.js"));
    std::fs::write(
        &script,
        format!(
            "callDBus(\"org.new4.Cursor\",\"/org/new4/Cursor\",\"org.new4.Cursor\",\"Report\",JSON.stringify({{x:workspace.cursorPos.x,y:workspace.cursorPos.y,tag:\"{tag}\"}}));"
        ),
    )
    .map_err(|e| format!("write script: {e}"))?;
    let mut loaded = false;
    let res = (|| {
        let sid: i32 = kcall(conn, "/Scripting", "org.kde.kwin.Scripting", "loadScript", &(script.to_string_lossy().to_string(), name.clone()))?
            .body()
            .deserialize()
            .map_err(|e| e.to_string())?;
        if sid < 0 {
            return Err("KWin script load failed".to_string());
        }
        loaded = true;
        kcall(conn, &format!("/Scripting/Script{sid}"), "org.kde.kwin.Script", "run", &())?;
        let until = Instant::now() + Duration::from_millis(800);
        while Instant::now() < until {
            if let Some(s) = read_live(file) {
                if s.get("tag").and_then(J::as_str) == Some(tag.as_str()) {
                    if let Some(p) = xy(&s) {
                        return Ok(p);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("fresh cursor telemetry unavailable".to_string())
    })();
    if loaded {
        let _ = kcall(conn, "/Scripting", "org.kde.kwin.Scripting", "unloadScript", &(name.clone(),));
    }
    let _ = std::fs::remove_file(&script);
    res
}

fn kcall<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &zbus::blocking::Connection,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Result<zbus::Message, String> {
    conn.call_method(Some("org.kde.KWin"), path, Some(iface), method, body).map_err(|e| e.to_string())
}

/// ydotoold client: input_event records straight onto its datagram socket.
pub struct Ydo {
    path: PathBuf,
    sock: Option<UnixDatagram>,
}

impl Ydo {
    pub fn new(path: PathBuf) -> Self {
        Ydo { path, sock: None }
    }

    fn send(&mut self, events: &[(u16, u16, i32)]) -> Result<(), String> {
        if self.sock.is_none() {
            let s = UnixDatagram::unbound().map_err(|e| e.to_string())?;
            s.connect(&self.path).map_err(|e| format!("ydotoold socket {}: {e}", self.path.display()))?;
            self.sock = Some(s);
        }
        let s = self.sock.as_ref().unwrap();
        for &(t, c, v) in events {
            // struct input_event on 64-bit: timeval (2 x i64), u16 type, u16 code, i32 value
            let mut rec = [0u8; 24];
            rec[16..18].copy_from_slice(&t.to_ne_bytes());
            rec[18..20].copy_from_slice(&c.to_ne_bytes());
            rec[20..24].copy_from_slice(&v.to_ne_bytes());
            if let Err(e) = s.send(&rec) {
                self.sock = None;
                return Err(format!("ydotoold send: {e}"));
            }
        }
        Ok(())
    }

    pub fn rel(&mut self, dx: i64, dy: i64) -> Result<(), String> {
        let mut ev = Vec::with_capacity(3);
        if dx != 0 {
            ev.push((2, 0, dx as i32)); // EV_REL REL_X
        }
        if dy != 0 {
            ev.push((2, 1, dy as i32)); // EV_REL REL_Y
        }
        ev.push((0, 0, 0)); // EV_SYN SYN_REPORT
        self.send(&ev)
    }

    /// Press+release like `ydotool click 0xC0/0xC1`, each followed by SYN.
    pub fn click(&mut self, right: bool) -> Result<J, String> {
        let code = if right { 0x111 } else { 0x110 };
        self.send(&[(1, code, 1), (0, 0, 0), (1, code, 0), (0, 0, 0)])?;
        Ok(json!({"clicked": if right { "right" } else { "left" }, "driver": "ydotoold-socket"}))
    }
}

/// Exclusive non-blocking flock on the lock new4-pointer uses, released on drop.
pub struct PointerLock(#[allow(dead_code)] std::fs::File);

impl PointerLock {
    pub fn take(runtime: &Path) -> Result<Self, String> {
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(runtime.join("new4-pointer.lock"))
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!("[Errno 11] pointer lock busy: {}", std::io::Error::last_os_error()));
        }
        Ok(PointerLock(f))
    }
}

/// One step of the closed loop, exposed for tests: the relative units to send toward target.
pub fn step_units(dx: f64, dy: f64, gain: f64) -> (i64, i64) {
    use crate::geometry::py_round;
    let mut ux = py_round(dx / gain).clamp(-2000, 2000);
    if ux == 0 {
        ux = if dx > 0.0 { 1 } else { -1 };
    }
    let mut uy = py_round(dy / gain).clamp(-2000, 2000);
    if uy == 0 {
        uy = if dy > 0.0 { 1 } else if dy < 0.0 { -1 } else { 0 };
    }
    if dx == 0.0 {
        ux = 0;
    }
    (ux, uy)
}

/// Gain correction from observed motion along the dominant axis.
pub fn next_gain(gain: f64, sent: (i64, i64), before: Pos, after: Pos) -> f64 {
    let (s, seen) = if sent.0.abs() >= sent.1.abs() { (sent.0, after.x - before.x) } else { (sent.1, after.y - before.y) };
    if s != 0 && seen != 0.0 && (seen > 0.0) == (s > 0) { (seen / s as f64).clamp(0.25, 4.0) } else { gain }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_matches_python_rules() {
        assert_eq!(step_units(100.0, 0.0, 1.0), (100, 0));
        assert_eq!(step_units(0.0, -5.0, 1.0), (0, -5));
        assert_eq!(step_units(0.4, 0.4, 1.0), (1, 1)); // rounds to 0 -> forced unit step
        assert_eq!(step_units(-0.4, 0.0, 1.0), (-1, 0));
        assert_eq!(step_units(9000.0, -9000.0, 1.0), (2000, -2000));
        assert_eq!(step_units(5.0, 0.0, 2.0), (2, 0)); // 2.5 ties to even
    }

    #[test]
    fn gain_tracks_observed_motion() {
        let b = Pos { x: 0.0, y: 0.0 };
        assert_eq!(next_gain(1.0, (100, 0), b, Pos { x: 200.0, y: 0.0 }), 2.0);
        assert_eq!(next_gain(1.0, (100, 0), b, Pos { x: 1000.0, y: 0.0 }), 4.0);
        assert_eq!(next_gain(1.5, (100, 0), b, Pos { x: -50.0, y: 0.0 }), 1.5); // wrong direction: keep
        assert_eq!(next_gain(1.5, (0, 10), b, Pos { x: 0.0, y: 5.0 }), 0.5);
    }

    #[test]
    fn live_reads_fresh_and_rejects_stale() {
        let dir = std::env::temp_dir().join(format!("n4io-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("live.json");
        std::fs::write(&f, json!({"tag":"live","alive_at":now(),"time":now(),"x":10,"y":20}).to_string()).unwrap();
        assert_eq!(live(&f, None, 0.0), Some(Pos { x: 10.0, y: 20.0 }));
        assert_eq!(live(&f, Some(now() + 100.0), 0.0), None);
        std::fs::write(&f, json!({"tag":"live","alive_at":now()-60.0,"time":now(),"x":1,"y":2}).to_string()).unwrap();
        assert_eq!(live(&f, None, 0.0), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn integral_numbers_print_as_ints() {
        assert_eq!(Pos { x: 815.0, y: 142.0 }.json().to_string(), r#"{"x":815,"y":142}"#);
        assert_eq!(num(1.5), J::from(1.5));
    }
}
