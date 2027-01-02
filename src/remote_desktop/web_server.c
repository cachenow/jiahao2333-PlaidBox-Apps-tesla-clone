#include "web_server.h"
#include "crypto.h"
#include "rfb_client.h"
#include "touch.h"
#include "x11vnc_mgr.h"

#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <unistd.h>

static void wr_be16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)((v >> 8) & 0xFFu);
    p[1] = (uint8_t)(v & 0xFFu);
}

static uint16_t rd_be16(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | p[1]);
}

static uint64_t rd_be64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) v = (v << 8) | p[i];
    return v;
}

static int ws_send_frame_locked(int fd, uint8_t opcode, const uint8_t *payload, size_t len) {
    uint8_t hdr[10];
    size_t hlen = 0;
    hdr[0] = (uint8_t)(0x80u | (opcode & 0x0Fu));
    if (len < 126) {
        hdr[1] = (uint8_t)len;
        hlen = 2;
    } else if (len < 65536) {
        hdr[1] = 126;
        wr_be16(hdr + 2, (uint16_t)len);
        hlen = 4;
    } else {
        hdr[1] = 127;
        for (int i = 0; i < 8; i++) hdr[2 + i] = (uint8_t)((len >> (56 - i * 8)) & 0xFFu);
        hlen = 10;
    }
    if (rd_send_all(fd, hdr, hlen) != 0) return -1;
    if (len > 0 && rd_send_all(fd, payload, len) != 0) return -1;
    return 0;
}

static int ws_read_frame(int fd, uint8_t *opcode_out, uint8_t **payload_out, size_t *len_out) {
    uint8_t hdr[2];
    if (rd_recv_all(fd, hdr, 2) != 0) return -1;
    uint8_t opcode = hdr[0] & 0x0Fu;
    bool masked = (hdr[1] & 0x80u) != 0;
    uint64_t plen = hdr[1] & 0x7Fu;
    if (plen == 126) {
        uint8_t ext[2];
        if (rd_recv_all(fd, ext, 2) != 0) return -1;
        plen = rd_be16(ext);
    } else if (plen == 127) {
        uint8_t ext[8];
        if (rd_recv_all(fd, ext, 8) != 0) return -1;
        plen = rd_be64(ext);
    }
    if (plen > RD_MAX_WS_PAYLOAD) return -1;

    uint8_t mask[4] = {0, 0, 0, 0};
    if (masked && rd_recv_all(fd, mask, 4) != 0) return -1;
    uint8_t *buf = (uint8_t *)malloc((size_t)plen + 1);
    if (!buf) return -1;
    if (plen > 0 && rd_recv_all(fd, buf, (size_t)plen) != 0) {
        free(buf);
        return -1;
    }
    if (masked) {
        for (size_t i = 0; i < (size_t)plen; i++) buf[i] ^= mask[i & 3];
    }
    buf[plen] = '\0';
    *opcode_out = opcode;
    *payload_out = buf;
    *len_out = (size_t)plen;
    return 0;
}

static int count_ws_clients_locked(rd_web_server_t *w) {
    int n = 0;
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        if (w->ws_clients[i].active) n++;
    }
    return n;
}

static void build_init_pkt(rd_app_t *app, bool client_view_only, uint8_t out[6]) {
    pthread_mutex_lock(&app->lock);
    int fw = app->fb_w > 0 ? app->fb_w : 1920;
    int fh = app->fb_h > 0 ? app->fb_h : 1200;
    bool hard_locked = app->cfg.readonly || (app->cfg.park_lock && !app->is_park);
    pthread_mutex_unlock(&app->lock);
    out[0] = 0x00;
    wr_be16(out + 1, (uint16_t)fw);
    wr_be16(out + 3, (uint16_t)fh);
    out[5] = (hard_locked || client_view_only) ? 1 : 0;
}

static void build_status_json(rd_app_t *app, bool client_view_only, char *out, size_t out_sz) {
    char gear[64], esc_gear[128];
    pthread_mutex_lock(&app->lock);
    bool is_park = app->is_park;
    snprintf(gear, sizeof(gear), "%s", app->gear_label);
    bool readonly = app->cfg.readonly;
    bool park_lock = app->cfg.park_lock;
    bool scr_on = app->screen_on;
    bool disp_held = app->display_keepalive_held;
    int bl = app->backlight_val;
    bool ka = app->cfg.keep_awake;
    bool ka_act = app->awake_lease_active;
    rd_quality_t qp = app->cfg.quality_preset;
    pthread_mutex_unlock(&app->lock);

    bool hard_locked = readonly || (park_lock && !is_park);
    bool view_only = hard_locked || client_view_only;
    rd_json_escape(gear, esc_gear, sizeof(esc_gear));
    snprintf(out, out_sz,
             "{\"type\":\"status\",\"view_only\":%s,\"hard_locked\":%s,"
             "\"global_readonly\":%s,\"readonly\":%s,\"park_lock\":%s,\"is_park\":%s,\"gear\":\"%s\","
             "\"screen_on\":%s,\"display_keepalive_held\":%s,\"backlight\":%d,"
             "\"keep_awake\":%s,\"awake_lease_active\":%s,\"quality\":\"%s\"}",
             view_only ? "true" : "false",
             hard_locked ? "true" : "false",
             readonly ? "true" : "false",
             readonly ? "true" : "false",
             park_lock ? "true" : "false",
             is_park ? "true" : "false",
             esc_gear,
             scr_on ? "true" : "false",
             disp_held ? "true" : "false",
             bl,
             ka ? "true" : "false",
             ka_act ? "true" : "false",
             rd_quality_name(qp));
}

