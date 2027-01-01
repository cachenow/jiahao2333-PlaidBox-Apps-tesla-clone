// SPDX-License-Identifier: AGPL-3.0-or-later
package main

import (
	"bytes"
	"context"
	"encoding/pem"
	"image"
	"image/jpeg"
	"image/png"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"golang.org/x/net/dns/dnsmessage"
)

func TestSupportedModes(t *testing.T) {
	defaults := command{Op: "play", Width: 1280, Height: 720, FPS: 30, Codec: "h264", Kbps: 6000, App: 12}
	for _, size := range [][2]int{{960, 540}, {1280, 720}, {1600, 900}, {1920, 1080}, {1280, 800}, {1920, 1200}} {
		for _, fps := range []int{30, 60} {
			for _, cfg := range []struct {
				codec        string
				mask, format uint32
			}{{"h264", 1, 1}, {"hevc", 256, 256}, {"av1", 65536, 4096}} {
				q := defaults
				q.Width, q.Height, q.FPS, q.Codec, q.Gamepads = size[0], size[1], fps, cfg.codec, 15
				if got, err := streamParameters(q, cfg.mask); err != nil || got != cfg.format {
					t.Fatalf("%+v: %v %d", q, err, got)
				}
				if _, err := streamParameters(q, 1); cfg.mask != 1 && err == nil {
					t.Fatal("accepted codec not provided by host")
				}
				q.Compat = true
				_, err := streamParameters(q, cfg.mask)
				if (err == nil) != (q.Codec != "av1" && fps == 30 && q.Height <= 1080) {
					t.Fatalf("compatibility rule %+v", q)
				}
				q.Planar = true
				_, err = streamParameters(q, cfg.mask)
				if (err == nil) != (q.Codec != "av1") {
					t.Fatalf("direct presentation rule %+v", q)
				}
				q.Compat = false
				if _, err = streamParameters(q, cfg.mask); err == nil {
					t.Fatal("planar without compatibility")
				}
			}
		}
	}
	for n, mutate := range []func(*command){
		func(p *command) { p.Width++ }, func(p *command) { p.Height = 0 }, func(p *command) { p.FPS = 120 },
		func(p *command) { p.App = -1 }, func(p *command) { p.Kbps = 999 }, func(p *command) { p.Kbps = 60001 },
		func(p *command) { p.Gamepads = 16 }, func(p *command) { p.Codec = "hdr" }, func(p *command) { p.App = 1 << 31 },
	} {
		q := defaults
		mutate(&q)
		if _, err := streamParameters(q, ^uint32(0)); err == nil {
			t.Errorf("invalid mode #%d accepted", n)
		}
	}
}
func TestConfirmSameRunningApplication(t *testing.T) {
	q := command{Op: "quit", App: 42, Confirm: 42}
	info := reply{Pair: 1, Current: 42}
	if !canQuit(q, info) {
		t.Fatal("matching confirmation")
	}
	for _, m := range []reply{{Pair: 1, Current: 41}, {Pair: 0, Current: 42}, {Pair: 1}, {}} {
		if canQuit(q, m) {
			t.Fatal("accepted outdated or unauthenticated confirmation")
		}
	}
	q.Confirm = 0
	if canQuit(q, info) {
		t.Fatal("confirmation missing")
	}
	q.Op = "play"
	q.Confirm = 42
	if canQuit(q, info) {
		t.Fatal("play can never cancel")
	}
	p := describe(address{"192.168.1.1", basePort}, reply{Codec: 0x10101, State: "SUNSHINE_SERVER_FREE"}, 52*time.Millisecond)
	if p["hevc"] != true || p["av1"] != true || p["sunshine"] != true || p["elapsed"] != int64(52) {
		t.Fatal("incorrect status", p)
	}
}
func TestStrictInputBounds(t *testing.T) {
	good := [][]byte{{1, 127, 254, 0, 0}, {2, 5, 0}, {5, 0x7b, 1, 15}, {7}, {9, 1, 9, 0, 0, 0, 0, 0, 0, 1}, {10, 3, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}, {11, 0xff, 0xfe}, append([]byte{8}, []byte("组合键 OK")...)}
	for i, b := range good {
		if !validInput(b) {
			t.Errorf("valid input %d", i)
		}
	}
	bad := [][]byte{{0}, {1, 127, 255, 0, 0}, {2, 0, 0}, {2, 6, 1}, {2, 5, 2}, {5, 0, 1, 0}, {5, 80, 0, 16}, {7, 8}, {8, 0}, {8, 0xc0}, {9, 5, 1, 0, 0, 0, 0, 0, 0, 1}, {9, 1, 10, 0, 0, 0, 0, 0, 0, 1}, {10, 4, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}, {10, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}, {11, 1}, {12}}
	for i, b := range bad {
		if validInput(b) {
			t.Errorf("invalid input %d", i)
		}
	}
}

