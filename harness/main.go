// n4io-shadow: drives two New4 I/O workers (e.g. the Python new4-io-worker and the Rust
// n4-ioworker) with identical JSON-line requests and reports protocol parity, image validity
// and latency per op.
//
// Read-only by default (ping, pointer, capture jpeg/png). -move X,Y also moves the real pointer
// with each worker in turn (capture coordinates) and checks both land on the same spot.
package main

import (
	"bufio"
	"encoding/json"
	"flag"
	"fmt"
	"image"
	_ "image/jpeg"
	_ "image/png"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
)

type worker struct {
	name string
	cmd  *exec.Cmd
	in   io.WriteCloser
	out  *bufio.Scanner
	seq  int
}

func start(name, command string) (*worker, error) {
	cmd := exec.Command("sh", "-c", "exec "+command)
	cmd.Stderr = os.Stderr
	in, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	sc := bufio.NewScanner(out)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	return &worker{name: name, cmd: cmd, in: in, out: sc}, nil
}

type reply struct {
	ID     int             `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result"`
	Error  string          `json:"error"`
}

func (w *worker) call(req map[string]any, timeout time.Duration) (reply, time.Duration, error) {
	w.seq++
	req["id"] = w.seq
	b, _ := json.Marshal(req)
	t0 := time.Now()
	if _, err := w.in.Write(append(b, '\n')); err != nil {
		return reply{}, 0, err
	}
	done := make(chan error, 1)
	var r reply
	go func() {
		for w.out.Scan() {
			if err := json.Unmarshal(w.out.Bytes(), &r); err == nil && r.ID == w.seq {
				done <- nil
				return
			}
		}
		done <- fmt.Errorf("%s: worker exited", w.name)
	}()
	select {
	case err := <-done:
		return r, time.Since(t0), err
	case <-time.After(timeout):
		return r, time.Since(t0), fmt.Errorf("%s: timeout after %s", w.name, timeout)
	}
}

func (w *worker) close() { w.in.Close(); w.cmd.Wait() }

type stats map[string][]float64 // "op/impl" -> ms

func (s stats) add(op, impl string, d time.Duration) {
	k := op + "/" + impl
	s[k] = append(s[k], float64(d.Microseconds())/1000)
}

func pct(v []float64, p float64) float64 {
	c := append([]float64(nil), v...)
	sort.Float64s(c)
	i := int(p * float64(len(c)-1))
	return c[i]
}

func keys(raw json.RawMessage) []string {
	var m map[string]any
	if json.Unmarshal(raw, &m) != nil {
		return nil
	}
	var ks []string
	for k := range m {
		if k != "impl" && k != "jpeg" {
			ks = append(ks, k)
		}
	}
	sort.Strings(ks)
	return ks
}

func field(raw json.RawMessage, k string) any {
	var m map[string]any
	json.Unmarshal(raw, &m)
	return m[k]
}

func sameJSON(a, b json.RawMessage) bool {
	var x, y any
	if json.Unmarshal(a, &x) != nil || json.Unmarshal(b, &y) != nil {
		return false
	}
	xs, _ := json.Marshal(x) // Marshal sorts map keys, so this compares values, not formatting
	ys, _ := json.Marshal(y)
	return string(xs) == string(ys)
}

func checkImage(path string, raw json.RawMessage) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	cfg, format, err := image.DecodeConfig(f)
	if err != nil {
		return fmt.Errorf("decode %s: %w", path, err)
	}
	if _, err := f.Seek(0, 0); err != nil {
		return err
	}
	if _, _, err := image.Decode(f); err != nil { // full decode: catches a broken zlib/huffman stream
		return fmt.Errorf("full decode %s (%s): %w", path, format, err)
	}
	w, h := field(raw, "width"), field(raw, "height")
	if fmt.Sprint(w) != strconv.Itoa(cfg.Width) || fmt.Sprint(h) != strconv.Itoa(cfg.Height) {
		return fmt.Errorf("%s: reported %vx%v, file is %dx%d", path, w, h, cfg.Width, cfg.Height)
	}
	return nil
}