static void *ws_writer_thread(void *arg) {
    rd_ws_slot_t *slot = (rd_ws_slot_t *)arg;

    for (;;) {
        uint8_t *frame = NULL;
        size_t len = 0;

        pthread_mutex_lock(&slot->queue_lock);
        while (!slot->writer_stop && !slot->queued_frame) {
            pthread_cond_wait(&slot->queue_cond, &slot->queue_lock);
        }
        if (slot->writer_stop) {
            free(slot->queued_frame);
            slot->queued_frame = NULL;
            slot->queued_len = 0;
            pthread_mutex_unlock(&slot->queue_lock);
            break;
        }
        frame = slot->queued_frame;
        len = slot->queued_len;
        slot->queued_frame = NULL;
        slot->queued_len = 0;
        pthread_mutex_unlock(&slot->queue_lock);

        pthread_mutex_lock(&slot->write_lock);
        int rc = ws_send_frame_locked(slot->fd, 0x02, frame, len);
        pthread_mutex_unlock(&slot->write_lock);
        free(frame);

        if (rc != 0) {
            shutdown(slot->fd, SHUT_RDWR);
            pthread_mutex_lock(&slot->queue_lock);
            slot->writer_stop = true;
            pthread_cond_broadcast(&slot->queue_cond);
            pthread_mutex_unlock(&slot->queue_lock);
            break;
        }
    }
    return NULL;
}

static int ws_writer_start(rd_ws_slot_t *slot) {
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    (void)pthread_attr_setstacksize(&attr, RD_THREAD_STACK_SIZE);
    pthread_mutex_lock(&slot->queue_lock);
    slot->writer_stop = false;
    int rc = pthread_create(&slot->writer_thread, &attr, ws_writer_thread, slot);
    if (rc == 0) {
        slot->writer_started = true;
    }
    pthread_mutex_unlock(&slot->queue_lock);
    pthread_attr_destroy(&attr);
    return rc == 0 ? 0 : -1;
}

static void ws_writer_stop(rd_ws_slot_t *slot) {
    pthread_t thread;
    bool started;

    pthread_mutex_lock(&slot->queue_lock);
    started = slot->writer_started;
    if (!started) {
        free(slot->queued_frame);
        slot->queued_frame = NULL;
        slot->queued_len = 0;
        pthread_mutex_unlock(&slot->queue_lock);
        return;
    }
    slot->writer_stop = true;
    free(slot->queued_frame);
    slot->queued_frame = NULL;
    slot->queued_len = 0;
    thread = slot->writer_thread;
    pthread_cond_broadcast(&slot->queue_cond);
    pthread_mutex_unlock(&slot->queue_lock);

    /* Interrupt a potentially blocked send before joining the writer. */
    shutdown(slot->fd, SHUT_RDWR);
    pthread_join(thread, NULL);

    pthread_mutex_lock(&slot->queue_lock);
    slot->writer_started = false;
    pthread_mutex_unlock(&slot->queue_lock);
}

static void ws_queue_latest_frame(rd_web_server_t *w, uint8_t *frame, size_t len) {
    bool queued = false;
    bool dropped = false;
    bool replacement_keyframe = len >= 2 && frame[0] == RD_FRAME_PACKET &&
                                (frame[1] & RD_FRAME_FLAG_KEYFRAME) != 0;

    pthread_mutex_lock(&w->ws_lock);
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        rd_ws_slot_t *slot = &w->ws_clients[i];
        if (!slot->active || slot->fd < 0) continue;

        pthread_mutex_lock(&slot->queue_lock);
        if (!slot->writer_stop) {
            if (slot->queued_frame) {
                free(slot->queued_frame);
                slot->queued_frame = NULL;
                slot->queued_len = 0;
                dropped = true;
            }
            bool keep = !dropped || replacement_keyframe;
            if (keep) {
                slot->queued_frame = frame;
                slot->queued_len = len;
                frame = NULL;
                queued = true;
                pthread_cond_signal(&slot->queue_cond);
            }
        }
        pthread_mutex_unlock(&slot->queue_lock);
        break;
    }
    pthread_mutex_unlock(&w->ws_lock);
    free(frame);

    if (dropped && !replacement_keyframe) {
        /* A queued delta was discarded; the next frame must rebuild the client state. */
        rd_rfb_client_request_full((rd_rfb_client_t *)w->app->rfb);
    }
    (void)queued;
}

static void *frame_sender_thread(void *arg) {
    rd_web_server_t *w = (rd_web_server_t *)arg;
    for (;;) {
        pthread_mutex_lock(&w->frame_lock);
        while (w->running && !w->pending_frame) {
            pthread_cond_wait(&w->frame_cond, &w->frame_lock);
        }
        if (!w->running && !w->pending_frame) {
            pthread_mutex_unlock(&w->frame_lock);
            break;
        }
        uint8_t *frame = w->pending_frame;
        size_t len = w->pending_len;
        w->pending_frame = NULL;
        w->pending_len = 0;
        pthread_mutex_unlock(&w->frame_lock);

        if (frame) {
            ws_queue_latest_frame(w, frame, len);
        }
    }
    return NULL;
}

void rd_web_broadcast_status(rd_web_server_t *w) {
    if (!w || !w->app) return;
    int fds[RD_MAX_WS_CLIENTS];
    int slots[RD_MAX_WS_CLIENTS];
    bool cvos[RD_MAX_WS_CLIENTS];
    int count = 0;

    pthread_mutex_lock(&w->ws_lock);
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        if (w->ws_clients[i].active && w->ws_clients[i].fd >= 0) {
            fds[count] = w->ws_clients[i].fd;
            slots[count] = i;
            cvos[count] = w->ws_clients[i].client_view_only;
            count++;
        }
    }
    pthread_mutex_unlock(&w->ws_lock);

    for (int i = 0; i < count; i++) {
        int s = slots[i];
        char json[512];
        build_status_json(w->app, cvos[i], json, sizeof(json));
        pthread_mutex_lock(&w->ws_clients[s].write_lock);
        if (w->ws_clients[s].active && w->ws_clients[s].fd == fds[i]) {
            if (ws_send_frame_locked(fds[i], 0x01, (const uint8_t *)json, strlen(json)) != 0) {
                shutdown(fds[i], SHUT_RDWR);
            }
        }
        pthread_mutex_unlock(&w->ws_clients[s].write_lock);
    }
}

