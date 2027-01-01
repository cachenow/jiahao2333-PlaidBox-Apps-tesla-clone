// SPDX-License-Identifier: AGPL-3.0-or-later
package main

import (
	"bytes"
	"context"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"sync/atomic"
	"testing"
	"time"
)

func TestAddresses(t *testing.T) {
	for in, want := range map[string]string{
		" 192.168.3.30 ": "192.168.3.30", "10.0.0.6:47989": "10.0.0.6",
		"172.16.0.8:50000": "172.16.0.8:50000", "127.0.0.1": "127.0.0.1",
	} {
		a, err := parseAddress(in)
		if err != nil || a.String() != want {
			t.Errorf("address %q: %q %v", in, a.String(), err)
		}
	}
	for _, in := range []string{"", "bad..name", "224.0.0.1", "::", "[ff02::1]", "0.0.0.0", "192.168.02.2",
		"127.1.2", "10.1.0.4:65536", "10.1.0.4:01234", "10.1.0.4:80", "10.0.0.1/path", "https://192.168.3.3"} {
		if _, err := parseAddress(in); err == nil {
			t.Errorf("unexpected address %q", in)
		}
	}
}

func TestSessionBelongsToPairedAddress(t *testing.T) {
	a := address{"10.0.0.4", 47989}
	for u, want := range map[string]bool{
		"rtsp://10.0.0.4:48010": true, "rtspenc://10.0.0.4:48010/": true,
		"rtsp://10.0.0.4:48010/extra": false, "rtsp://10.0.0.5:48010": false,
		"rtsp://10.0.0.4:48010/?transport=udp": false, "rtsp://10.0.0.4:80": false,
		"https://10.0.0.4:48010": false, "rtsp://10.0.0.4": false,
	} {
		if _, _, valid := a.sessionURL(context.Background(), u); valid != want {
			t.Errorf("session address %q", u)
		}
	}
}

func TestReplyAndLibrary(t *testing.T) {
	b := []byte("<root status_code=\"200\"><hostname>Lab</hostname><appversion>7.1.431.-1</appversion>" +
		"<App><AppTitle>桌面 &amp; 工作区</AppTitle><ID>42</ID></App><App><AppTitle>Motion</AppTitle><ID>43</ID></App></root>")
	r, e := decodeReply(b)
	if e != nil || len(r.Apps) != 2 || r.Apps[0].Title != "桌面 & 工作区" || r.Apps[1].ID != 43 || !versionFormat.MatchString(r.AppVersion) {
		t.Fatal("XML mapping", e)
	}
	if _, e = decodeReply([]byte("<root status_code=\"403\"/>")); !errors.Is(e, errRevoked) {
		t.Fatal("permission error")
	}
	if _, e = decodeReply([]byte("<html>invalid</html>")); e == nil {
		t.Fatal("wrong document accepted")
	}
	if versionFormat.MatchString("7.1.1.1 extra") {
		t.Fatal("invalid version")
	}
}

func TestLaunchRequiresUserChoice(t *testing.T) {
	a := address{"127.0.0.1", basePort}
	q := command{App: 3, Width: 1280, Height: 720, FPS: 30, Kbps: 6000}
	r := reply{AppVersion: "7.1.431.-1", Current: 8}
	if _, e := a.launch(context.Background(), nil, r, q); e == nil {
		t.Fatal("busy host accepted")
	}
	r.Current = 3
	if _, e := a.launch(context.Background(), nil, r, q); e == nil {
		t.Fatal("should require resume")
	}
	r.Current = 0
	q.Width = 1920
	if _, e := a.launch(context.Background(), nil, r, q); e == nil {
		t.Fatal("mismatched resolution")
	}
}

func TestStoragePrivacy(t *testing.T) {
	root := storage(t.TempDir())
	a := address{"192.168.1.2", basePort}
	id := &identity{Address: a.String(), Name: "Lab", ID: "0000000000000001", Port: 47984, Server: []byte("fixture"), Key: []byte("fixture-only")}
	if err := root.save(id); err != nil {
		t.Fatal(err)
	}
	got, e := root.load(a)
	if e != nil || got.Name != "Lab" || !bytes.Equal(got.Key, id.Key) {
		t.Fatal("identity roundtrip", e)
	}
	if runtime.GOOS != "windows" {
		info, err := os.Stat(root.path(a))
		if err != nil || info.Mode().Perm() != 0600 {
			t.Fatal("expected private file permissions")
		}
	}
	items, e := root.list()
	pub, _ := json.Marshal(items)
	if e != nil || string(pub) != "[{\"address\":\"192.168.1.2\",\"name\":\"Lab\"}]" {
		t.Fatal("unexpected public metadata")
	}
	if e = os.WriteFile(root.path(a), []byte("{"), 0600); e != nil {
		t.Fatal(e)
	}
	if _, e = root.load(a); !errors.Is(e, errStorage) {
		t.Fatal("damaged pairing data")
	}
	if e = os.Remove(root.path(a)); e != nil {
		t.Fatal(e)
	}
	if item, e := root.load(a); e != nil || item != nil {
		t.Fatal("removed record")
	}
}

