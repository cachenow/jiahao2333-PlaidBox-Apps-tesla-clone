// SPDX-License-Identifier: AGPL-3.0-or-later
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"github.com/gorilla/websocket"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

const endpoint = "127.0.0.1:49542"
const version = "2.5.2"

type command struct {
	Op          string `json:"op"`
	Address     string `json:"address"`
	App         int    `json:"app"`
	Width       int    `json:"width"`
	Height      int    `json:"height"`
	FPS         int    `json:"fps"`
	Kbps        int    `json:"kbps"`
	Resume      bool   `json:"resume"`
	Compat      bool   `json:"compat"`
	Planar      bool   `json:"planar"`
	Codec       string `json:"codec"`
	KeepAudio   bool   `json:"keepAudio"`
	Gamepads    int    `json:"gamepads"`
	SinglePad   bool   `json:"singlePad"`
	NativeVideo int    `json:"nativeVideo"`
	NativeAudio bool   `json:"nativeAudio"`
	NativePad   bool   `json:"nativePad"`
	PadSwap     bool   `json:"padSwap"`
	PadDeadzone int    `json:"padDeadzone"`
	Confirm     int    `json:"confirm"`
	Catalog     uint32 `json:"catalog"`
	Images      []int  `json:"images"`
}

type event map[string]any
type server struct {
	data      storage
	web, core string
	visible   func(context.Context) observation
	locale    func(context.Context) string
	window    func(context.Context, windowAction) (bool, bool)
	busy      atomic.Bool
	stopping  context.Context
	admission sync.Mutex
	sessions  sync.WaitGroup
}
type session struct {
	ws         *websocket.Conn
	srv        *server
	input      chan []byte
	work       chan command
	windowWork chan windowAction
	sizing     atomic.Bool
	active     atomic.Bool
	listIdle   atomic.Bool // last completed reply displayed the local computer list
	writeLock  sync.Mutex
	revoked    atomic.Bool
	allowed    atomic.Bool
	singlePad  atomic.Bool
	background sync.Mutex
	task       context.CancelFunc
	covers     *coverQueue
	generation uint32
}

func (srv *server) viewBlock(ctx context.Context) string {
	if srv.visible != nil {
		switch srv.visible(ctx) {
		case expected:
			return ""
		case changed:
			return "inactive"
		}
	}
	return "view-unknown"
}
func (s *session) send(k int, v []byte) error {
	s.writeLock.Lock()
	defer s.writeLock.Unlock()
	if s.revoked.Load() {
		return context.Canceled
	}
	_ = s.ws.SetWriteDeadline(time.Now().Add(1800 * time.Millisecond))
	return s.ws.WriteMessage(k, v)
}
func (s *session) emit(msg event) error {
	b, e := json.Marshal(msg)
	if e != nil {
		return e
	}
	return s.send(websocket.TextMessage, b)
}
func (s *session) reader(ctx context.Context, cancel context.CancelFunc) {
	defer cancel()
	// Only local texture chunks may exceed the old command budget.
	s.ws.SetReadLimit(maxTileMessage)
	_ = s.ws.SetReadDeadline(time.Now().Add(24 * time.Second))
	s.ws.SetPongHandler(func(string) error { return s.ws.SetReadDeadline(time.Now().Add(24 * time.Second)) })
	for {
		k, b, e := s.ws.ReadMessage()
		if e != nil {
			return
		}
		if k == websocket.BinaryMessage {
			if s.revoked.Load() || !s.allowed.Load() || !allowedInput(b, s.singlePad.Load()) {
				continue
			}
			select {
			case s.input <- b:
			case <-ctx.Done():
				return
			default:
				// A full refresh may need several ordered chunks per tile.
				// Backpressure the socket briefly rather than growing the
				// queue, dropping a button release or losing a partial tile.
				select {
				case s.input <- b:
				case <-ctx.Done():
					return
				case <-time.After(150 * time.Millisecond):
					return
				}
			}
			continue
		}
		var q command
		if len(b) > 2048 || json.Unmarshal(b, &q) != nil {
			return
		}
		if q.Op == "stop" {
			return
		}
		if ctx.Err() != nil || s.revoked.Load() {
			return
		}
		if action := windowAction(q.Op); action == windowRead || action == windowRestore || action == windowMaximize {
			toggle := action != windowRead
			if toggle && !s.sizing.CompareAndSwap(false, true) {
				continue
			}
			select {
			case s.windowWork <- action:
			default:
				if toggle {
					s.sizing.Store(false)
				}
			}
			continue
		}
		if q.Op == "images" {
			s.queueImages(q)
			continue
		}
		if !s.active.CompareAndSwap(false, true) {
			continue
		}
		select {
		case s.work <- q:
		case <-ctx.Done():
			return
		}
	}
}