/* RFB client callbacks */
static void on_rfb_init(void *ctx, int fb_w, int fb_h) {
    rd_web_server_t *w = (rd_web_server_t *)ctx;
    pthread_mutex_lock(&w->app->lock);
    w->app->fb_w = fb_w;
    w->app->fb_h = fb_h;
    pthread_mutex_unlock(&w->app->lock);
    if (w->app->touch) rd_touch_set_fb_size((rd_touch_t *)w->app->touch, fb_w, fb_h);

    int fds[RD_MAX_WS_CLIENTS];
    int slots[RD_MAX_WS_CLIENTS];
    bool cvos[RD_MAX_WS_CLIENTS];
    int count = 0;
    pthread_mutex_lock(&w->ws_lock);
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        if (w->ws_clients[i].active && w->ws_clients[i].fd >= 0) {
            fds[count] = w->ws_clients[i].fd;
            slots[count] = i;
            cvos[count] = w->ws_clients[i].client_view_only;
            count++;
        }
    }
    pthread_mutex_unlock(&w->ws_lock);

    for (int i = 0; i < count; i++) {
        int s = slots[i];
        uint8_t init_pkt[6];
        build_init_pkt(w->app, cvos[i], init_pkt);
        pthread_mutex_lock(&w->ws_clients[s].write_lock);
        if (w->ws_clients[s].active && w->ws_clients[s].fd == fds[i]) {
            if (ws_send_frame_locked(fds[i], 0x02, init_pkt, sizeof(init_pkt)) != 0) {
                shutdown(fds[i], SHUT_RDWR);
            }
        }
        pthread_mutex_unlock(&w->ws_clients[s].write_lock);
    }
    rd_web_broadcast_status(w);
}

static void on_rfb_frame(void *ctx, const uint8_t *frame, size_t len) {
    rd_web_server_t *w = (rd_web_server_t *)ctx;
    if (!frame || len == 0) return;
    uint8_t *copy = (uint8_t *)malloc(len);
    if (!copy) return;
    memcpy(copy, frame, len);

    bool dropped = false;
    bool replacement_keyframe = len >= 2 && frame[0] == RD_FRAME_PACKET &&
                                (frame[1] & RD_FRAME_FLAG_KEYFRAME) != 0;
    bool keep_copy = true;
    pthread_mutex_lock(&w->frame_lock);
    if (w->pending_frame) {
        free(w->pending_frame);
        w->pending_frame = NULL;
        w->pending_len = 0;
        dropped = true;
        keep_copy = replacement_keyframe;
    }
    if (keep_copy) {
        w->pending_frame = copy;
        w->pending_len = len;
        copy = NULL;
    }
    pthread_cond_signal(&w->frame_cond);
    pthread_mutex_unlock(&w->frame_lock);
    free(copy);

    if (dropped && !replacement_keyframe) {
        /* Never send a delta after an unsent delta. The next RFB update is a keyframe. */
        rd_rfb_client_request_full((rd_rfb_client_t *)w->app->rfb);
    }
}

static void on_rfb_close(void *ctx) {
    rd_web_server_t *w = (rd_web_server_t *)ctx;
    rd_x11vnc_mgr_t *xmgr = (rd_x11vnc_mgr_t *)w->app->x11vnc;
    bool rel = false;
    pthread_mutex_lock(&w->ws_lock);
    if (w->rfb_acquired) {
        w->rfb_acquired = false;
        rel = true;
    }
    pthread_mutex_unlock(&w->ws_lock);
    if (rel && xmgr) rd_x11vnc_release(xmgr);
}

static int ensure_rfb_for_ws(rd_web_server_t *w, bool *created_out) {
    rd_rfb_client_t *rfb = (rd_rfb_client_t *)w->app->rfb;
    rd_x11vnc_mgr_t *xmgr = (rd_x11vnc_mgr_t *)w->app->x11vnc;
    if (created_out) *created_out = false;

    pthread_mutex_lock(&w->rfb_lifecycle_lock);
    if (!w->running) {
        pthread_mutex_unlock(&w->rfb_lifecycle_lock);
        return -1;
    }
    if (rd_rfb_client_is_running(rfb)) {
        rd_rfb_client_request_full(rfb);
        pthread_mutex_unlock(&w->rfb_lifecycle_lock);
        return 0;
    }

    /* Ensure any self-exited previous RFB thread has fully joined & run on_rfb_close */
    rd_rfb_client_stop(rfb);

    if (rd_x11vnc_acquire(xmgr) != 0) {
        pthread_mutex_unlock(&w->rfb_lifecycle_lock);
        return -1;
    }
    pthread_mutex_lock(&w->ws_lock);
    w->rfb_acquired = true;
    pthread_mutex_unlock(&w->ws_lock);

    pthread_mutex_lock(&w->app->lock);
    rd_quality_t qp = w->app->cfg.quality_preset;
    pthread_mutex_unlock(&w->app->lock);
    rd_rfb_client_set_quality(rfb, qp);

    if (rd_rfb_client_start(rfb, rd_x11vnc_get_port(xmgr)) != 0) {
        pthread_mutex_lock(&w->ws_lock);
        w->rfb_acquired = false;
        pthread_mutex_unlock(&w->ws_lock);
        rd_x11vnc_release(xmgr);
        pthread_mutex_unlock(&w->rfb_lifecycle_lock);
        return -1;
    }
    if (created_out) *created_out = true;
    pthread_mutex_unlock(&w->rfb_lifecycle_lock);
    return 0;
}

static void http_send(int fd, const char *status, const char *ctype,
                      const char *extra_hdr, const void *body, size_t body_len) {
    char hdr[1024];
    int n = snprintf(hdr, sizeof(hdr),
                     "HTTP/1.1 %s\r\n"
                     "Content-Type: %s\r\n"
                     "Content-Length: %zu\r\n"
                     "Cache-Control: no-store\r\n"
                     "%s"
                     "Connection: close\r\n\r\n",
                     status, ctype, body_len, extra_hdr ? extra_hdr : "");
    if (n > 0) (void)rd_send_all(fd, hdr, (size_t)n);
    if (body_len > 0 && body) (void)rd_send_all(fd, body, body_len);
}

