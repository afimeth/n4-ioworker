//! New4 persistent Wayland I/O worker (KDE/KWin), Rust port of a Python worker.
//!
//! A gateway process keeps one of these running and talks JSON lines over stdin/stdout:
//!   {"id":1,"op":"capture","path":"/abs/out.png"} -> {"id":1,"ok":true,"result":{...}}
//!   {"id":2,"op":"pointer"}                        -> {"id":2,"ok":true,"result":{"x":..,"y":..}}
//!   {"id":3,"op":"move","x":100,"y":200}           -> {"id":3,"ok":true,"result":{verified move}}
//!   {"id":4,"op":"click","button":"left"} / {"id":5,"op":"ping"}
//! Errors come back as {"id":..,"ok":false,"error":"..."}. One request at a time.
//! Same protocol and result fields as the Python worker, so it is a drop-in replacement.

mod capture;
mod geometry;
mod pointer;
mod turbo;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value as J, json};

use geometry::{Frame, Output as Out};
use pointer::{Pos, Ydo};

/// Run a program with a hard timeout (kills it on expiry).
pub fn run_with_timeout(prog: &str, args: &[&str], env: &[(&str, &str)], limit: Duration) -> Result<Output, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().map_err(|e| e.to_string()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{prog} timed out after {}s", limit.as_secs()));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

struct Worker {
    runtime: PathBuf,
    live_file: PathBuf,
    surface: (i64, i64),
    parts: usize,
    bus: Option<zbus::blocking::Connection>,
    ydo: Ydo,
    layout: Option<(Instant, Vec<Out>)>,
    last: Option<(u32, u32)>,
}

impl Worker {
    fn new() -> Self {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
        let ydo = std::env::var_os("YDOTOOL_SOCKET").map(PathBuf::from).unwrap_or_else(|| runtime.join(".ydotool_socket"));
        let env_i = |k: &str, d: i64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        Worker {
            live_file: runtime.join("new4-kwin-pointer.json"),
            runtime,
            surface: (env_i("NEW4_SURFACE_W", 1920), env_i("NEW4_SURFACE_H", 1080)),
            parts: cpus.clamp(1, 8),
            bus: None,
            ydo: Ydo::new(ydo),
            layout: None,
            last: None,
        }
    }

    fn bus(&mut self) -> Result<&zbus::blocking::Connection, String> {
        if self.bus.is_none() {
            let c = zbus::blocking::connection::Builder::session()
                .and_then(|b| b.method_timeout(Duration::from_millis(5000)).build())
                .map_err(|e| format!("session bus: {e}"))?;
            self.bus = Some(c);
        }
        Ok(self.bus.as_ref().unwrap())
    }

    // ---------- layout ----------
    fn wayland_display(&self) -> String {
        if let Ok(v) = std::env::var("WAYLAND_DISPLAY") {
            if !v.is_empty() {
                return v;
            }
        }
        let mut names: Vec<String> = std::fs::read_dir(&self.runtime)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("wayland-") && n[8..].starts_with(|c: char| c.is_ascii_digit()) && !n.ends_with(".lock"))
            .collect();
        names.sort();
        names.into_iter().next().unwrap_or_default()
    }

    fn read_layout(&self) -> Result<Vec<Out>, String> {
        let wd = self.wayland_display();
        if wd.is_empty() {
            return Err("no wayland socket".into());
        }
        let rt = self.runtime.to_string_lossy().to_string();
        let out = run_with_timeout(
            "kscreen-doctor",
            &["-j"],
            &[("XDG_RUNTIME_DIR", &rt), ("WAYLAND_DISPLAY", &wd), ("QT_QPA_PLATFORM", "wayland")],
            Duration::from_secs(3),
        )?;
        let v: J = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        Ok(parse_layout(&v))
    }

    fn layout(&mut self) -> Vec<Out> {
        if let Some((t, v)) = &self.layout {
            if t.elapsed() < Duration::from_secs(5) {
                return v.clone();
            }
        }
        let v = self.read_layout().unwrap_or_default();
        self.layout = Some((Instant::now(), v.clone()));
        v
    }

    fn frame(&mut self) -> Option<Frame> {
        let outs = self.layout();
        geometry::frame(&outs, self.last)
    }

    // ---------- pointer ----------
    fn pos(&mut self, after: Option<f64>, wait: f64) -> Result<Pos, String> {
        if let Some(p) = pointer::live(&self.live_file, after, wait) {
            return Ok(p);
        }
        let (rt, lf) = (self.runtime.clone(), self.live_file.clone());
        pointer::pos_query(self.bus()?, &rt, &lf)
    }

    fn move_logical(&mut self, tx: i64, ty: i64) -> Result<J, String> {
        let _lock = pointer::PointerLock::take(&self.runtime)?; // same lock as new4-pointer
        let initial = self.pos(None, 0.0)?;
        let mut last = initial;
        let mut gain = 1.0f64; // flat accel profile => 1 unit = 1 px; corrected from observed motion
        let (txf, tyf) = (tx as f64, ty as f64);
        for i in 0..32 {
            let (dx, dy) = (txf - last.x, tyf - last.y);
            if dx == 0.0 && dy == 0.0 {
                return Ok(json!({
                    "initial": initial.json(), "target": {"x": tx, "y": ty}, "actual": last.json(),
                    "iterations": i, "gain": (gain * 1000.0).round_ties_even() / 1000.0,
                    "verified": true, "driver": "ydotoold-socket",
                }));
            }
            let units = pointer::step_units(dx, dy, gain);
            let before = last;
            let moved_at = pointer::now();
            self.ydo.rel(units.0, units.1)?;
            last = self.pos(Some(moved_at), 0.15)?;
            gain = pointer::next_gain(gain, units, before, last);
        }
        Err(format!("target not reached: {}", last.json()))
    }

    fn move_to(&mut self, px: i64, py: i64) -> Result<J, String> {
        let f = self.frame();
        let (lx, ly) = geometry::to_logical(f.as_ref(), px, py, self.surface).map_err(|e| e.to_string())?;
        let mut r = self.move_logical(lx, ly)?;
        r["capture_target"] = json!({"x": px, "y": py});
        Ok(r)
    }

    fn pointer(&mut self) -> Result<J, String> {
        let p = self.pos(None, 0.0)?;
        let f = self.frame();
        Ok(match geometry::to_capture(f.as_ref(), p.x, p.y) {
            Some((x, y)) => json!({"x": x, "y": y, "logical": p.json()}),
            None => p.json(),
        })
    }

    // ---------- capture ----------
    fn capture(&mut self, path: &str, jpeg: bool, quality: u8) -> Result<J, String> {
        let t0 = Instant::now();
        let grabbed = self.bus().and_then(capture::grab);
        let r = match grabbed {
            Ok(raw) => capture::encode(&raw, path, jpeg, quality, self.parts, t0.elapsed())?,
            Err(_) => capture::via_helper(path, jpeg, quality)?,
        };
        let dim = |k: &str| r.get(k).and_then(J::as_u64).map(|v| v as u32);
        self.last = match (dim("width"), dim("height")) {
            (Some(w), Some(h)) => Some((w, h)),
            _ => None,
        };
        Ok(r)
    }

    fn handle(&mut self, q: &J) -> Result<J, String> {
        let int = |k: &str| -> Result<i64, String> {
            let v = q.get(k).ok_or_else(|| format!("'{k}'"))?;
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .ok_or_else(|| format!("invalid literal for int(): {v}"))
        };
        match q.get("op").and_then(J::as_str) {
            Some("capture") => {
                let path = q.get("path").map(|p| p.as_str().map(str::to_owned).unwrap_or_else(|| p.to_string())).ok_or("'path'")?;
                let jpeg = q.get("format").and_then(J::as_str) == Some("jpeg");
                let quality = q.get("quality").and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(70).clamp(30, 95);
                self.capture(&path, jpeg, quality as u8)
            }
            Some("pointer") => self.pointer(),
            Some("move") => {
                let (x, y) = (int("x")?, int("y")?);
                self.move_to(x, y)
            }
            Some("click") => self.ydo.click(q.get("button").and_then(J::as_str) == Some("right")),
            Some("ping") => Ok(json!({"pid": std::process::id(), "impl": "rust", "jpeg": if turbo::available() { "libturbojpeg" } else { "jpeg-encoder" }})),
            _ => Err("unsupported op".into()),
        }
    }
}

