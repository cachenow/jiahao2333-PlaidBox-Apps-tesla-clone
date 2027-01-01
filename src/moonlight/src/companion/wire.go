// SPDX-License-Identifier: AGPL-3.0-or-later
package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"io"
	"os/exec"
	"sync"
	"time"
	"unicode/utf8"
)

var be = binary.BigEndian

const maxPacket = 8 << 20

var errWire = errors.New("串流核心返回了无效数据")
var errCore = errors.New("串流核心未能运行，请检查安装包和系统依赖库")

type child struct {
	cmd    *exec.Cmd
	input  io.WriteCloser
	output io.ReadCloser
	once   sync.Once
	quit   chan struct{}
}

func spawn(ctx context.Context, path, mode string) (*child, error) {
	c := &child{cmd: exec.Command(path, mode), quit: make(chan struct{})}
	c.cmd.Env = []string{"PATH=/usr/bin:/bin", "LANG=C"}
	if mode != "--pair" {
		c.cmd.Env = append(c.cmd.Env, "DISPLAY=:0", "PIPEWIRE_RUNTIME_DIR=/var/run/pipewire",
			"PIPEWIRE_CONFIG_NAME=client.conf", "MESA_SHADER_CACHE_DISABLE=true")
	}
	var e error
	c.input, e = c.cmd.StdinPipe()
	if e != nil {
		return nil, errCore
	}
	c.output, e = c.cmd.StdoutPipe()
	if e != nil {
		c.input.Close()
		return nil, errCore
	}
	if c.cmd.Start() != nil {
		c.input.Close()
		c.output.Close()
		return nil, errCore
	}
	go func() {
		select {
		case <-ctx.Done():
			c.interrupt()
		case <-c.quit:
		}
	}()
	return c, nil
}
func (c *child) interrupt() {
	c.once.Do(func() {
		c.input.Close()
		go func() {
			select {
			case <-c.quit:
			case <-time.After(2200 * time.Millisecond):
				_ = c.cmd.Process.Kill()
			}
		}()
	})
}
func (c *child) finish() {
	c.interrupt()
	c.output.Close()
	_ = c.cmd.Wait()
	close(c.quit)
}

func sendPacket(w io.Writer, tag byte, b []byte) error {
	if len(b) > maxPacket {
		return errWire
	}
	d := make([]byte, len(b)+5)
	d[0] = tag
	be.PutUint32(d[1:], uint32(len(b)))
	copy(d[5:], b)
	n, e := w.Write(d)
	if e == nil && n != len(d) {
		return io.ErrShortWrite
	}
	return e
}
func readPacket(r io.Reader) (byte, []byte, error) {
	frame, err := readFrame(r, nil)
	if err != nil {
		return 0, nil, err
	}
	return frame[0], frame[1:], nil
}

// readFrame prefixes the output with the original tag so the WebSocket
// can write directly. The caller must finish using it before reusing dst.
func readFrame(r io.Reader, dst []byte) ([]byte, error) {
	var h [5]byte
	if _, e := io.ReadFull(r, h[:]); e != nil {
		return nil, errCore
	}
	n := be.Uint32(h[1:])
	if n > maxPacket {
		return nil, errWire
	}
	end := int(n) + 1
	if cap(dst) < end {
		capacity := min(maxPacket+1, (end+16383)&^16383)
		dst = make([]byte, end, capacity)
	} else {
		dst = dst[:end]
	}
	dst[0] = h[0]
	if _, e := io.ReadFull(r, dst[1:]); e != nil {
		return nil, errCore
	}
	return dst, nil
}

type step struct {
	secure                   bool
	timeout                  time.Duration
	path, query, contentType string
	leaf, body               []byte
}

func parseStep(p []byte) (step, error) {
	if len(p) < 25 || p[0] > 1 {
		return step{}, errWire
	}
	s := step{secure: p[0] == 1, timeout: time.Duration(be.Uint32(p[1:])) * time.Millisecond}
	p = p[5:]
	var fields [5][]byte
	for i := range fields {
		if len(p) < 4 {
			return step{}, errWire
		}
		n := be.Uint32(p)
		p = p[4:]
		if int64(n) > int64(len(p)) {
			return step{}, errWire
		}
		fields[i] = p[:n]
		p = p[n:]
	}
	if len(p) != 0 {
		return step{}, errWire
	}
	s.path = string(fields[0])
	s.query = string(fields[1])
	s.leaf = fields[2]
	s.contentType = string(fields[3])
	s.body = fields[4]
	switch s.path {
	case "/serverinfo", "/pair", "/unpair":
	default:
		return step{}, errWire
	}
	return s, nil
}

func allowedInput(p []byte, single bool) bool {
	if !validInput(p) {
		return false
	}
	if !single || (p[0] != 10 && p[0] != 12) {
		return true
	}
	return p[1] == 0 && p[2] <= 1
}

func validInput(p []byte) bool {
	if len(p) > 0 && p[0] == 14 {
		return validTileChunk(p)
	}
	if len(p) < 1 || len(p) > 513 {
		return false
	}
	sizes := [...]int{0, 5, 3, 5, 3, 4, 13, 1, 0, 10, 15, 3, 19}
	if p[0] == 13 || p[0] == 15 {
		return validLayout(p)
	}
	if p[0] == 8 {
		return len(p) > 1 && utf8.Valid(p[1:]) && bytes.IndexByte(p[1:], 0) < 0
	}
	if int(p[0]) >= len(sizes) || len(p) != sizes[p[0]] {
		return false
	}
	switch p[0] {
	case 1:
		return be.Uint16(p[1:]) < 32767 && be.Uint16(p[3:]) < 32767
	case 2:
		return p[1] >= 1 && p[1] <= 5 && p[2] <= 1
	case 5:
		return p[1] != 0 && p[2] <= 1 && p[3] <= 15
	case 9:
		return p[1] >= 1 && p[1] <= 4 && p[2] < 10
	case 12:
		if id := be.Uint32(p[15:]); id == 0 || id > 0x7fffffff {
			return false
		}
		fallthrough
	case 10:
		return p[1] < 4 && p[2] <= 15
	}
	return true
}