static bool get_header_val(const char *hdrs, const char *name, char *out, size_t out_sz) {
    size_t nlen = strlen(name);
    const char *p = hdrs;
    while (*p) {
        const char *eol = strstr(p, "\r\n");
        size_t llen = eol ? (size_t)(eol - p) : strlen(p);
        if (llen == 0) break; /* Stop at blank line separating HTTP headers and body */
        if (llen > nlen + 1 && strncasecmp(p, name, nlen) == 0 && p[nlen] == ':') {
            const char *v = p + nlen + 1;
            while (*v == ' ' || *v == '\t') v++;
            size_t vlen = (size_t)((p + llen) - v);
            while (vlen > 0 && (v[vlen - 1] == ' ' || v[vlen - 1] == '\t')) vlen--;
            if (vlen >= out_sz) vlen = out_sz - 1;
            memcpy(out, v, vlen);
            out[vlen] = '\0';
            return true;
        }
        if (!eol) break;
        p = eol + 2;
    }
    return false;
}

static bool get_query_param(const char *query, const char *key, char *out, size_t out_sz) {
    if (!query || !*query) return false;
    size_t klen = strlen(key);
    const char *p = query;
    while (*p) {
        const char *amp = strchr(p, '&');
        size_t seg_len = amp ? (size_t)(amp - p) : strlen(p);
        if (seg_len > klen + 1 && strncmp(p, key, klen) == 0 && p[klen] == '=') {
            size_t vlen = seg_len - klen - 1;
            if (vlen >= out_sz) vlen = out_sz - 1;
            memcpy(out, p + klen + 1, vlen);
            out[vlen] = '\0';
            return true;
        }
        if (!amp) break;
        p = amp + 1;
    }
    return false;
}

static bool get_cookie_token(const char *hdrs, char *out, size_t out_sz) {
    char cookie[1024];
    if (!get_header_val(hdrs, "Cookie", cookie, sizeof(cookie))) return false;
    const char *p = strstr(cookie, "rd_session=");
    if (!p) return false;
    p += 11;
    size_t i = 0;
    while (p[i] && p[i] != ';' && p[i] != ' ' && i + 1 < out_sz) {
        out[i] = p[i];
        i++;
    }
    out[i] = '\0';
    return i > 0;
}

static char *read_file_all(const char *path, size_t *sz_out) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return NULL;
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size <= 0 || st.st_size > 2 * 1024 * 1024) {
        close(fd);
        return NULL;
    }
    size_t sz = (size_t)st.st_size;
    char *buf = (char *)malloc(sz + 1);
    if (!buf) {
        close(fd);
        return NULL;
    }
    size_t got = 0;
    while (got < sz) {
        ssize_t r = read(fd, buf + got, sz - got);
        if (r <= 0) break;
        got += (size_t)r;
    }
    close(fd);
    buf[got] = '\0';
    if (sz_out) *sz_out = got;
    return buf;
}

static bool origin_matches_host(const char *origin, const char *host) {
    if (!origin || !origin[0] || !host || !host[0]) return false;
    const char *p = NULL;
    if (strncasecmp(origin, "http://", 7) == 0) p = origin + 7;
    else if (strncasecmp(origin, "https://", 8) == 0) p = origin + 8;
    else return false;

    const char *end = p;
    while (*end && *end != '/' && *end != '?' && *end != '#') {
        if (*end == '@' || isspace((unsigned char)*end)) return false;
        end++;
    }
    if (*end != '\0' && !(*end == '/' && end[1] == '\0')) return false;

    size_t olen = (size_t)(end - p);
    if (olen == 0) return false;
    size_t hlen = strlen(host);
    return olen == hlen && strncasecmp(p, host, olen) == 0;
}

static bool check_csrf_headers(const char *hdrs) {
    char xrw[64] = "";
    char origin[256] = "";
    char host[256] = "";
    bool has_xrw = get_header_val(hdrs, "X-Requested-With", xrw, sizeof(xrw)) && xrw[0] != '\0';
    bool has_origin = get_header_val(hdrs, "Origin", origin, sizeof(origin)) && origin[0] != '\0';
    bool has_host = get_header_val(hdrs, "Host", host, sizeof(host)) && host[0] != '\0';
    if (has_origin) {
        return has_host && origin_matches_host(origin, host);
    }
    return has_xrw;
}

static bool ws_slot_is_input_locked(rd_web_server_t *w, rd_ws_slot_t *slot) {
    pthread_mutex_lock(&w->ws_lock);
    bool cvo = slot->client_view_only;
    pthread_mutex_unlock(&w->ws_lock);
    return rd_is_input_locked(w->app) || cvo;
}

