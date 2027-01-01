// SPDX-License-Identifier: AGPL-3.0-only
package main

// Private pipe extension. Never transmit these settings to Sunshine.
// The browser remains the fallback for unsupported codecs and mappings.
func appendNative(buf []byte, q command) []byte {
	var flags byte
	if (q.Codec == "h264" || q.Codec == "hevc" || q.Codec == "") && (q.NativeVideo == 1 || q.NativeVideo == 2) && (!q.Compat || q.Planar) {
		flags = byte(q.NativeVideo)
	}
	// Keep bit 2 clear even for old pages requesting nativeAudio.
	// This build always sends the decoded PCM to Web Audio.
	if q.NativePad && q.SinglePad && q.Gamepads <= 1 {
		flags |= 8
		if q.PadSwap {
			flags |= 16
		}
	}
	if flags == 0 {
		return buf
	}
	dz := q.PadDeadzone
	if dz < 3 || dz > 32 {
		dz = 13
	}
	return append(buf, 0x25, flags, byte(dz))
}

const (
	maxOverlaySlots = 24
	tileHeaderBytes = 16
	maxTileMessage  = tileHeaderBytes + 16384
)

// Local control textures go only to the rendering worker. The companion
// never allocates a canvas, decodes pixels or reassembles chunks.
func validTileChunk(b []byte) bool {
	if len(b) <= tileHeaderBytes || len(b) > maxTileMessage || b[0] != 14 ||
		b[1] >= maxOverlaySlots || be.Uint16(b[2:]) == 0 {
		return false
	}
	w, h := int(be.Uint16(b[4:])), int(be.Uint16(b[6:]))
	if w < 1 || w > 2048 || h < 1 || h > 1024 || w*h > 360000 {
		return false
	}
	total, offset := be.Uint32(b[8:]), be.Uint32(b[12:])
	return total <= 196608 && offset < total && uint32(len(b)-tileHeaderBytes) <= total-offset
}

// A live page provides a lease for this session only. Coordinates are
// unsigned fractions of the already identified client window. The API
// has no device, path, root coordinates or arbitrary window selection.
func validLayout(b []byte) bool {
	if len(b) < 5 || b[1] > 15 || b[2] > 2 || b[3] > 100 || b[4] > maxOverlaySlots {
		return false
	}
	stride := 8
	if b[0] == 15 {
		stride = 11
	} else if b[0] != 13 {
		return false
	}
	if len(b) != 5+int(b[4])*stride {
		return false
	}
	var used uint32
	for p := b[5:]; len(p) > 0; p = p[stride:] {
		x, y := int(be.Uint16(p)), int(be.Uint16(p[2:]))
		w, h := int(be.Uint16(p[4:])), int(be.Uint16(p[6:]))
		if w < 1 || h < 1 || x+w > 65535 || y+h > 65535 {
			return false
		}
		if b[0] == 15 {
			slot, rev := p[8], be.Uint16(p[9:])
			if slot == 255 && rev == 0 { // Untextured cutout.
				continue
			}
			if slot >= maxOverlaySlots || rev == 0 || used&(1<<slot) != 0 {
				return false
			}
			used |= 1 << slot
		}
	}
	return true
}
