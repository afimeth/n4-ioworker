# n4-ioworker: proof of concept

A persistent I/O worker for KDE Plasma on Wayland. An agent (or any program) starts it once and sends JSON
lines on stdin: capture the screen, read the pointer, move it, click. It is a Rust port of a Python worker and
keeps the same protocol.

- `src/geometry.rs`: capture pixels <-> KWin logical coordinates, with mixed scales and gaps between monitors
- `src/capture.rs`: KWin ScreenShot2 grab, parallel-deflate PNG, JPEG
- `src/turbo.rs`: libjpeg-turbo through dlopen, pure-Rust fallback (`N4IO_NO_TURBO=1` forces it)
- `src/pointer.rs`: live cursor position, ydotoold events, closed-loop move
- `harness/`: Go tool that sends identical requests to two workers and compares results and latency

```
cargo test
cargo build --release
echo '{"id":1,"op":"capture","path":"/tmp/out.png"}' | ./target/release/n4-ioworker
```

Capture needs a running KWin session that allows ScreenShot2 for this binary; move and click need `ydotoold`.
The unit tests cover the geometry and the encoders, not a live desktop. The Python worker is not included here.