func TestOverlayReaderBoundaries(t *testing.T) {
	// Exercise real WebSocket framing, including a max-size tile fragment.
	// The test consumer stands in for the private pipe to the local worker.
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	input := make(chan []byte, 4)
	work := make(chan command, 1)
	h := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		up := websocket.Upgrader{CheckOrigin: sameOrigin}
		ws, err := up.Upgrade(w, r, nil)
		if err != nil {
			t.Error(err)
			cancel()
			return
		}
		defer ws.Close()
		s := &session{ws: ws, input: input, work: work}
		s.allowed.Store(true)
		s.singlePad.Store(true)
		s.reader(ctx, cancel)
	}))
	defer h.Close()
	ws := dialUI(t, h)
	defer ws.Close()
	tile := tileTestChunk(16384, 16384, 0)
	layer := []byte{15, 1, 0, 50, 1, 0, 0, 0, 0, 0, 1, 0, 1, 23, 255, 255}
	button := []byte{2, 1, 0}
	tooLong := append([]byte{8}, bytes.Repeat([]byte{'x'}, 513)...)
	for _, b := range [][]byte{tooLong, tile, tileTestChunk(1, 1, 1), layer, button} {
		if err := ws.WriteMessage(websocket.BinaryMessage, b); err != nil {
			t.Fatal(err)
		}
	}
	for _, want := range [][]byte{tile, layer, button} {
		select {
		case got := <-input:
			if !bytes.Equal(got, want) {
				t.Fatalf("expected %d (%d), got %d (%d)", want[0], len(want), got[0], len(got))
			}
		case <-time.After(3 * time.Second):
			t.Fatal("worker did not get valid input")
		}
	}
	// Valid JSON just above the text cap must never reach the work queue.
	msg := []byte("{\"op\":\"hosts\"}")
	msg = append(msg, bytes.Repeat([]byte{' '}, 2049-len(msg))...)
	if err := ws.WriteMessage(websocket.TextMessage, msg); err != nil {
		t.Fatal(err)
	}
	select {
	case <-ctx.Done():
	case <-work:
		t.Fatal("accepted oversized text command")
	case <-time.After(3 * time.Second):
		t.Fatal("reader did not stop")
	}
}
func TestDiscoveryAcceptsOnlyTheAnnouncingPeer(t *testing.T) {
	w := wireless{netip.MustParseAddr("192.168.9.5"), netip.MustParsePrefix("192.168.9.0/24")}
	src := netip.MustParseAddrPort("192.168.9.8:5353")
	var q dnsmessage.Message
	if err := q.Unpack(discoveryQuestion()); err != nil || len(q.Questions) != 1 || q.Questions[0].Name.String() != serviceName || q.Questions[0].Class != 0x8001 || q.Questions[0].Type != dnsmessage.TypePTR {
		t.Fatal("unicast PTR query")
	}
	name := dnsmessage.MustNewName("ORBIT." + serviceName)
	host := dnsmessage.MustNewName("pc.local.")
	hdr := func(n dnsmessage.Name) dnsmessage.ResourceHeader {
		return dnsmessage.ResourceHeader{Name: n, Class: dnsmessage.ClassINET, TTL: 45}
	}
	msg := dnsmessage.Message{Header: dnsmessage.Header{Response: true, Authoritative: true}, Answers: []dnsmessage.Resource{
		{Header: hdr(dnsmessage.MustNewName(serviceName)), Body: &dnsmessage.PTRResource{PTR: name}}},
		Additionals: []dnsmessage.Resource{
			{Header: hdr(name), Body: &dnsmessage.SRVResource{Port: 47989, Target: host}},
			{Header: hdr(host), Body: &dnsmessage.AResource{A: [4]byte{192, 168, 9, 22}}},
		}}
	packet, err := msg.Pack()
	if err != nil {
		t.Fatal(err)
	}
	if d, ok := hostFromAnnouncement(packet, src, w); !ok || d.Address != "192.168.9.8" || d.Name != "ORBIT" {
		t.Fatal("DNS-SD", d)
	}
	for _, s := range []string{"192.168.10.8:5353", "192.168.9.5:5353", "192.168.9.8:53", "127.0.0.1:5353"} {
		if _, ok := hostFromAnnouncement(packet, netip.MustParseAddrPort(s), w); ok {
			t.Error("unexpected sender", s)
		}
	}
	msg.Additionals[0].Header.TTL = 0
	gone, _ := msg.Pack()
	for _, b := range [][]byte{packet[:len(packet)-1], nil, discoveryQuestion(), gone, make([]byte, 4097)} {
		if _, ok := hostFromAnnouncement(b, src, w); ok {
			t.Error("unexpected record")
		}
	}
}

