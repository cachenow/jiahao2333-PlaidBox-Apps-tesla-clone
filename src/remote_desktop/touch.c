#include "touch.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/ioctl.h>

static int clamp_int(int v, int lo, int hi) {
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

static void *scroll_thread(void *arg);

void rd_touch_pack_event(struct input_event *ev, uint16_t type, uint16_t code, int32_t value) {
    memset(ev, 0, sizeof(*ev));
    ev->type = type;
    ev->code = code;
    ev->value = value;
}

static int open_touch_locked(rd_touch_t *t) {
    if (t->fd >= 0) return 0;
    if (!t->dev_path[0]) return -1;
    int fd = open(t->dev_path, O_WRONLY | O_APPEND);
    if (fd < 0) {
        fd = open(t->dev_path, O_WRONLY);
    }
    if (fd < 0) return -1;
    t->fd = fd;

    struct input_absinfo absx, absy;
    memset(&absx, 0, sizeof(absx));
    memset(&absy, 0, sizeof(absy));
    if (ioctl(fd, EVIOCGABS(ABS_MT_POSITION_X), &absx) == 0 && absx.maximum > 0) {
        t->touch_max_x = absx.maximum;
    }
    if (ioctl(fd, EVIOCGABS(ABS_MT_POSITION_Y), &absy) == 0 && absy.maximum > 0) {
        t->touch_max_y = absy.maximum;
    }
    rd_log("[touch] 已打开 %s (范围 %dx%d)", t->dev_path, t->touch_max_x, t->touch_max_y);
    return 0;
}

int rd_touch_init(rd_touch_t *t, const char *dev_path, int fb_w, int fb_h) {
    memset(t, 0, sizeof(*t));
    pthread_mutex_init(&t->lock, NULL);
    pthread_cond_init(&t->scroll_cond, NULL);
    t->fd = -1;
    snprintf(t->dev_path, sizeof(t->dev_path), "%s", dev_path ? dev_path : RD_DEFAULT_TOUCH_DEV);
    t->fb_w = fb_w > 0 ? fb_w : 1920;
    t->fb_h = fb_h > 0 ? fb_h : 1200;
    t->touch_max_x = t->fb_w;
    t->touch_max_y = t->fb_h;
    t->move_interval_ms = 16;

    pthread_mutex_lock(&t->lock);
    int rc = open_touch_locked(t);
    pthread_mutex_unlock(&t->lock);
    if (pthread_create(&t->scroll_thread, NULL, scroll_thread, t) == 0) {
        t->scroll_thread_started = true;
    }
    return rc;
}

void rd_touch_set_fb_size(rd_touch_t *t, int fb_w, int fb_h) {
    if (fb_w <= 0 || fb_h <= 0) return;
    pthread_mutex_lock(&t->lock);
    int prev_fb_w = t->fb_w;
    int prev_fb_h = t->fb_h;
    t->fb_w = fb_w;
    t->fb_h = fb_h;
    if (t->fd < 0 && (t->touch_max_x == prev_fb_w && t->touch_max_y == prev_fb_h)) {
        t->touch_max_x = fb_w;
        t->touch_max_y = fb_h;
    }
    pthread_mutex_unlock(&t->lock);
}

void rd_touch_get_range(rd_touch_t *t, int *max_x, int *max_y) {
    pthread_mutex_lock(&t->lock);
    if (max_x) *max_x = t->touch_max_x;
    if (max_y) *max_y = t->touch_max_y;
    pthread_mutex_unlock(&t->lock);
}

void rd_touch_scale_clamp(const rd_touch_t *t, int x, int y, int *ox, int *oy) {
    int tx = x, ty = y;
    if (t->fb_w > 0 && t->fb_w != t->touch_max_x) {
        tx = (int)llround((double)x * ((double)t->touch_max_x / (double)t->fb_w));
    }
    if (t->fb_h > 0 && t->fb_h != t->touch_max_y) {
        ty = (int)llround((double)y * ((double)t->touch_max_y / (double)t->fb_h));
    }
    if (ox) *ox = clamp_int(tx, 0, t->touch_max_x);
    if (oy) *oy = clamp_int(ty, 0, t->touch_max_y);
}

int rd_touch_encode_down(rd_touch_t *t, int x, int y, struct input_event *evs, int max_evs) {
    if (max_evs < 12) return 0;
    int tx = 0, ty = 0;
    rd_touch_scale_clamp(t, x, y, &tx, &ty);
    t->tracking_id = (t->tracking_id >= 65535) ? 1 : (t->tracking_id + 1);
    int n = 0;
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_SLOT, 0);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_TRACKING_ID, t->tracking_id);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_X, tx);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_Y, ty);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_TOUCH_MAJOR, 32);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_PRESSURE, 500);
    rd_touch_pack_event(&evs[n++], EV_KEY, BTN_TOUCH, 1);
    rd_touch_pack_event(&evs[n++], EV_SYN, SYN_REPORT, 0);

    if (t->has_last_up && t->last_up_x == tx && t->last_up_y == ty) {
        int y_nudge = (ty >= t->touch_max_y) ? (ty - 1) : (ty + 1);
        rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_Y, y_nudge);
        rd_touch_pack_event(&evs[n++], EV_SYN, SYN_REPORT, 0);
        rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_Y, ty);
        rd_touch_pack_event(&evs[n++], EV_SYN, SYN_REPORT, 0);
    }

    t->finger_down = true;
    t->last_x = tx;
    t->last_y = ty;
    t->last_move_ms = rd_now_ms();
    return n;
}