type shortWriter struct{}

func (shortWriter) Write(p []byte) (int, error) { return len(p) - 1, nil }

func TestLocalFraming(t *testing.T) {
	b := new(bytes.Buffer)
	if sendPacket(b, 'J', []byte("frame")) != nil {
		t.Fatal("send")
	}
	pkt := append([]byte(nil), b.Bytes()...)
	k, p, e := readPacket(b)
	if k != 'J' || string(p) != "frame" || e != nil {
		t.Fatal("tag or length")
	}
	if e := sendPacket(shortWriter{}, 'A', []byte("part")); e != io.ErrShortWrite {
		t.Fatal("partial write")
	}
	for _, bad := range [][]byte{pkt[:2], pkt[:len(pkt)-1], {'V', 1, 0, 0, 0}} {
		if _, _, e := readPacket(bytes.NewReader(bad)); e == nil {
			t.Fatal("accepted truncated or oversized frame")
		}
	}
	for kind, size := range []int{0, 5, 3, 5, 3, 4, 13, 1, 2, 10, 15, 3} {
		if kind == 0 {
			continue
		}
		p := make([]byte, size)
		p[0] = byte(kind)
		if size > 1 {
			p[1] = 1
		}
		if !validInput(p) || validInput(p[:len(p)-1]) {
			t.Errorf("input type %d", kind)
		}
	}
	if validInput([]byte{9}) || validInput(nil) || validInput(append([]byte{8}, make([]byte, 513)...)) {
		t.Fatal("invalid inputs")
	}
}

func TestPairingMessages(t *testing.T) {
	b := []byte{1, 0, 0, 1, 244}
	for _, s := range []string{"/pair", "field=example", "public", "text/plain", "sample"} {
		b = be.AppendUint32(b, uint32(len(s)))
		b = append(b, s...)
	}
	p, e := parseStep(b)
	if e != nil || !p.secure || p.path != "/pair" || p.timeout != 500*time.Millisecond || string(p.body) != "sample" {
		t.Fatal("protocol step", e)
	}
	for _, x := range [][]byte{b[:5], b[:len(b)-1], append(b, 0), bytes.Replace(b, []byte("/pair"), []byte("/play"), 1)} {
		if _, e := parseStep(x); e == nil {
			t.Fatal("bad step")
		}
	}
}

func TestAuthenticatedLoopback(t *testing.T) {
	test := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/applist":
			io.WriteString(w, "<root status_code=\"200\"><App><ID>1</ID><AppTitle>Lab</AppTitle></App></root>")
		case "/redirect":
			http.Redirect(w, r, "/applist", http.StatusFound)
		default:
			http.Error(w, "unknown", 404)
		}
	}))
	defer test.Close()
	c := test.TLS.Certificates[0]
	leaf := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: c.Certificate[0]})
	id := &identity{ID: "0000000000000001", Port: test.Listener.Addr().(*net.TCPAddr).Port, Server: leaf, Certificate: leaf, Key: testKey(t, c.PrivateKey)}
	a := address{"127.0.0.1", basePort}
	r, e := a.library(context.Background(), id)
	if e != nil || len(r.Apps) != 1 || r.Apps[0].Title != "Lab" {
		t.Fatal("loopback API", e)
	}
	if _, e = a.api(context.Background(), id, "/redirect", nil); e == nil {
		t.Fatal("followed unexpected redirect")
	}
	id.Server = nil
	if _, e = a.library(context.Background(), id); !errors.Is(e, errPin) {
		t.Fatal("missing paired server certificate")
	}
}

func testKey(t *testing.T, testOnly any) []byte {
	t.Helper()
	b, e := x509.MarshalPKCS8PrivateKey(testOnly)
	if e != nil {
		t.Fatal(e)
	}
	return pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: b})
}