static void handle_ws_json(rd_web_server_t *w, rd_ws_slot_t *slot, const char *text) {
    rd_app_t *app = w->app;
    rd_touch_t *touch = (rd_touch_t *)app->touch;
    rd_rfb_client_t *rfb = (rd_rfb_client_t *)app->rfb;

    char type[32];
    if (!rd_json_get_str(text, "type", type, sizeof(type))) return;

    if (strcmp(type, "touch_down") == 0) {
        if (!ws_slot_is_input_locked(w, slot) && touch) {
            double x = 0, y = 0;
            rd_json_get_double(text, "x", &x);
            rd_json_get_double(text, "y", &y);
            (void)rd_touch_down(touch, (int)(x + 0.5), (int)(y + 0.5));
        }
    } else if (strcmp(type, "touch_move") == 0) {
        if (!ws_slot_is_input_locked(w, slot) && touch) {
            double x = 0, y = 0;
            rd_json_get_double(text, "x", &x);
            rd_json_get_double(text, "y", &y);
            (void)rd_touch_move(touch, (int)(x + 0.5), (int)(y + 0.5), false);
        }
    } else if (strcmp(type, "touch_up") == 0) {
        if (touch) (void)rd_touch_up(touch);
    } else if (strcmp(type, "scroll") == 0) {
        if (!ws_slot_is_input_locked(w, slot) && touch) {
            double x = 0, y = 0, dy = 0;
            rd_json_get_double(text, "x", &x);
            rd_json_get_double(text, "y", &y);
            rd_json_get_double(text, "dy", &dy);
            rd_touch_scroll_async(touch, (int)(x + 0.5), (int)(y + 0.5), dy);
        }
    } else if (strcmp(type, "key") == 0) {
        if (!ws_slot_is_input_locked(w, slot) && rfb) {
            int keysym = 0;
            bool down = false;
            rd_json_get_int(text, "keysym", &keysym);
            rd_json_get_bool(text, "down", &down);
            if (keysym > 0) (void)rd_rfb_client_send_key(rfb, (uint32_t)keysym, down);
        }
    } else if (strcmp(type, "set_view_only") == 0) {
        bool want = false;
        if (rd_json_get_bool(text, "value", &want)) {
            pthread_mutex_lock(&w->ws_lock);
            slot->client_view_only = want;
            pthread_mutex_unlock(&w->ws_lock);
            if (want && touch) rd_touch_ensure_up(touch);
            /* Per-session view-only only: never overwrite owner's global readonly */
            rd_web_broadcast_status(w);
        }
    } else if (strcmp(type, "set_quality") == 0) {
        char qname[32] = "";
        rd_quality_t qp = RD_QUALITY_BALANCED;
        if (rd_json_get_str(text, "value", qname, sizeof(qname)) && rd_quality_from_name(qname, &qp)) {
            pthread_mutex_lock(&app->lock);
            app->cfg.quality_preset = qp;
            pthread_mutex_unlock(&app->lock);
            if (rfb) rd_rfb_client_set_quality(rfb, qp);
            (void)rd_save_config(app);
            rd_web_broadcast_status(w);
        }
    } else if (strcmp(type, "refresh") == 0 || strcmp(type, "request_full") == 0) {
        if (rfb) rd_rfb_client_request_full(rfb);
    } else if (strcmp(type, "wake_screen") == 0) {
        if (!rd_is_input_locked(app)) {
            bool dim = false;
            (void)rd_json_get_bool(text, "dim", &dim);
            rd_trigger_wake_async(app, dim);
        }
    } else if (strcmp(type, "sleep_screen") == 0) {
        if (!rd_is_input_locked(app)) {
            rd_trigger_sleep_async(app);
        }
    }
}

static void handle_ws_session(rd_web_server_t *w, int fd, const char *ip) {
    rd_app_t *app = w->app;
    rd_touch_t *touch = (rd_touch_t *)app->touch;

    /* Clear HTTP handshake read timeout for long-lived WebSocket connection */
    struct timeval zero_tv = { .tv_sec = 0, .tv_usec = 0 };
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &zero_tv, sizeof(zero_tv));

    int slot = -1;
    pthread_mutex_lock(&w->ws_lock);
    if (!w->running) {
        pthread_mutex_unlock(&w->ws_lock);
        return;
    }
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        if (!w->ws_clients[i].active) {
            slot = i;
            w->ws_clients[i].active = true;
            w->ws_clients[i].fd = fd;
            w->ws_clients[i].client_view_only = false;
            break;
        }
    }
    pthread_mutex_unlock(&w->ws_lock);
    if (slot < 0) return;

    int cid = rd_register_client(app, "web", ip, fd);
    if (cid < 0) {
        pthread_mutex_lock(&w->ws_lock);
        w->ws_clients[slot].active = false;
        w->ws_clients[slot].fd = -1;
        w->ws_clients[slot].client_view_only = false;
        pthread_mutex_unlock(&w->ws_lock);
        return;
    }
    w->ws_clients[slot].client_id = cid;
    struct timeval stv = { .tv_sec = 30, .tv_usec = 0 };
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &stv, sizeof(stv));
    int keepalive = 1;
    (void)setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &keepalive, sizeof(keepalive));
    rd_log("[web] 浏览器接入 #%d (%s)", cid, ip);

    /* Reset stale writer_stop / queued_frame before starting RFB so initial keyframe is never dropped */
    pthread_mutex_lock(&w->ws_clients[slot].queue_lock);
    w->ws_clients[slot].writer_stop = false;
    free(w->ws_clients[slot].queued_frame);
    w->ws_clients[slot].queued_frame = NULL;
    w->ws_clients[slot].queued_len = 0;
    pthread_mutex_unlock(&w->ws_clients[slot].queue_lock);

    bool created = false;
    if (ensure_rfb_for_ws(w, &created) != 0) {
        const char *err = "{\"type\":\"error\",\"message\":\"无法连接车机 x11vnc\"}";
        pthread_mutex_lock(&w->ws_clients[slot].write_lock);
        (void)ws_send_frame_locked(fd, 0x01, (const uint8_t *)err, strlen(err));
        pthread_mutex_unlock(&w->ws_clients[slot].write_lock);
        goto cleanup;
    }

    if (!created) {
        uint8_t init_pkt[6];
        build_init_pkt(app, false, init_pkt);
        char status_json[512];
        build_status_json(app, false, status_json, sizeof(status_json));
        pthread_mutex_lock(&w->ws_clients[slot].write_lock);
        (void)ws_send_frame_locked(fd, 0x02, init_pkt, sizeof(init_pkt));
        (void)ws_send_frame_locked(fd, 0x01, (const uint8_t *)status_json, strlen(status_json));
        pthread_mutex_unlock(&w->ws_clients[slot].write_lock);
    }

    if (ws_writer_start(&w->ws_clients[slot]) != 0) {
        rd_log("[web] 无法启动帧发送线程 #%d", cid);
        goto cleanup;
    }

    while (w->running) {
        uint8_t op = 0;
        uint8_t *payload = NULL;
        size_t plen = 0;
        if (ws_read_frame(fd, &op, &payload, &plen) != 0) break;
        if (op == 0x8) {
            pthread_mutex_lock(&w->ws_clients[slot].write_lock);
            (void)ws_send_frame_locked(fd, 0x8, NULL, 0);
            pthread_mutex_unlock(&w->ws_clients[slot].write_lock);
            free(payload);
            break;
        } else if (op == 0x9) {
            pthread_mutex_lock(&w->ws_clients[slot].write_lock);
            (void)ws_send_frame_locked(fd, 0xA, payload, plen);
            pthread_mutex_unlock(&w->ws_clients[slot].write_lock);
        } else if (op == 0x1 && payload) {
            handle_ws_json(w, &w->ws_clients[slot], (const char *)payload);
        }
        free(payload);
    }