fn parse_layout(v: &J) -> Vec<Out> {
    let mut outs = Vec::new();
    for o in v.get("outputs").and_then(J::as_array).into_iter().flatten() {
        if o.get("enabled") == Some(&J::Bool(false)) {
            continue;
        }
        let cur = o.get("currentModeId");
        let Some(m) = o.get("modes").and_then(J::as_array).and_then(|ms| ms.iter().find(|m| m.get("id") == cur)) else { continue };
        let sc = o.get("scale").and_then(J::as_f64).filter(|s| *s != 0.0).unwrap_or(1.0);
        let g = |v: Option<&J>| v.and_then(J::as_f64);
        let (Some(x), Some(y), Some(w), Some(h)) =
            (g(o.pointer("/pos/x")), g(o.pointer("/pos/y")), g(m.pointer("/size/width")), g(m.pointer("/size/height")))
        else {
            continue;
        };
        outs.push(Out { x, y, w: w / sc, h: h / sc, scale: sc, enabled: o.get("enabled") == Some(&J::Bool(true)) });
    }
    outs
}

fn main() {
    let mut w = Worker::new();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(q) = serde_json::from_str::<J>(&line) else { continue };
        let id = q.get("id").cloned().unwrap_or(J::Null);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.handle(&q)))
            .unwrap_or_else(|p| Err(format!("internal error: {}", p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default())));
        let out = match res {
            Ok(r) => json!({"id": id, "ok": true, "result": r}),
            Err(e) => json!({"id": id, "ok": false, "error": e.chars().take(300).collect::<String>()}),
        };
        if writeln!(stdout, "{out}").and_then(|_| stdout.flush()).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_parsing_keeps_absent_enabled_and_drops_false() {
        let v = json!({"outputs": [
            {"name": "Virtual", "pos": {"x": 1920, "y": 0}, "scale": 2, "currentModeId": "a",
             "modes": [{"id": "a", "size": {"width": 2528, "height": 1170}}]},
            {"name": "HDMI", "enabled": true, "pos": {"x": 0, "y": 0}, "scale": 2, "currentModeId": "b",
             "modes": [{"id": "x", "size": {"width": 1, "height": 1}}, {"id": "b", "size": {"width": 2528, "height": 1170}}]},
            {"name": "Off", "enabled": false, "pos": {"x": 0, "y": 0}, "currentModeId": "c",
             "modes": [{"id": "c", "size": {"width": 800, "height": 600}}]},
            {"name": "NoMode", "pos": {"x": 0, "y": 0}, "currentModeId": "z", "modes": []}
        ]});
        let outs = parse_layout(&v);
        assert_eq!(outs.len(), 2);
        assert_eq!(outs[0], Out { x: 1920.0, y: 0.0, w: 1264.0, h: 585.0, scale: 2.0, enabled: false });
        assert!(outs[1].enabled);
    }

    #[test]
    fn unknown_op_and_bad_args() {
        let mut w = Worker::new();
        assert_eq!(w.handle(&json!({"op": "nope"})).unwrap_err(), "unsupported op");
        assert_eq!(w.handle(&json!({"op": "move", "y": 1})).unwrap_err(), "'x'");
        assert!(w.handle(&json!({"op": "ping"})).unwrap()["pid"].is_u64());
    }

    #[test]
    fn timeout_kills_child() {
        let t = Instant::now();
        let e = run_with_timeout("sleep", &["5"], &[], Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("timed out") && t.elapsed() < Duration::from_secs(2));
    }
}