func TestHttpScope(t *testing.T) {
	s := server{web: t.TempDir()}
	for _, name := range []string{"index.html", "overlay.js", "layer.js", "private.js"} {
		if e := os.WriteFile(filepath.Join(s.web, name), []byte("ok"), 0600); e != nil {
			t.Fatal(e)
		}
	}
	// ServeFile canonicalizes the explicit index name to the containing directory.
	for route, code := range map[string]int{
		"/": 200, "/?v=1": 200, "/index.html?v=1": 301, "/overlay.js": 200, "/layer.js": 200,
		"/unknown": 404, "/private.js": 404, "/service/run": 404, "/bin/moonlightd": 404,
	} {
		w := httptest.NewRecorder()
		r := httptest.NewRequest(http.MethodGet, "http://"+endpoint+route, nil)
		s.handle(w, r)
		if w.Code != code {
			t.Error(route, w.Code)
		}
		if code == 301 && w.Header().Get("Location") != "./?v=1" {
			t.Fatal("canonical index location")
		}
		if code == 200 && (w.Header().Get("X-Frame-Options") != "DENY" || w.Header().Get("Cache-Control") != "no-store") {
			t.Fatal("missing headers")
		}
	}
	r := httptest.NewRequest(http.MethodGet, "http://"+endpoint+"/session", nil)
	if sameOrigin(r) {
		t.Fatal("empty origin")
	}
	r.Header.Set("Origin", "http://"+endpoint)
	if !sameOrigin(r) {
		t.Fatal("local origin")
	}
	r.Host = "localhost"
	if sameOrigin(r) {
		t.Fatal("unrecognized host")
	}
	w := httptest.NewRecorder()
	s.handle(w, r)
	if w.Code != http.StatusForbidden {
		t.Fatal("unexpected host")
	}
}

func TestDirectHostListOnOpenAndReentry(t *testing.T) {
	var visible atomic.Bool
	visible.Store(true)
	srv := &server{data: storage(t.TempDir()), stopping: context.Background(), visible: func(context.Context) observation {
		if visible.Load() {
			return expected
		}
		return changed
	}}
	h := httptest.NewServer(http.HandlerFunc(srv.handle))
	defer h.Close()
	ws := dialUI(t, h)
	defer ws.Close()
	expectReady(t, ws)
	other := dialUI(t, h)
	assertType(t, other, "busy")
	other.Close()
	if err := ws.WriteJSON(command{Op: "hosts"}); err != nil {
		t.Fatal(err)
	}
	assertType(t, ws, "hosts")
	visible.Store(false)
	// A hidden static list must not permit a remote launch.
	if err := ws.WriteJSON(command{Op: "play", Address: "127.0.0.1"}); err != nil {
		t.Fatal(err)
	}
	assertType(t, ws, "inactive")
	visible.Store(true)
	if err := ws.WriteJSON(command{Op: "hosts"}); err != nil {
		t.Fatal(err)
	}
	assertType(t, ws, "hosts")
	ws.Close()
	srv.sessions.Wait()
	next := dialUI(t, h)
	defer next.Close()
	expectReady(t, next)
	if err := next.WriteJSON(command{Op: "hosts"}); err != nil {
		t.Fatal(err)
	}
	assertType(t, next, "hosts")
}
func TestIdleListStopsProbesOnForegroundLoss(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	probe, endProbe := context.WithCancel(ctx)
	defer endProbe()
	s := &session{srv: &server{visible: func(context.Context) observation { return unknown }}, task: endProbe}
	s.listIdle.Store(true)
	done := make(chan struct{})
	go func() {
		defer close(done)
		s.guard(ctx, cancel, resumeStamp{})
	}()
	select {
	case <-probe.Done():
	case <-time.After(3 * time.Second):
		t.Fatal("computer probes did not stop")
	}
	if ctx.Err() != nil || s.revoked.Load() || s.allowed.Load() {
		t.Fatal("idle session must be local and inactive")
	}
	cancel()
	<-done
}

func TestForegroundUnavailableStopsSession(t *testing.T) {
	srv := &server{data: storage(t.TempDir()), stopping: context.Background(), visible: func(context.Context) observation { return unknown }}
	h := httptest.NewServer(http.HandlerFunc(srv.handle))
	defer h.Close()
	ws := dialUI(t, h)
	defer ws.Close()
	expectReady(t, ws)
	assertType(t, ws, "view-unknown")
	if _, _, err := ws.ReadMessage(); err == nil {
		t.Fatal("no foreground check")
	}
}
func TestStreamingBufferReuse(t *testing.T) {
	b := new(bytes.Buffer)
	picture := bytes.Repeat([]byte{0x44}, 15+1920*1080*3/2)
	samples := []byte{12, 34, 56, 78}
	if sendPacket(b, 'Y', picture) != nil || sendPacket(b, 'A', samples) != nil || sendPacket(b, 'L', nil) != nil {
		t.Fatal("stream fixture")
	}
	frame, err := readFrame(b, nil)
	if err != nil || len(frame) != len(picture)+1 || frame[0] != 'Y' || !bytes.Equal(frame[1:], picture) {
		t.Fatal("planar frame truncated")
	}
	next, err := readFrame(b, frame)
	if err != nil || &next[0] != &frame[0] || !bytes.Equal(next, append([]byte{'A'}, samples...)) {
		t.Fatal("stale frame bytes after audio")
	}
	next, err = readFrame(b, next)
	if err != nil || len(next) != 1 || next[0] != 'L' {
		t.Fatal("empty message")
	}
}

func foregroundTest(context.Context) observation { return expected }