func imageBytes(t *testing.T, kind string, w, h int) []byte {
	t.Helper()
	var data bytes.Buffer
	im := image.NewGray(image.Rect(0, 0, w, h))
	var err error
	if kind == "png" {
		err = png.Encode(&data, im)
	} else {
		err = jpeg.Encode(&data, im, nil)
	}
	if err != nil {
		t.Fatal(err)
	}
	return data.Bytes()
}
func TestBoundedArtwork(t *testing.T) {
	for _, kind := range []string{"png", "jpeg"} {
		if !validCover(imageBytes(t, kind, 300, 400)) || validCover(imageBytes(t, kind, 8, 9)) || validCover(imageBytes(t, kind, 2100, 100)) || validCover(imageBytes(t, kind, 1800, 1600)) {
			t.Fatal("image bounds", kind)
		}
	}
	for _, p := range [][]byte{nil, []byte("<svg/>"), make([]byte, 1048577)} {
		if validCover(p) {
			t.Fatal("invalid picture")
		}
	}
}

// Exercise the exact trusted loopback TLS, websocket and protocol code using
// ephemeral servers. No real host, pairing record or device signals are needed.
func TestPairedLibraryAndCovers(t *testing.T) {
	art := imageBytes(t, "png", 64, 96)
	var count atomic.Int32
	pc := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/serverinfo":
			w.Write([]byte(`<root status_code="200"><appversion>7.1.431.0</appversion><hostname>ORBIT</hostname><PairStatus>1</PairStatus><state>SUNSHINE_SERVER_FREE</state><ServerCodecModeSupport>65793</ServerCodecModeSupport></root>`))
		case "/applist":
			w.Write([]byte(`<root status_code="200"><App><ID>72</ID><AppTitle>Orbit</AppTitle></App></root>`))
		case "/appasset":
			count.Add(1)
			if r.URL.Query().Get("appid") != "72" || r.URL.Query().Get("AssetType") != "2" || r.URL.Query().Get("AssetIdx") != "0" {
				t.Error("wrong artwork request")
				return
			}
			w.Write(art)
		default:
			t.Error("unrequested endpoint")
			http.NotFound(w, r)
		}
	}))
	defer pc.Close()
	c := pc.TLS.Certificates[0]
	leaf := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: c.Certificate[0]})
	a := address{"127.0.0.1", basePort}
	id := &identity{ID: "0000000000000001", Address: a.String(), Name: "ORBIT", Port: pc.Listener.Addr().(*net.TCPAddr).Port, Server: leaf, Certificate: leaf, Key: testKey(t, c.PrivateKey)}

	s := &server{data: storage(t.TempDir()), core: filepath.Join(t.TempDir(), "core"), stopping: context.Background(), visible: foregroundTest}
	if err := s.data.save(id); err != nil {
		t.Fatal(err)
	}
	h := httptest.NewServer(http.HandlerFunc(s.handle))
	defer h.Close()
	ws := dialUI(t, h)
	defer ws.Close()
	expectReady(t, ws)
	send := func(q command) {
		if err := ws.WriteJSON(q); err != nil {
			t.Fatal(err)
		}
	}
	send(command{Op: "open", Address: a.String()})
	msg := assertType(t, ws, "apps")
	epoch := uint32(msg["catalog"].(float64))
	if epoch == 0 || msg["name"] != "ORBIT" || msg["hevc"] != true || msg["av1"] != true {
		t.Fatal(msg)
	}
	send(command{Op: "details", Address: a.String()})
	assertType(t, ws, "details")
	send(command{Op: "images", Catalog: epoch + 1, Images: []int{72}})
	send(command{Op: "images", Catalog: epoch, Images: []int{71, 72, 72, 73}})
	k, frame, err := ws.ReadMessage()
	if err != nil || k != websocket.BinaryMessage || len(frame) < 9 || frame[0] != 'B' || be.Uint32(frame[1:]) != epoch || be.Uint32(frame[5:]) != 72 || !bytes.Equal(frame[9:], art) || count.Load() != 1 {
		t.Fatal("binary cover", err, count.Load())
	}
	send(command{Op: "hosts"})
	assertType(t, ws, "hosts")
	if got := assertType(t, ws, "availability"); got["online"] != true || got["address"] != a.String() {
		t.Fatal(got)
	}
}
func expectReady(t *testing.T, ws *websocket.Conn) {
	t.Helper()
	if msg := assertType(t, ws, "ready"); msg["version"] != version {
		t.Fatal("version mismatch")
	}
}
func dialUI(t *testing.T, h *httptest.Server) *websocket.Conn {
	t.Helper()
	dial := websocket.Dialer{NetDialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", h.Listener.Addr().String())
	}}
	c, _, err := dial.Dial("ws://"+endpoint+"/session", http.Header{"Origin": {"http://" + endpoint}})
	if err != nil {
		t.Fatal(err)
	}
	return c
}
func assertType(t *testing.T, ws *websocket.Conn, kind string) event {
	t.Helper()
	ws.SetReadDeadline(time.Now().Add(5 * time.Second))
	var received event
	if err := ws.ReadJSON(&received); err != nil || received["type"] != kind {
		t.Fatalf("want %s, got %v: %v", kind, received, err)
	}
	return received
}
func TestWakeInvalidatesActiveSession(t *testing.T) {
	for _, name := range []string{"s3_resume", "wake"} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()

			s := &server{data: storage(t.TempDir()), core: filepath.Join(root, "core"), stopping: context.Background(), visible: foregroundTest}
			h := httptest.NewServer(http.HandlerFunc(s.handle))
			defer h.Close()
			ws := dialUI(t, h)
			defer ws.Close()
			expectReady(t, ws)
			if err := os.WriteFile(filepath.Join(root, name), []byte("fast:100\n"), 0600); err != nil {
				t.Fatal(err)
			}
			assertType(t, ws, "wake")
			if _, _, e := ws.ReadMessage(); e == nil {
				t.Fatal("old session alive")
			}
			s.sessions.Wait()
			next := dialUI(t, h)
			defer next.Close()
			expectReady(t, next)
		})
	}
}

