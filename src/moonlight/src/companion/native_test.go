// SPDX-License-Identifier: AGPL-3.0-only
package main

import (
	"bytes"
	"testing"
)

func TestNativeWorkerOptions(t *testing.T) {
	for _, tc := range []struct {
		name   string
		q      command
		result []byte
	}{
		{"24 client", command{}, nil},
		{"unchanged web", command{Codec: "av1", NativeVideo: 1}, nil},
		{"unsupported", command{Codec: "vpx", NativeVideo: 2}, nil},
		{"unexpected mode", command{Codec: "h264", NativeVideo: 4}, nil},
		{"compat jpeg", command{NativeVideo: 1, Compat: true}, nil},
		{"native video and pad only", command{Codec: "hevc", NativeVideo: 2, Compat: true, Planar: true, NativeAudio: true, NativePad: true, PadSwap: true, Gamepads: 1, SinglePad: true, PadDeadzone: 28}, []byte{0x25, 26, 28}},
		{"auto ignores stale audio setting", command{Codec: "h264", NativeVideo: 1, NativeAudio: true, PadDeadzone: 55}, []byte{0x25, 1, 13}},
		{"only native pad", command{NativePad: true, SinglePad: true, PadDeadzone: 3}, []byte{0x25, 8, 3}},
		{"audio never enables native output", command{NativeAudio: true}, nil},
		{"no duplicated controllers", command{NativePad: true, SinglePad: true, Gamepads: 3}, nil},
		{"multiple players", command{NativePad: true, Gamepads: 1}, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			b := []byte{9, 8, 6, 7}
			if got := appendNative(b, tc.q); !bytes.Equal(got, append([]byte{9, 8, 6, 7}, tc.result...)) {
				t.Fatalf("unexpected extension %x", got)
			}
		})
	}
}

func tileTestChunk(size int, total, offset uint32) []byte {
	b := make([]byte, 16+size)
	b[0], b[1] = 14, 23
	be.PutUint16(b[2:], 65535)
	be.PutUint16(b[4:], 1800)
	be.PutUint16(b[6:], 200)
	be.PutUint32(b[8:], total)
	be.PutUint32(b[12:], offset)
	return b
}

func TestLocalTileChunkBounds(t *testing.T) {
	for _, b := range [][]byte{
		tileTestChunk(1, 1, 0), tileTestChunk(16384, 196608, 0),
		tileTestChunk(16384, 196608, 180224), tileTestChunk(1, 196608, 196607),
	} {
		if !allowedInput(b, false) || !allowedInput(b, true) {
			t.Fatal("valid chunk rejected", b[:16], len(b))
		}
	}
	for _, b := range [][]byte{
		{14}, tileTestChunk(0, 1, 0), tileTestChunk(1, 0, 0),
		tileTestChunk(16385, 196608, 0), tileTestChunk(1, 196609, 0),
		tileTestChunk(1, 10, 10), tileTestChunk(10, 10, 1),
		tileTestChunk(1, 10, ^uint32(0)), tileTestChunk(1, ^uint32(0), 0),
	} {
		if validInput(b) {
			t.Error("invalid chunk accepted", len(b))
		}
	}
	for _, tc := range []struct {
		slot               byte
		rev, width, height uint16
		ok                 bool
	}{
		{0, 1, 2048, 1, true}, {1, 2, 1, 1024, true},
		{0, 1, 0, 1, false}, {23, 0, 3, 3, false}, {24, 1, 1, 1, false},
		{0, 1, 1, 0, false}, {0, 1, 2049, 1, false}, {0, 1, 1, 1025, false},
		{0, 1, 1801, 200, false},
	} {
		b := tileTestChunk(1, 1, 0)
		b[1] = tc.slot
		be.PutUint16(b[2:], tc.rev)
		be.PutUint16(b[4:], tc.width)
		be.PutUint16(b[6:], tc.height)
		if validInput(b) != tc.ok {
			t.Error("chunk metadata", tc)
		}
	}
}

func TestExtendedLayoutBounds(t *testing.T) {
	region := func(slot byte, rev uint16) []byte {
		return []byte{0, 1, 0, 2, 0, 3, 0, 4, slot, byte(rev >> 8), byte(rev)}
	}
	layout := func(parts ...[]byte) []byte {
		return append([]byte{15, 15, 2, 100, byte(len(parts))}, bytes.Join(parts, nil)...)
	}
	hole := region(255, 0)
	a := region(0, 1)
	mixed := layout(a, hole, region(23, 65535), hole)
	full := layout()
	for slot := 0; slot < 24; slot++ {
		full = append(full, region(byte(slot), 1234)...)
		full[4]++
	}
	for _, b := range [][]byte{layout(), mixed, full} {
		if !allowedInput(b, true) || !allowedInput(b, false) {
			t.Fatal("valid extended layout rejected", b)
		}
	}
	for _, b := range [][]byte{
		{15}, layout(a, region(0, 2)), layout(region(255, 1)), layout(region(1, 0)),
		layout(region(24, 1)), layout(a[:8]), mixed[:len(mixed)-1], append(full, 0),
		{15, 16, 0, 0, 0}, {15, 0, 3, 0, 0}, {15, 0, 0, 101, 0},
		layout([]byte{255, 255, 0, 2, 0, 3, 0, 4, 0, 0, 1}),
	} {
		if validInput(b) {
			t.Fatal("invalid extended layout accepted", b)
		}
	}
}

func TestNativeLayoutBounds(t *testing.T) {
	for _, tc := range []struct {
		input []byte
		ok    bool
	}{
		{nil, false}, {[]byte{13, 0, 0, 0, 0}, true}, {[]byte{12, 0, 0, 0, 0}, false},
		{[]byte{13, 16, 0, 10, 0}, false}, {[]byte{13, 15, 3, 0, 0}, false},
		{[]byte{13, 0, 1, 101, 0}, false}, {[]byte{13, 0, 1, 100, 1}, false},
		{[]byte{13, 0, 1, 100, 25}, false}, {[]byte{13, 0, 2, 0, 0, 1}, false},
		{[]byte{13, 15, 2, 100, 1, 0, 0, 0, 0, 255, 255, 255, 255}, true},
		{[]byte{13, 15, 2, 99, 1, 255, 254, 0, 10, 0, 1, 0, 9}, true},
		{[]byte{13, 15, 2, 99, 1, 255, 255, 0, 10, 0, 1, 0, 9}, false},
		{[]byte{13, 15, 2, 99, 1, 0, 1, 0, 10, 0, 1, 0, 0}, false},
		{[]byte{13, 15, 2, 99, 1, 0, 1, 0, 10, 0, 1, 255, 253}, false},
	} {
		if got := validLayout(tc.input); got != tc.ok {
			t.Errorf("%x: got %v", tc.input, got)
		}
	}
	for _, n := range []int{24, 25} {
		packet := append([]byte{13, 15, 2, 100, byte(n)}, bytes.Repeat([]byte{0, 0, 0, 0, 0, 3, 0, 3}, n)...)
		if validLayout(packet) != (n == 24) {
			t.Fatal("bad limit", n)
		}
	}
}