func main() {
	a := flag.String("a", "python3 new4-io-worker", "worker A command (reference)")
	b := flag.String("b", "", "worker B command (candidate)")
	n := flag.Int("n", 10, "rounds")
	dir := flag.String("dir", os.TempDir(), "where captures are written")
	mv := flag.String("move", "", "X,Y capture point to move to with each worker (moves the real pointer)")
	flag.Parse()
	if *b == "" {
		fmt.Fprintln(os.Stderr, "-b is required")
		os.Exit(2)
	}
	ws := []*worker{}
	for i, c := range []string{*a, *b} {
		w, err := start([]string{"A", "B"}[i], c)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		defer w.close()
		ws = append(ws, w)
	}
	st := stats{}
	fails := 0
	fail := func(f string, args ...any) { fails++; fmt.Printf("FAIL "+f+"\n", args...) }

	type op struct {
		name string
		req  func(impl string, round int) map[string]any
	}
	ops := []op{
		{"ping", func(string, int) map[string]any { return map[string]any{"op": "ping"} }},
		{"pointer", func(string, int) map[string]any { return map[string]any{"op": "pointer"} }},
		{"capture-jpeg", func(impl string, r int) map[string]any {
			return map[string]any{"op": "capture", "format": "jpeg", "quality": 70, "path": filepath.Join(*dir, fmt.Sprintf("shadow-%s-%d.jpg", impl, r))}
		}},
		{"capture-png", func(impl string, r int) map[string]any {
			return map[string]any{"op": "capture", "path": filepath.Join(*dir, fmt.Sprintf("shadow-%s-%d.png", impl, r))}
		}},
		{"bad-op", func(string, int) map[string]any { return map[string]any{"op": "bogus"} }},
	}
	for r := 0; r < *n; r++ {
		for _, o := range ops {
			var reps [2]reply
			for i, w := range ws {
				req := o.req(w.name, r)
				rep, d, err := w.call(req, 20*time.Second)
				if err != nil {
					fail("%s %s: %v", o.name, w.name, err)
					continue
				}
				st.add(o.name, w.name, d)
				reps[i] = rep
				if p, ok := req["path"].(string); ok && rep.OK {
					if err := checkImage(p, rep.Result); err != nil {
						fail("%s %s: %v", o.name, w.name, err)
					}
					os.Remove(p)
				}
			}
			A, B := reps[0], reps[1]
			if A.OK != B.OK {
				fail("%s round %d: ok A=%v B=%v (A err %q, B err %q)", o.name, r, A.OK, B.OK, A.Error, B.Error)
			} else if !A.OK && A.Error != B.Error {
				fail("%s round %d: error text A=%q B=%q", o.name, r, A.Error, B.Error)
			} else if A.OK && strings.Join(keys(A.Result), ",") != strings.Join(keys(B.Result), ",") {
				fail("%s round %d: result keys A=%v B=%v", o.name, r, keys(A.Result), keys(B.Result))
			}
			if o.name == "capture-jpeg" || o.name == "capture-png" {
				for _, k := range []string{"width", "height", "format", "backend"} {
					if fmt.Sprint(field(A.Result, k)) != fmt.Sprint(field(B.Result, k)) {
						fail("%s round %d: %s A=%v B=%v", o.name, r, k, field(A.Result, k), field(B.Result, k))
					}
				}
			}
			if o.name == "pointer" && !sameJSON(A.Result, B.Result) {
				fmt.Printf("note pointer round %d differs (pointer may have moved): A=%s B=%s\n", r, A.Result, B.Result)
			}
		}
	}
	if *mv != "" {
		xy := strings.Split(*mv, ",")
		x, _ := strconv.Atoi(xy[0])
		y, _ := strconv.Atoi(xy[1])
		var actual [2]string
		for i, w := range ws {
			// A fresh capture first so both map coordinates with the same frame.
			w.call(map[string]any{"op": "capture", "format": "jpeg", "path": filepath.Join(*dir, "shadow-move.jpg")}, 20*time.Second)
			// Start each worker away from the target so its closed loop really runs.
			if pre, _, err := w.call(map[string]any{"op": "move", "x": x - 100, "y": y}, 20*time.Second); err != nil || !pre.OK {
				fail("move %s (pre-position): err=%v reply=%q", w.name, err, pre.Error)
				continue
			}
			rep, d, err := w.call(map[string]any{"op": "move", "x": x, "y": y}, 20*time.Second)
			if err != nil || !rep.OK {
				fail("move %s: err=%v reply=%q", w.name, err, rep.Error)
				continue
			}
			st.add("move", w.name, d)
			act, _ := json.Marshal(field(rep.Result, "actual"))
			actual[i] = string(act)
			fmt.Printf("move %s -> actual %s verified=%v iterations=%v\n", w.name, act, field(rep.Result, "verified"), field(rep.Result, "iterations"))
			if it, _ := field(rep.Result, "iterations").(float64); it < 1 || field(rep.Result, "verified") != true {
				fail("move %s: closed loop did not run or verify (iterations=%v)", w.name, field(rep.Result, "iterations"))
			}
		}
		os.Remove(filepath.Join(*dir, "shadow-move.jpg"))
		if actual[0] != actual[1] {
			fail("move landed differently: A=%s B=%s", actual[0], actual[1])
		}
	}

	var ks []string
	for k := range st {
		ks = append(ks, k)
	}
	sort.Strings(ks)
	fmt.Printf("\n%-18s %4s %9s %9s %9s\n", "op/impl", "n", "p50 ms", "p95 ms", "max ms")
	for _, k := range ks {
		v := st[k]
		fmt.Printf("%-18s %4d %9.2f %9.2f %9.2f\n", k, len(v), pct(v, .5), pct(v, .95), pct(v, 1))
	}
	if fails > 0 {
		fmt.Printf("\n%d parity failure(s)\n", fails)
		os.Exit(1)
	}
	fmt.Println("\nparity: OK")
}