// Simulate the PlaidBox service being restarted while a DataGetValueRequest
// is in flight. Loss of service must terminate immediately, never resume
// streaming, and never report a stale foreground decision.
func TestRestartCancelsForegroundQuery(t *testing.T) {
	for _, startup := range []bool{true, false} {
		stopCtx, stop := context.WithCancel(context.Background())
		queried := make(chan struct{}, 1)
		once := !startup
		read := func(ctx context.Context) observation {
			if once {
				once = false
				return expected
			}
			select {
			case queried <- struct{}{}:
			default:
			}
			<-ctx.Done()
			return unknown
		}
		s := &server{data: storage(t.TempDir()), stopping: stopCtx, visible: read}
		h := httptest.NewServer(http.HandlerFunc(s.handle))
		ws := dialUI(t, h)
		expectReady(t, ws)
		select {
		case <-queried:
		case <-time.After(3 * time.Second):
			stop()
			t.Fatal("no foreground check")
		}
		stop()
		ws.SetReadDeadline(time.Now().Add(time.Second))
		if _, b, e := ws.ReadMessage(); e == nil {
			t.Fatalf("stale event %s", b)
		} else if te, ok := e.(net.Error); ok && te.Timeout() {
			t.Fatal("socket left open")
		}
		ws.Close()
		s.sessions.Wait()
		req := httptest.NewRequest("GET", "http://"+endpoint+"/session", nil)
		res := httptest.NewRecorder()
		s.handle(res, req)
		if res.Code != http.StatusServiceUnavailable {
			t.Fatal("server reopened during shutdown")
		}
		h.Close()
	}
}