// PlaidBox writes both files after S3. Observe only their metadata in the
// service directory. A stale stream must never regain the input channel.
type resumeStamp [2]struct{ MTime, Size int64 }

func (srv *server) resumeStamp() (stamp resumeStamp) {
	if !filepath.IsAbs(srv.core) {
		return
	}
	for i, name := range []string{"s3_resume", "wake"} {
		f, e := os.Lstat(filepath.Join(filepath.Dir(srv.core), name))
		if e == nil && f.Mode().IsRegular() {
			stamp[i].MTime = f.ModTime().UnixNano()
			stamp[i].Size = f.Size()
		}
	}
	return
}

// Serialize the terminal UI event against media delivery. Once revoked,
// no pending picture or worker error may overwrite the reason for stopping.
func (s *session) revoke(reason string) {
	s.allowed.Store(false)
	s.writeLock.Lock()
	defer s.writeLock.Unlock()
	if s.revoked.Swap(true) {
		return
	}
	_ = s.ws.SetWriteDeadline(time.Now().Add(800 * time.Millisecond))
	_ = s.ws.WriteJSON(event{"type": reason})
}
func (s *session) guard(ctx context.Context, cancel context.CancelFunc, before resumeStamp) {
	defer cancel()
	poll := time.NewTicker(750 * time.Millisecond)
	defer poll.Stop()
	ping := time.NewTicker(8 * time.Second)
	defer ping.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ping.C:
			if s.ws.WriteControl(websocket.PingMessage, nil, time.Now().Add(time.Second)) != nil {
				return
			}
		case <-poll.C:
			if s.srv.resumeStamp() != before {
				s.revoke("wake")
				return
			}
			if blocked := s.srv.viewBlock(ctx); blocked != "" {
				// QtCar may keep the list page alive while hiding Chromium.
				// Stop its status probes. No media, input or command is active.
				// A new remote action must pass its own foreground check.
				if !s.active.Load() && s.listIdle.Load() && !s.allowed.Load() {
					s.stopTasks()
					continue
				}
				if ctx.Err() == nil {
					s.revoke(blocked)
				}
				return
			}
		}
	}
}
func (s *session) run(ctx context.Context, q command) (event, error) {
	srv := s.srv
	// A details dialog overlays the current view and should not cancel
	// cover loading or in-progress PC status updates.
	if q.Op != "details" && q.Op != "diagnose" {
		s.stopTasks()
	}
	if ctx.Err() != nil || s.revoked.Load() {
		return nil, context.Canceled
	}
	if q.Op == "hosts" {
		return s.list(ctx)
	}
	if q.Op == "discover" {
		if blocked := srv.viewBlock(ctx); blocked != "" {
			return event{"type": blocked}, nil
		}
		found, wifi := discover(ctx)
		return event{"type": "discovery", "devices": found, "wifi": wifi}, nil
	}
	a, e := parseAddress(q.Address)
	if e != nil {
		return nil, e
	}
	if blocked := srv.viewBlock(ctx); blocked != "" {
		return event{"type": blocked}, nil
	}
	if q.Op == "forget" {
		e = os.Remove(srv.data.path(a))
		if e != nil && !errors.Is(e, os.ErrNotExist) {
			return nil, errStorage
		}
		return s.list(ctx)
	}
	if q.Op != "open" && q.Op != "pair" && q.Op != "play" && q.Op != "quit" && q.Op != "details" && q.Op != "diagnose" {
		return nil, errors.New("不支持的操作")
	}
	ctx = traceAction(ctx)
	getTrace(ctx).diagnostic = q.Op == "diagnose"
	id, e := srv.data.load(a)
	if e != nil && q.Op == "diagnose" {
		return networkReport(ctx, a, nil, reply{}, 0, e), nil
	}
	if e != nil {
		return nil, e
	}
	begin := time.Now()
	info, e := a.probe(ctx, id)
	elapsed := time.Since(begin)
	if q.Op == "diagnose" {
		return networkReport(ctx, a, id, info, elapsed, e), nil
	}
	if e != nil {
		return nil, e
	}
	if id == nil {
		if q.Op != "pair" {
			return event{"type": "unpaired", "address": a.String(), "name": info.Name}, nil
		}
		id, e = a.pair(ctx, srv.core, info, func(pin string) error {
			return s.emit(event{"type": "pin", "address": a.String(), "name": info.Name, "pin": pin})
		})
		if e != nil {
			return nil, e
		}
		if e = srv.data.save(id); e != nil {
			return nil, e
		}
		begin = time.Now()
		info, e = a.probe(ctx, id)
		elapsed = time.Since(begin)
		if e != nil {
			return nil, e
		}
	}
	if q.Op == "details" {
		out := describe(a, info, elapsed)
		out["type"] = "details"
		return out, nil
	}
	if q.Op == "quit" {
		if !canQuit(q, info) {
			return nil, errors.New("主机会话已变化，请刷新列表后再确认结束")
		}
		if ctx.Err() != nil || s.revoked.Load() {
			return nil, context.Canceled
		}
		if blocked := srv.viewBlock(ctx); blocked != "" {
			return event{"type": blocked}, nil
		}
		reply, err := a.api(ctx, id, "/cancel", baseArgs(id.ID))
		if err != nil {
			return nil, err
		}
		if reply.Cancel != 1 {
			return nil, errors.New("主机没有确认结束应用，请检查 Sunshine")
		}
		info, e = a.probe(ctx, id)
		if e != nil {
			return nil, e
		}
		if info.Current != 0 {
			return nil, errors.New("主机仍有运行中的会话，请稍后刷新")
		}
	}
	if q.Op == "play" {
		if q.Compat {
			if _, e := streamParameters(q, info.Codec); e != nil {
				return nil, e
			}
			// Check optional system libraries before asking the PC to launch an app.
			check, cancel := context.WithTimeout(ctx, 4*time.Second)
			checkMode := "--check-compat"
			if q.Codec == "hevc" {
				checkMode = "--check-hevc"
			}
			if q.Planar {
				checkMode = "--check-planar"
				if q.Codec == "hevc" {
					checkMode = "--check-planar-hevc"
				}
			}
			cmd := exec.CommandContext(check, srv.core, checkMode)
			cmd.Env = []string{"PATH=/usr/bin:/bin", "LANG=C"}
			err := cmd.Run()
			cancel()
			if err != nil {
				if q.Planar {
					return nil, errors.New("本机无法加载 FFmpeg 6 解码库。请切换 H.264 和自动解码。")
				}
				return nil, errors.New("本机无法加载兼容解码库。请检查 FFmpeg 6 和 libjpeg-turbo，或切换 H.264 和自动解码。")
			}
		}
		b, e := a.launch(ctx, id, info, q)
		if e != nil {
			return nil, e
		}
		if ctx.Err() != nil || s.revoked.Load() {
			return nil, context.Canceled
		}
		if blocked := srv.viewBlock(ctx); blocked != "" {
			return event{"type": blocked}, nil
		}
		s.singlePad.Store(q.SinglePad)
		e = s.stream(ctx, appendNative(b, q), q.Compat, q.Planar)
		return event{"type": "stopped"}, e
	}
	lib, e := a.library(ctx, id)
	if e != nil {
		return nil, e
	}
	out := describe(a, info, elapsed)
	out["type"] = "apps"
	out["apps"] = lib.Apps
	out["catalog"] = s.beginCovers(ctx, a, id, lib.Apps)
	return out, nil
}
func (s *session) stream(parent context.Context, start []byte, compat, planar bool) error {
	ctx, cancel := context.WithCancel(parent)
	mode := "--stream"
	if compat {
		mode = "--stream-compat"
		if planar {
			mode = "--stream-planar"
		}
	}
	c, e := spawn(ctx, s.srv.core, mode)
	if e != nil {
		cancel()
		return e
	}
	defer c.finish()
	defer cancel()
	if sendPacket(c.input, 'S', start) != nil {
		return errCore
	}
	defer s.allowed.Store(false)
	go func() {
		for {
			select {
			case <-ctx.Done():
				return
			case p := <-s.input:
				if !s.allowed.Load() || s.revoked.Load() || sendPacket(c.input, 'I', p) != nil {
					cancel()
					return
				}
			}
		}
	}()
	var frame []byte
	lastStage := 0
	for {
		frame, e = readFrame(c.output, frame)
		if e != nil {
			return e
		}
		if ctx.Err() != nil || s.revoked.Load() {
			return context.Canceled
		}
		tag, p := frame[0], frame[1:]
		switch tag {
		case 'V', 'A', 'J', 'Y':
			e = s.send(websocket.BinaryMessage, frame)
		case 'Z':
			return errors.New("本机兼容解码失败。请检查系统解码库和主机输出，或切换 H.264 和自动解码。")
		case 'T', 'H', 'L', 'N', 'M', 'R', 'D', 'U', 'B':
			if tag == 'T' {
				lastStage, _ = strconv.Atoi(string(p))
			}
			if tag == 'L' {
				s.allowed.Store(true)
			}
			e = s.emit(event{"type": "stage", "tag": string(tag), "value": string(p)})
		case 'E', 'F':
			return stageFailure(lastStage, string(p))
		case 'X':
			if string(p) == "0" {
				return nil
			}
			return fmt.Errorf("串流已断开（%s），请检查网络连接和主机状态", p)
		default:
			return errWire
		}
		if e != nil {
			return errors.New("触屏端接收超时")
		}
	}
}
func sameOrigin(r *http.Request) bool {
	return r.Host == endpoint && r.Header.Get("Origin") == "http://"+endpoint
}
func (srv *server) handle(w http.ResponseWriter, r *http.Request) {
	if r.Host != endpoint || r.Method != "GET" {
		http.Error(w, "Unavailable", 403)
		return
	}
	if r.URL.Path != "/session" {
		name := strings.TrimPrefix(r.URL.Path, "/")
		if name == "" {
			name = "index.html"
		}
		switch name {
		case "index.html", "app.css", "app.js", "stream.js", "link.js", "audio.js", "overlay.js", "layer.js", "moon.svg", "logo.svg", "controls.js", "ui.js", "model.js", "i18n.js":
		default:
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("X-Frame-Options", "DENY")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Referrer-Policy", "no-referrer")
		w.Header().Set("Content-Security-Policy", "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; connect-src 'self' ws://"+endpoint+"; form-action 'none'")
		http.ServeFile(w, r, filepath.Join(srv.web, name))
		return
	}
	// Serialize admission with final shutdown, including the HTTP upgrade.
	srv.admission.Lock()
	if srv.stopping != nil && srv.stopping.Err() != nil {
		srv.admission.Unlock()
		http.Error(w, "Service stopping", http.StatusServiceUnavailable)
		return
	}
	srv.sessions.Add(1)
	srv.admission.Unlock()
	defer srv.sessions.Done()
	up := websocket.Upgrader{CheckOrigin: sameOrigin, HandshakeTimeout: 4 * time.Second}
	ws, e := up.Upgrade(w, r, nil)
	if e != nil {
		return
	}
	defer ws.Close()
	if !srv.busy.CompareAndSwap(false, true) {
		_ = ws.WriteJSON(event{"type": "busy"})
		return
	}
	defer srv.busy.Store(false)
	ctx, cancel := context.WithCancel(srv.stopping)
	defer cancel()
	s := &session{ws: ws, srv: srv, work: make(chan command, 1), windowWork: make(chan windowAction, 2), input: make(chan []byte, 256)}
	// Capture before notifying the page, so a wake concurrent with the
	// first host request cannot become the new baseline.
	before := srv.resumeStamp()
	// PlaidBox and QtCar decide whether the app may open. The first
	// message advertises this session only, never a previous stream.
	greeting := event{"type": "ready", "version": version, "native": 1}
	if srv.locale != nil {
		if locale := srv.locale(ctx); locale != "" {
			greeting["locale"] = locale
		}
	}
	if ctx.Err() != nil || s.emit(greeting) != nil {
		return
	}
	go s.windowLoop(ctx)
	go s.reader(ctx, cancel)
	go s.guard(ctx, cancel, before)
	defer s.stopTasks()
	for {
		select {
		case <-ctx.Done():
			return
		case q := <-s.work:
			msg, err := s.run(ctx, q)
			s.listIdle.Store(err == nil && msg["type"] == "hosts")
			s.active.Store(false)
			if ctx.Err() != nil {
				return
			}
			if err != nil {
				msg = event{"type": "error", "message": err.Error()}
			}
			if s.emit(msg) != nil {
				return
			}
		}
	}
}

func main() {
	ver := flag.Bool("version", false, "show build version")
	role := flag.String("role", "", "ui or engine")
	data := flag.String("data", "/opt/games/var/Plugin.moonlight.stream", "private data directory")
	web := flag.String("web", "/opt/games/usr/appstore/webapps/moonlight.stream/http", "application assets")
	core := flag.String("core", "/run/appstore/services/moonlight.stream/moonlight-core", "path to bundled streaming worker")
	flag.Parse()
	if *ver {
		fmt.Println("moonlightd", version)
		return
	}
	vehicle := &vehicleState{dial: connectDisplay}
	defer vehicle.close()
	if os.Geteuid() == 0 {
		fmt.Fprintln(os.Stderr, "Run as the assigned non-root service account")
		os.Exit(1)
	}
	if !filepath.IsAbs(*core) || !filepath.IsAbs(*data) || !filepath.IsAbs(*web) || (*role == "engine" && (os.MkdirAll(*data, 0700) != nil || os.Chmod(*data, 0700) != nil)) {
		fmt.Fprintln(os.Stderr, "Check private storage and installation paths")
		os.Exit(1)
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	srv := &server{data: storage(*data), core: *core, web: *web, visible: vehicle.view, locale: vehicle.locale, window: vehicle.window, stopping: ctx}
	if err := srv.serve(*role); err != nil {
		fmt.Fprintln(os.Stderr, "Moonlight service unavailable:", *role)
		os.Exit(1)
	}
}