cleanup:
    if (touch) rd_touch_ensure_up(touch);
    ws_writer_stop(&w->ws_clients[slot]);
    pthread_mutex_lock(&w->ws_clients[slot].write_lock);
    pthread_mutex_lock(&w->ws_lock);
    w->ws_clients[slot].active = false;
    w->ws_clients[slot].fd = -1;
    w->ws_clients[slot].client_view_only = false;
    int rem = count_ws_clients_locked(w);
    pthread_cond_broadcast(&w->ws_cond);
    pthread_mutex_unlock(&w->ws_lock);
    pthread_mutex_unlock(&w->ws_clients[slot].write_lock);

    rd_unregister_client(app, cid);
    rd_log("[web] 浏览器断开 #%d (剩余 %d)", cid, rem);

    pthread_mutex_lock(&w->rfb_lifecycle_lock);
    pthread_mutex_lock(&w->ws_lock);
    bool stop_rfb = (count_ws_clients_locked(w) == 0);
    pthread_mutex_unlock(&w->ws_lock);
    if (stop_rfb) {
        rd_rfb_client_stop((rd_rfb_client_t *)app->rfb);
    }
    pthread_mutex_unlock(&w->rfb_lifecycle_lock);
}

typedef struct {
    rd_web_server_t *web;
    int fd;
    int http_slot;
    char ip[64];
} http_arg_t;