int rd_touch_encode_move(rd_touch_t *t, int x, int y, bool force, struct input_event *evs, int max_evs) {
    if (!t->finger_down || max_evs < 5) return 0;
    int tx = 0, ty = 0;
    rd_touch_scale_clamp(t, x, y, &tx, &ty);
    if (!force && tx == t->last_x && ty == t->last_y) return 0;
    int64_t now = rd_now_ms();
    if (!force && (now - t->last_move_ms) < t->move_interval_ms) return 0;

    t->last_x = tx;
    t->last_y = ty;
    t->last_move_ms = now;
    int n = 0;
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_SLOT, 0);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_X, tx);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_POSITION_Y, ty);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_PRESSURE, 500);
    rd_touch_pack_event(&evs[n++], EV_SYN, SYN_REPORT, 0);
    return n;
}

int rd_touch_encode_up(rd_touch_t *t, struct input_event *evs, int max_evs) {
    if (!t->finger_down || max_evs < 4) return 0;
    t->has_last_up = true;
    t->last_up_x = t->last_x;
    t->last_up_y = t->last_y;
    t->finger_down = false;
    int n = 0;
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_SLOT, 0);
    rd_touch_pack_event(&evs[n++], EV_ABS, ABS_MT_TRACKING_ID, -1);
    rd_touch_pack_event(&evs[n++], EV_KEY, BTN_TOUCH, 0);
    rd_touch_pack_event(&evs[n++], EV_SYN, SYN_REPORT, 0);
    return n;
}

static int write_events_locked(rd_touch_t *t, const struct input_event *evs, int count) {
    if (count <= 0) return 0;
    if (t->fd < 0 && open_touch_locked(t) != 0) {
        return -1;
    }
    for (int i = 0; i < count; i++) {
        ssize_t w;
        do {
            w = write(t->fd, &evs[i], sizeof(evs[i]));
        } while (w < 0 && errno == EINTR);
        if (w != (ssize_t)sizeof(evs[i])) {
            close(t->fd);
            t->fd = -1;
            return -1;
        }
    }
    return 0;
}

int rd_touch_down(rd_touch_t *t, int x, int y) {
    struct input_event evs[16];
    pthread_mutex_lock(&t->lock);
    int n = rd_touch_encode_down(t, x, y, evs, 16);
    int rc = write_events_locked(t, evs, n);
    pthread_mutex_unlock(&t->lock);
    return rc;
}

int rd_touch_move(rd_touch_t *t, int x, int y, bool force) {
    struct input_event evs[8];
    pthread_mutex_lock(&t->lock);
    int n = rd_touch_encode_move(t, x, y, force, evs, 8);
    int rc = n > 0 ? write_events_locked(t, evs, n) : 0;
    pthread_mutex_unlock(&t->lock);
    return rc;
}

int rd_touch_up(rd_touch_t *t) {
    struct input_event evs[8];
    pthread_mutex_lock(&t->lock);
    int n = rd_touch_encode_up(t, evs, 8);
    int rc = n > 0 ? write_events_locked(t, evs, n) : 0;
    pthread_mutex_unlock(&t->lock);
    return rc;
}

void rd_touch_ensure_up(rd_touch_t *t) {
    (void)rd_touch_up(t);
}

static void *scroll_thread(void *arg) {
    rd_touch_t *t = (rd_touch_t *)arg;
    for (;;) {
        pthread_mutex_lock(&t->lock);
        while (!t->scroll_stop && !t->scroll_pending) {
            pthread_cond_wait(&t->scroll_cond, &t->lock);
        }
        if (t->scroll_stop) {
            pthread_mutex_unlock(&t->lock);
            break;
        }
        int x = t->scroll_x;
        int y = t->scroll_y;
        double dy = t->scroll_dy;
        t->scroll_pending = false;
        bool busy = t->finger_down;
        int tx = 0, ty = 0;
        rd_touch_scale_clamp(t, x, y, &tx, &ty);
        int max_y = t->touch_max_y;
        pthread_mutex_unlock(&t->lock);
        if (busy || dy == 0.0) continue;

        int delta = (dy > 0.0) ? -120 : 120;
        int target_y = clamp_int(ty + delta, 0, max_y);
        if (target_y == ty) continue;

        if (rd_touch_down(t, tx, ty) != 0) continue;
        for (int i = 1; i <= 5; i++) {
            usleep(12000);
            int ny = (int)llround((double)ty + (double)(target_y - ty) * ((double)i / 5.0));
            (void)rd_touch_move(t, tx, ny, true);
        }
        (void)rd_touch_up(t);
    }
    return NULL;
}

void rd_touch_scroll_async(rd_touch_t *t, int x, int y, double dy) {
    pthread_mutex_lock(&t->lock);
    t->scroll_x = x;
    t->scroll_y = y;
    t->scroll_dy = dy;
    t->scroll_pending = true;
    pthread_cond_signal(&t->scroll_cond);
    pthread_mutex_unlock(&t->lock);
}

void rd_touch_close(rd_touch_t *t) {
    pthread_mutex_lock(&t->lock);
    t->scroll_stop = true;
    pthread_cond_signal(&t->scroll_cond);
    pthread_mutex_unlock(&t->lock);
    if (t->scroll_thread_started) {
        pthread_join(t->scroll_thread, NULL);
        t->scroll_thread_started = false;
    }
    pthread_mutex_lock(&t->lock);
    if (t->finger_down) {
        struct input_event evs[8];
        int n = rd_touch_encode_up(t, evs, 8);
        (void)write_events_locked(t, evs, n);
    }
    if (t->fd >= 0) {
        close(t->fd);
        t->fd = -1;
    }
    pthread_mutex_unlock(&t->lock);
    pthread_mutex_destroy(&t->lock);
}
