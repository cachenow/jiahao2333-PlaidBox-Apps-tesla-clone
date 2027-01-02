#ifndef REMOTEDESK_TOUCH_H
#define REMOTEDESK_TOUCH_H

#include "common.h"
#include <linux/input.h>

typedef struct {
    pthread_mutex_t lock;
    int fd;
    char dev_path[256];
    int fb_w;
    int fb_h;
    int touch_max_x;
    int touch_max_y;
    int tracking_id;
    bool finger_down;
    bool has_last_up;
    int last_x;
    int last_y;
    int last_up_x;
    int last_up_y;
    int64_t last_move_ms;
    int move_interval_ms;
    pthread_cond_t scroll_cond;
    pthread_t scroll_thread;
    bool scroll_thread_started;
    bool scroll_stop;
    bool scroll_pending;
    int scroll_x;
    int scroll_y;
    double scroll_dy;
} rd_touch_t;

int rd_touch_init(rd_touch_t *t, const char *dev_path, int fb_w, int fb_h);
void rd_touch_set_fb_size(rd_touch_t *t, int fb_w, int fb_h);
void rd_touch_get_range(rd_touch_t *t, int *max_x, int *max_y);
void rd_touch_scale_clamp(const rd_touch_t *t, int x, int y, int *ox, int *oy);

/* Pure encoders (also unit-tested) */
void rd_touch_pack_event(struct input_event *ev, uint16_t type, uint16_t code, int32_t value);
int rd_touch_encode_down(rd_touch_t *t, int x, int y, struct input_event *evs, int max_evs);
int rd_touch_encode_move(rd_touch_t *t, int x, int y, bool force, struct input_event *evs, int max_evs);
int rd_touch_encode_up(rd_touch_t *t, struct input_event *evs, int max_evs);

int rd_touch_down(rd_touch_t *t, int x, int y);
int rd_touch_move(rd_touch_t *t, int x, int y, bool force);
int rd_touch_up(rd_touch_t *t);
void rd_touch_ensure_up(rd_touch_t *t);
void rd_touch_scroll_async(rd_touch_t *t, int x, int y, double dy);
void rd_touch_close(rd_touch_t *t);

#endif