static void *http_client_thread(void *arg) {
    http_arg_t *ha = (http_arg_t *)arg;
    rd_web_server_t *w = ha->web;
    rd_app_t *app = w->app;
    int fd = ha->fd;

    /* Apply handshake timeout for HTTP header/body reading */
    struct timeval htv = { .tv_sec = RD_HANDSHAKE_TIMEOUT_SEC, .tv_usec = 0 };
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &htv, sizeof(htv));
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &htv, sizeof(htv));

    char req[RD_MAX_HTTP_HDR + 1];
    size_t got = 0;
    char *hdr_end = NULL;
    while (got < RD_MAX_HTTP_HDR) {
        ssize_t n = recv(fd, req + got, RD_MAX_HTTP_HDR - got, 0);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            goto out;
        }
        got += (size_t)n;
        req[got] = '\0';
        hdr_end = strstr(req, "\r\n\r\n");
        if (hdr_end) break;
    }
    if (!hdr_end) {
        http_send(fd, "400 Bad Request", "text/plain", NULL, "Header too large", 16);
        goto out;
    }

    size_t hdr_bytes = (size_t)(hdr_end - req) + 4;
    size_t body_have = got - hdr_bytes;
    char *line_end = strstr(req, "\r\n");
    if (!line_end) goto out;
    *line_end = '\0';

    char method[16], target[1024];
    if (sscanf(req, "%15s %1023s", method, target) != 2) {
        http_send(fd, "400 Bad Request", "text/plain", NULL, "Bad Request", 11);
        goto out;
    }
    const char *hdrs = line_end + 2;
    char path[1024], query[1024];
    query[0] = '\0';
    const char *q = strchr(target, '?');
    if (q) {
        size_t plen = (size_t)(q - target);
        if (plen >= sizeof(path)) plen = sizeof(path) - 1;
        memcpy(path, target, plen);
        path[plen] = '\0';
        snprintf(query, sizeof(query), "%s", q + 1);
    } else {
        snprintf(path, sizeof(path), "%s", target);
    }

    /* WebSocket upgrade: /ws (requires Origin check + valid token via query or cookie) */
    char upg[64];
    if (strcmp(path, "/ws") == 0 && get_header_val(hdrs, "Upgrade", upg, sizeof(upg)) &&
        strcasecmp(upg, "websocket") == 0) {
        char tok[128] = "";
        bool used_cookie = false;
        if (!get_query_param(query, "token", tok, sizeof(tok))) {
            used_cookie = get_cookie_token(hdrs, tok, sizeof(tok));
        }

        char origin[256] = "";
        char host[256] = "";
        bool has_origin = get_header_val(hdrs, "Origin", origin, sizeof(origin)) && origin[0] != '\0';
        bool has_host = get_header_val(hdrs, "Host", host, sizeof(host)) && host[0] != '\0';
        if ((used_cookie && !has_origin) ||
            (has_origin && (!has_host || !origin_matches_host(origin, host)))) {
            http_send(fd, "403 Forbidden", "text/plain", NULL, "Forbidden Origin", 16);
            goto out;
        }

        if (!rd_check_session(app, tok)) {
            http_send(fd, "401 Unauthorized", "text/plain", NULL, "Unauthorized", 12);
            goto out;
        }
        char ws_key[128];
        if (!get_header_val(hdrs, "Sec-WebSocket-Key", ws_key, sizeof(ws_key))) {
            http_send(fd, "400 Bad Request", "text/plain", NULL, "Missing key", 11);
            goto out;
        }
        char accept[64];
        rd_ws_accept_key(ws_key, accept);
        char resp[256];
        int rn = snprintf(resp, sizeof(resp),
                          "HTTP/1.1 101 Switching Protocols\r\n"
                          "Upgrade: websocket\r\n"
                          "Connection: Upgrade\r\n"
                          "Sec-WebSocket-Accept: %s\r\n\r\n",
                          accept);
        if (rn > 0 && rd_send_all(fd, resp, (size_t)rn) == 0) {
            handle_ws_session(w, fd, ha->ip);
        }
        goto out;
    }

    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/auth") == 0) {
        if (!check_csrf_headers(hdrs)) {
            const char *err = "{\"ok\":false,\"message\":\"forbidden origin\"}";
            http_send(fd, "403 Forbidden", "application/json; charset=utf-8", NULL, err, strlen(err));
            goto out;
        }
        char cl_str[32];
        size_t cl = 0;
        if (get_header_val(hdrs, "Content-Length", cl_str, sizeof(cl_str))) {
            long tmp = strtol(cl_str, NULL, 10);
            if (tmp > 0 && (size_t)tmp <= RD_MAX_HTTP_BODY) cl = (size_t)tmp;
            else if (tmp > (long)RD_MAX_HTTP_BODY) {
                http_send(fd, "413 Payload Too Large", "application/json", NULL,
                          "{\"ok\":false,\"message\":\"body too large\"}", 40);
                goto out;
            }
        }
        char *body = (char *)calloc(1, cl + 1);
        if (!body) goto out;
        size_t copy_n = body_have > cl ? cl : body_have;
        if (copy_n > 0) memcpy(body, hdr_end + 4, copy_n);
        if (copy_n < cl && rd_recv_all(fd, body + copy_n, cl - copy_n) != 0) {
            free(body);
            goto out;
        }

        int64_t retry_after = 0;
        if (rd_auth_is_locked_out(app, &retry_after)) {
            free(body);
            char rhdr[64];
            snprintf(rhdr, sizeof(rhdr), "Retry-After: %lld\r\n",
                     (long long)(retry_after > 0 ? retry_after : RD_AUTH_LOCKOUT_SEC));
            const char *err = "{\"ok\":false,\"message\":\"错误次数过多，请 30 秒后再试\"}";
            http_send(fd, "429 Too Many Requests", "application/json; charset=utf-8", rhdr, err, strlen(err));
            goto out;
        }

        char input_pin[64] = "";
        rd_json_get_str(body, "pin", input_pin, sizeof(input_pin));
        free(body);

        char cur_pin[32];
        rd_get_pin(app, cur_pin, sizeof(cur_pin));
        if (!rd_ct_equal(input_pin, cur_pin)) {
            (void)rd_auth_record_failure(app);
            usleep(400000);
            const char *err = "{\"ok\":false,\"message\":\"访问码错误\"}";
            http_send(fd, "403 Forbidden", "application/json; charset=utf-8", NULL, err, strlen(err));
            goto out;
        }
        rd_auth_reset_failures(app);
        char token[64];
        if (!rd_create_session(app, token, sizeof(token))) {
            const char *err = "{\"ok\":false,\"message\":\"会话数已满\"}";
            http_send(fd, "503 Service Unavailable", "application/json; charset=utf-8", NULL, err, strlen(err));
            goto out;
        }
        char set_cookie[200];
        snprintf(set_cookie, sizeof(set_cookie),
                 "Set-Cookie: rd_session=%s; Path=/; HttpOnly; SameSite=Strict\r\n", token);
        char ok_json[256];
        snprintf(ok_json, sizeof(ok_json), "{\"ok\":true,\"token\":\"%s\"}", token);
        http_send(fd, "200 OK", "application/json; charset=utf-8", set_cookie, ok_json, strlen(ok_json));
        goto out;
    }

    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/logout") == 0) {
        if (!check_csrf_headers(hdrs)) {
            const char *err = "{\"ok\":false,\"message\":\"forbidden origin\"}";
            http_send(fd, "403 Forbidden", "application/json; charset=utf-8", NULL, err, strlen(err));
            goto out;
        }
        char tok[128] = "";
        if (get_cookie_token(hdrs, tok, sizeof(tok))) {
            rd_remove_session(app, tok);
        }
        const char *ok_json = "{\"ok\":true}";
        http_send(fd, "200 OK", "application/json; charset=utf-8",
                  "Set-Cookie: rd_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict\r\n",
                  ok_json, strlen(ok_json));
        goto out;
    }

    if (strcmp(method, "GET") != 0) {
        http_send(fd, "405 Method Not Allowed", "text/plain", NULL, "Method Not Allowed", 18);
        goto out;
    }

    if (strcmp(path, "/") == 0 || strcmp(path, "/remote.html") == 0 || strcmp(path, "/index.html") == 0) {
        char fpath[512];
        snprintf(fpath, sizeof(fpath), "%s/remote.html", app->cfg.http_dir);
        size_t sz = 0;
        char *html = read_file_all(fpath, &sz);
        if (!html) {
            http_send(fd, "404 Not Found", "text/plain", NULL, "remote.html missing", 19);
        } else {
            http_send(fd, "200 OK", "text/html; charset=utf-8", NULL, html, sz);
            free(html);
        }
        goto out;
    }

    if (strcmp(path, "/api/ping") == 0) {
        const char *pong = "{\"ok\":true,\"app\":\"remote.desktop\",\"version\":\"" RD_VERSION "\"}";
        http_send(fd, "200 OK", "application/json; charset=utf-8", NULL, pong, strlen(pong));
        goto out;
    }

    http_send(fd, "404 Not Found", "text/plain", NULL, "Not Found", 9);

out:
    pthread_mutex_lock(&w->ws_lock);
    if (ha->http_slot >= 0 && ha->http_slot < RD_MAX_HTTP_THREADS) {
        w->active_http_fds[ha->http_slot] = -1;
    }
    pthread_mutex_unlock(&w->ws_lock);
    rd_safe_close(&fd);
    free(ha);
    pthread_mutex_lock(&w->ws_lock);
    if (w->active_http_threads > 0) w->active_http_threads--;
    pthread_cond_broadcast(&w->ws_cond);
    pthread_mutex_unlock(&w->ws_lock);
    return NULL;
}

