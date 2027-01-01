// SPDX-License-Identifier: AGPL-3.0-only
#ifndef ML_NATIVE_H
#define ML_NATIVE_H
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <time.h>
#include <poll.h>

static inline uint64_t mono_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec*1000000 + ts.tv_nsec/1000;
}

// All choices are finite. No program, device path, sink name, XID or
// environment variable can be supplied by the browser or the streaming PC.
enum { NVIDEO_AUTO=1, NVIDEO_ON=2, NSOUND=4, NPAD=8, NSWAP=16 };
enum { UI_VISIBLE=1, UI_INPUT=2, UI_AUDIBLE=4, UI_HIDE=8 };
enum { MAX_HOLES=24, MAX_PADS=4, LEASE_MS=1450 };
struct rect { uint16_t x, y, w, h; }; // Relative to Chromium, 0..65535
struct tile_ref { uint16_t rev; uint8_t slot; };
struct layout {
    uint8_t flags, fit, volume, count;
    struct rect holes[MAX_HOLES];
    struct tile_ref refs[MAX_HOLES]; // rev=0 keeps a real DOM cutout
    uint64_t at;
};
struct tile_image { uint16_t w,h,rev; uint8_t *pixels; };
bool tiles_receive(const uint8_t *p,size_t n);
struct tile_image tiles_take(unsigned slot,unsigned rev);
void tiles_clear(void);

enum audio_path { AUDIO_BROWSER, AUDIO_STARTING, AUDIO_PIPEWIRE, AUDIO_NO_LIB,
                  AUDIO_NO_SINK, AUDIO_STALLED };
struct sound_stats {
    unsigned path, frames, queued, gaps, dropped, quantum, callbacks;
};
bool sound_start(void);
void sound_set(bool audible, unsigned volume, uint64_t deadline_us);
bool sound_submit(const int16_t *pcm, unsigned frames);
void sound_tick(void);
void sound_stop(void);
void sound_metrics(struct sound_stats *out);

typedef void (*send_gamepad)(unsigned index, unsigned mask, const uint8_t *packet);
struct pad_stats { unsigned devices, active, sent, last_us, peak_us, samples, mean_us; };
void pads_start(unsigned deadzone, bool swap, send_gamepad cb);
int pads_prepare(struct pollfd fds[MAX_PADS], bool enabled);
void pads_process(struct pollfd fds[MAX_PADS], int n);
bool pads_owned(void);
void pads_stop(void);
void pads_metrics(struct pad_stats *out);

enum video_path { PATH_BROWSER, PATH_DMABUF, PATH_EGL_HW, PATH_EGL_CPU,
                  PATH_SHM_HW, PATH_SHM_CPU, PATH_X11_HW, PATH_X11_CPU, PATH_RENDER_HW, PATH_RENDER_CPU };
enum video_reason { V_NONE, V_NO_NODE, V_NO_VA, V_NO_CODEC, V_NO_WINDOW, V_NO_DISPLAY,
                    V_NO_FORMAT, V_DECODE_ERROR, V_RENDER_ERROR, V_TIMEOUT };
struct video_stats {
    unsigned path, reason, hardware, software_gl;
    unsigned received, shown, skipped, bytes, last_us, decode_us, mean_us, p95_us;
};
bool video_start(bool hevc, bool software_ok, unsigned w, unsigned h);
bool video_packet(const uint8_t *p, size_t len, bool idr, uint64_t arrival);
void video_layout(const struct layout *ui);
bool video_active(void);
void video_stop(void);
void video_metrics(struct video_stats *out);
#endif