static void *web_accept_thread(void *arg) {
    rd_web_server_t *w = (rd_web_server_t *)arg;
    while (w->running) {
        struct pollfd pfd = { .fd = w->listen_fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, 500);
        if (pr <= 0) continue;
        struct sockaddr_in addr;
        socklen_t alen = sizeof(addr);
        int cfd = accept(w->listen_fd, (struct sockaddr *)&addr, &alen);
        if (cfd < 0) {
            if (errno == EINTR) continue;
            if (!w->running) break;
            continue;
        }
        rd_set_nodelay(cfd);

        int http_slot = -1;
        pthread_mutex_lock(&w->ws_lock);
        if (w->running && w->active_http_threads < RD_MAX_HTTP_THREADS) {
            for (int i = 0; i < RD_MAX_HTTP_THREADS; i++) {
                if (w->active_http_fds[i] < 0) {
                    http_slot = i;
                    w->active_http_fds[i] = cfd;
                    w->active_http_threads++;
                    break;
                }
            }
        }
        pthread_mutex_unlock(&w->ws_lock);
        if (http_slot < 0) {
            close(cfd);
            continue;
        }

        http_arg_t *ha = (http_arg_t *)calloc(1, sizeof(*ha));
        if (!ha) {
            pthread_mutex_lock(&w->ws_lock);
            w->active_http_fds[http_slot] = -1;
            if (w->active_http_threads > 0) w->active_http_threads--;
            pthread_cond_broadcast(&w->ws_cond);
            pthread_mutex_unlock(&w->ws_lock);
            close(cfd);
            continue;
        }
        ha->web = w;
        ha->fd = cfd;
        ha->http_slot = http_slot;
        inet_ntop(AF_INET, &addr.sin_addr, ha->ip, sizeof(ha->ip));
        pthread_t th;
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        (void)pthread_attr_setstacksize(&attr, RD_THREAD_STACK_SIZE);
        if (pthread_create(&th, &attr, http_client_thread, ha) != 0) {
            pthread_mutex_lock(&w->ws_lock);
            w->active_http_fds[http_slot] = -1;
            if (w->active_http_threads > 0) w->active_http_threads--;
            pthread_cond_broadcast(&w->ws_cond);
            pthread_mutex_unlock(&w->ws_lock);
            close(cfd);
            free(ha);
        }
        pthread_attr_destroy(&attr);
    }
    return NULL;
}

int rd_web_server_start(rd_web_server_t *w, rd_app_t *app, int port) {
    memset(w, 0, sizeof(*w));
    w->app = app;
    w->listen_fd = -1;
    pthread_mutex_init(&w->rfb_lifecycle_lock, NULL);
    pthread_mutex_init(&w->ws_lock, NULL);
    pthread_cond_init(&w->ws_cond, NULL);
    pthread_mutex_init(&w->frame_lock, NULL);
    pthread_cond_init(&w->frame_cond, NULL);
    for (int i = 0; i < RD_MAX_HTTP_THREADS; i++) {
        w->active_http_fds[i] = -1;
    }
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        w->ws_clients[i].web = w;
        w->ws_clients[i].fd = -1;
        pthread_mutex_init(&w->ws_clients[i].write_lock, NULL);
        pthread_mutex_init(&w->ws_clients[i].queue_lock, NULL);
        pthread_cond_init(&w->ws_clients[i].queue_cond, NULL);
    }

    /* Always initialize RFB client (fd=-1 & mutexes) even if web port is disabled */
    rd_rfb_client_init((rd_rfb_client_t *)app->rfb, w, on_rfb_init, on_rfb_frame, on_rfb_close);

    if (port <= 0) return 0;

    int lfd = rd_tcp_listen("0.0.0.0", port);
    if (lfd < 0) {
        rd_log("[web] 监听 0.0.0.0:%d 失败: %s", port, strerror(errno));
        return -1;
    }
    w->listen_fd = lfd;
    w->running = 1;
    if (pthread_create(&w->frame_sender_thread, NULL, frame_sender_thread, w) != 0) {
        rd_safe_close(&w->listen_fd);
        w->running = 0;
        return -1;
    }
    w->frame_sender_started = true;
    if (pthread_create(&w->accept_thread, NULL, web_accept_thread, w) != 0) {
        pthread_mutex_lock(&w->frame_lock);
        w->running = 0;
        pthread_cond_broadcast(&w->frame_cond);
        pthread_mutex_unlock(&w->frame_lock);
        pthread_join(w->frame_sender_thread, NULL);
        w->frame_sender_started = false;
        rd_safe_close(&w->listen_fd);
        return -1;
    }
    w->started = true;
    rd_log("[web] 网页远控已监听 :%d", port);
    return 0;
}

void rd_web_server_stop(rd_web_server_t *w) {
    pthread_mutex_lock(&w->frame_lock);
    w->running = 0;
    pthread_cond_broadcast(&w->frame_cond);
    pthread_mutex_unlock(&w->frame_lock);
    rd_safe_close(&w->listen_fd);

    pthread_mutex_lock(&w->ws_lock);
    for (int i = 0; i < RD_MAX_WS_CLIENTS; i++) {
        if (w->ws_clients[i].active && w->ws_clients[i].fd >= 0) {
            shutdown(w->ws_clients[i].fd, SHUT_RDWR);
        }
    }
    for (int i = 0; i < RD_MAX_HTTP_THREADS; i++) {
        if (w->active_http_fds[i] >= 0) {
            shutdown(w->active_http_fds[i], SHUT_RDWR);
        }
    }
    pthread_mutex_unlock(&w->ws_lock);

    if (w->started) {
        pthread_join(w->accept_thread, NULL);
        w->started = false;
    }
    if (w->app && w->app->rfb) {
        pthread_mutex_lock(&w->rfb_lifecycle_lock);
        rd_rfb_client_stop((rd_rfb_client_t *)w->app->rfb);
        pthread_mutex_unlock(&w->rfb_lifecycle_lock);
    }
    if (w->frame_sender_started) {
        pthread_join(w->frame_sender_thread, NULL);
        w->frame_sender_started = false;
    }
    pthread_mutex_lock(&w->ws_lock);
    for (int i = 0; i < RD_MAX_HTTP_THREADS; i++) {
        if (w->active_http_fds[i] >= 0) {
            shutdown(w->active_http_fds[i], SHUT_RDWR);
        }
    }
    while (count_ws_clients_locked(w) > 0 || w->active_http_threads > 0) {
        pthread_cond_wait(&w->ws_cond, &w->ws_lock);
    }
    pthread_mutex_unlock(&w->ws_lock);
    pthread_mutex_lock(&w->frame_lock);
    free(w->pending_frame);
    w->pending_frame = NULL;
    w->pending_len = 0;
    pthread_mutex_unlock(&w->frame_lock);
}
