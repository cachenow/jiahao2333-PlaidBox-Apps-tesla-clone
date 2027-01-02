#include "vnc_proxy.h"
#include "crypto.h"
#include "touch.h"
#include "x11vnc_mgr.h"

#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static uint16_t be16(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | p[1]);
}

static uint32_t be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16)
         | ((uint32_t)p[2] << 8)  | (uint32_t)p[3];
}

static void wr_be16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)((v >> 8) & 0xFFu);
    p[1] = (uint8_t)(v & 0xFFu);
}

static void wr_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)((v >> 24) & 0xFFu);
    p[1] = (uint8_t)((v >> 16) & 0xFFu);
    p[2] = (uint8_t)((v >> 8) & 0xFFu);
    p[3] = (uint8_t)(v & 0xFFu);
}

static bool is_allowed_enc(int32_t e) {
    if (e == 0 || e == 1 || e == 2 || e == 5 || e == 6 || e == 7 || e == 16) return true;
    if (e == -223 || e == -239 || e == -232) return true;
    if (e >= -32 && e <= -23) return true;
    if (e >= -256 && e <= -247) return true;
    return false;
}

typedef struct {
    rd_vnc_proxy_t *proxy;
    int cfd;
    int slot;
    char ip[64];
} vnc_client_arg_t;

static void send_sec_result(int fd, uint32_t code, const char *reason) {
    uint8_t r[4];
    wr_be32(r, code);
    (void)rd_send_all(fd, r, 4);
    if (code != 0 && reason) {
        uint32_t len = (uint32_t)strlen(reason);
        uint8_t lb[4];
        wr_be32(lb, len);
        (void)rd_send_all(fd, lb, 4);
        (void)rd_send_all(fd, reason, len);
    }
}

typedef struct {
    int sfd;
    int cfd;
    volatile int *alive;
} s2c_arg_t;

static void *s2c_relay_thread(void *arg) {
    s2c_arg_t *sa = (s2c_arg_t *)arg;
    uint8_t buf[32768];
    while (*sa->alive) {
        ssize_t n = recv(sa->sfd, buf, sizeof(buf), 0);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            break;
        }
        if (rd_send_all(sa->cfd, buf, (size_t)n) != 0) break;
    }
    *sa->alive = 0;
    shutdown(sa->cfd, SHUT_RDWR);
    shutdown(sa->sfd, SHUT_RDWR);
    return NULL;
}

static void handle_c2s(rd_app_t *app, int cfd, int sfd, volatile int *alive) {
    rd_touch_t *touch = (rd_touch_t *)app->touch;
    uint8_t prev_btn = 0;

    while (*alive) {
        uint8_t mtype = 0;
        if (rd_recv_all(cfd, &mtype, 1) != 0) break;

        if (mtype == 0) { /* SetPixelFormat (20B) */
            uint8_t rest[19];
            if (rd_recv_all(cfd, rest, 19) != 0) break;
            uint8_t msg[20];
            msg[0] = 0;
            memcpy(msg + 1, rest, 19);
            if (rd_send_all(sfd, msg, 20) != 0) break;
        } else if (mtype == 2) { /* SetEncodings */
            uint8_t hdr[3];
            if (rd_recv_all(cfd, hdr, 3) != 0) break;
            uint16_t n = be16(hdr + 1);
            if (n > 256) break;
            uint8_t *raw = n ? (uint8_t *)malloc((size_t)n * 4) : NULL;
            if (n && !raw) break;
            if (n && rd_recv_all(cfd, raw, (size_t)n * 4) != 0) { free(raw); break; }
            int32_t kept[256];
            int k = 0;
            for (uint16_t i = 0; i < n; i++) {
                int32_t enc = (int32_t)be32(raw + i * 4);
                if (is_allowed_enc(enc) && k < 256) kept[k++] = enc;
            }
            free(raw);
            if (k == 0) kept[k++] = 0;
            uint8_t out[4 + 256 * 4];
            out[0] = 2;
            out[1] = hdr[0];
            wr_be16(out + 2, (uint16_t)k);
            for (int i = 0; i < k; i++) wr_be32(out + 4 + i * 4, (uint32_t)kept[i]);
            if (rd_send_all(sfd, out, 4 + (size_t)k * 4) != 0) break;
        } else if (mtype == 3) { /* FramebufferUpdateRequest (10B) */
            uint8_t rest[9];
            if (rd_recv_all(cfd, rest, 9) != 0) break;
            uint8_t msg[10];
            msg[0] = 3;
            memcpy(msg + 1, rest, 9);
            if (rd_send_all(sfd, msg, 10) != 0) break;
        } else if (mtype == 4) { /* KeyEvent (8B) */
            uint8_t rest[7];
            if (rd_recv_all(cfd, rest, 7) != 0) break;
            if (!rd_is_input_locked(app)) {
                uint8_t msg[8];
                msg[0] = 4;
                memcpy(msg + 1, rest, 7);
                if (rd_send_all(sfd, msg, 8) != 0) break;
            }
        } else if (mtype == 5) { /* PointerEvent (6B) -> intercept for evdev touch */
            uint8_t rest[5];
            if (rd_recv_all(cfd, rest, 5) != 0) break;
            uint8_t btn = rest[0];
            int x = (int)be16(rest + 1);
            int y = (int)be16(rest + 3);
            if (!rd_is_input_locked(app) && touch) {
                bool left_now = (btn & 1u) != 0;
                bool left_prev = (prev_btn & 1u) != 0;
                if (left_now && !left_prev) {
                    (void)rd_touch_down(touch, x, y);
                } else if (left_now && left_prev) {
                    (void)rd_touch_move(touch, x, y, false);
                } else if (!left_now && left_prev) {
                    (void)rd_touch_up(touch);
                }
                if ((btn & 8u) && !(prev_btn & 8u)) {
                    rd_touch_scroll_async(touch, x, y, -120.0);
                } else if ((btn & 16u) && !(prev_btn & 16u)) {
                    rd_touch_scroll_async(touch, x, y, 120.0);
                }
            }
            prev_btn = btn;
        } else if (mtype == 6) { /* ClientCutText */
            uint8_t hdr[7];
            if (rd_recv_all(cfd, hdr, 7) != 0) break;
            uint32_t tlen = be32(hdr + 3);
            if (tlen > 1048576u) break;
            uint8_t *buf = (uint8_t *)malloc(8 + tlen);
            if (!buf) break;
            buf[0] = 6;
            memcpy(buf + 1, hdr, 7);
            if (tlen && rd_recv_all(cfd, buf + 8, tlen) != 0) { free(buf); break; }
            int rc = rd_send_all(sfd, buf, 8 + tlen);
            free(buf);
            if (rc != 0) break;
        } else if (mtype == 150) { /* EnableContinuousUpdates (10B) */
            uint8_t rest[9];
            if (rd_recv_all(cfd, rest, 9) != 0) break;
            uint8_t msg[10];
            msg[0] = 150;
            memcpy(msg + 1, rest, 9);
            if (rd_send_all(sfd, msg, 10) != 0) break;
        } else if (mtype == 248) { /* Fence */
            uint8_t hdr[8];
            if (rd_recv_all(cfd, hdr, 8) != 0) break;
            uint8_t flen = hdr[7];
            uint8_t buf[9 + 256];
            buf[0] = 248;
            memcpy(buf + 1, hdr, 8);
            if (flen && rd_recv_all(cfd, buf + 9, flen) != 0) break;
            if (rd_send_all(sfd, buf, 9 + flen) != 0) break;
        } else if (mtype == 251) { /* SetDesktopSize */
            uint8_t hdr[7];
            if (rd_recv_all(cfd, hdr, 7) != 0) break;
            uint8_t ns = hdr[5];
            size_t plen = (size_t)ns * 16;
            uint8_t *buf = (uint8_t *)malloc(8 + plen);
            if (!buf) break;
            buf[0] = 251;
            memcpy(buf + 1, hdr, 7);
            if (plen && rd_recv_all(cfd, buf + 8, plen) != 0) { free(buf); break; }
            int rc = rd_send_all(sfd, buf, 8 + plen);
            free(buf);
            if (rc != 0) break;
        } else {
            rd_log("[vnc] 未知客户端消息 %u，断开", mtype);
            break;
        }
    }
    *alive = 0;
}

static void *vnc_client_thread(void *arg) {
    vnc_client_arg_t *ca = (vnc_client_arg_t *)arg;
    rd_vnc_proxy_t *proxy = ca->proxy;
    rd_app_t *app = proxy->app;
    rd_x11vnc_mgr_t *xmgr = (rd_x11vnc_mgr_t *)app->x11vnc;
    rd_touch_t *touch = (rd_touch_t *)app->touch;
    int cfd = ca->cfd;
    int sfd = -1;
    bool acquired = false;
    int cid = -1;
    rd_set_nodelay(cfd);

    /* Handshake read/write timeout to prevent slowloris stalling */
    struct timeval htv = { .tv_sec = RD_HANDSHAKE_TIMEOUT_SEC, .tv_usec = 0 };
    (void)setsockopt(cfd, SOL_SOCKET, SO_RCVTIMEO, &htv, sizeof(htv));
    (void)setsockopt(cfd, SOL_SOCKET, SO_SNDTIMEO, &htv, sizeof(htv));

    /* Check if VNC proxy is enabled */
    pthread_mutex_lock(&app->lock);
    bool vnc_on = app->cfg.vnc_enabled;
    pthread_mutex_unlock(&app->lock);
    if (!vnc_on) goto done;

    /* 1. RFB 3.8 version handshake with enforced Security Type 2 (VNC Auth DES) */
    if (rd_send_all(cfd, "RFB 003.008\n", 12) != 0) goto done;
    char cv[12];
    if (rd_recv_all(cfd, cv, 12) != 0 || memcmp(cv, "RFB ", 4) != 0) goto done;
    int minor = 8;
    if (cv[8] >= '0' && cv[8] <= '9' && cv[9] >= '0' && cv[9] <= '9' && cv[10] >= '0' && cv[10] <= '9') {
        minor = (cv[8] - '0') * 100 + (cv[9] - '0') * 10 + (cv[10] - '0');
    }

    if (minor >= 7) {
        uint8_t offer[2] = { 1, 2 }; /* Only VNC Authentication (2) */
        if (rd_send_all(cfd, offer, 2) != 0) goto done;
        uint8_t choice = 0;
        if (rd_recv_all(cfd, &choice, 1) != 0 || choice != 2) {
            if (minor >= 8) send_sec_result(cfd, 1, "Only VNC Auth (type 2) is allowed");
            goto done;
        }
    } else {
        uint8_t offer33[4];
        wr_be32(offer33, 2);
        if (rd_send_all(cfd, offer33, 4) != 0) goto done;
    }

    /* Send 16-byte DES challenge & verify response against PIN */
    uint8_t challenge[16], resp[16], expected[16];
    rd_rand_bytes(challenge, sizeof(challenge));
    if (rd_send_all(cfd, challenge, 16) != 0) goto done;
    if (rd_recv_all(cfd, resp, 16) != 0) goto done;

    if (rd_auth_is_locked_out(app, NULL)) {
        rd_log("[vnc] 认证冷却锁定中，拒绝连接 (%s)", ca->ip);
        send_sec_result(cfd, 1, "Too many failed attempts");
        goto done;
    }

    char pin[32];
    rd_get_pin(app, pin, sizeof(pin));
    rd_vnc_auth_encrypt(pin, challenge, expected);
    if (!rd_ct_equal_bytes(resp, expected, 16)) {
        (void)rd_auth_record_failure(app);
        rd_log("[vnc] 密码校验失败 (%s)", ca->ip);
        usleep(1000000);
        send_sec_result(cfd, 1, "Invalid PIN");
        goto done;
    }
    rd_auth_reset_failures(app);
    send_sec_result(cfd, 0, NULL);

    /* Clear handshake timeout now that authentication succeeded */
    struct timeval zero_tv = { .tv_sec = 0, .tv_usec = 0 };
    (void)setsockopt(cfd, SOL_SOCKET, SO_RCVTIMEO, &zero_tv, sizeof(zero_tv));
    (void)setsockopt(cfd, SOL_SOCKET, SO_SNDTIMEO, &zero_tv, sizeof(zero_tv));

    cid = rd_register_client(app, "vnc", ca->ip, cfd);
    if (cid < 0) goto done;
    rd_log("[vnc] 客户端接入 #%d (%s)", cid, ca->ip);

    /* 2. ClientInit */
    uint8_t cinit = 0;
    if (rd_recv_all(cfd, &cinit, 1) != 0) goto done;

    /* 3. Acquire internal x11vnc and perform passwordless loopback handshake */
    if (rd_x11vnc_acquire(xmgr) != 0) {
        rd_log("[vnc] 内部 x11vnc 不可用");
        goto done;
    }
    acquired = true;

    sfd = rd_tcp_connect("127.0.0.1", rd_x11vnc_get_port(xmgr), 3000);
    if (sfd < 0) goto done;
    rd_set_nodelay(sfd);

    char sbanner[12];
    if (rd_recv_all(sfd, sbanner, 12) != 0 || memcmp(sbanner, "RFB ", 4) != 0) goto done;
    if (rd_send_all(sfd, "RFB 003.008\n", 12) != 0) goto done;
    uint8_t nsec = 0;
    if (rd_recv_all(sfd, &nsec, 1) != 0 || nsec == 0) goto done;
    uint8_t stypes[256];
    if (rd_recv_all(sfd, stypes, nsec) != 0) goto done;
    uint8_t pick = 1;
    bool has1 = false;
    for (int i = 0; i < nsec; i++) if (stypes[i] == 1) has1 = true;
    if (!has1) goto done;
    if (rd_send_all(sfd, &pick, 1) != 0) goto done;
    uint8_t sres[4];
    if (rd_recv_all(sfd, sres, 4) != 0 || be32(sres) != 0) goto done;

    /* Always share upstream so Web UI and VNC proxy can coexist */
    uint8_t shared = 1;
    if (rd_send_all(sfd, &shared, 1) != 0) goto done;

    uint8_t sinit[24];
    if (rd_recv_all(sfd, sinit, 24) != 0) goto done;
    int fb_w = (int)be16(sinit);
    int fb_h = (int)be16(sinit + 2);
    uint32_t nlen = be32(sinit + 20);
    if (nlen > 4096) goto done;
    uint8_t *name_buf = nlen ? (uint8_t *)malloc(nlen) : NULL;
    if (nlen && (!name_buf || rd_recv_all(sfd, name_buf, nlen) != 0)) { free(name_buf); goto done; }

    pthread_mutex_lock(&app->lock);
    if (fb_w > 0 && fb_h > 0) {
        app->fb_w = fb_w;
        app->fb_h = fb_h;
    }
    pthread_mutex_unlock(&app->lock);
    if (touch) rd_touch_set_fb_size(touch, fb_w, fb_h);

    if (rd_send_all(cfd, sinit, 24) != 0 || (nlen && rd_send_all(cfd, name_buf, nlen) != 0)) {
        free(name_buf);
        goto done;
    }
    free(name_buf);

    /* 4. Bidirectional relay */
    volatile int alive = 1;
    s2c_arg_t sa = { .sfd = sfd, .cfd = cfd, .alive = &alive };
    pthread_t s2c_th;
    pthread_attr_t rattr;
    pthread_attr_init(&rattr);
    (void)pthread_attr_setstacksize(&rattr, RD_THREAD_STACK_SIZE);
    int rrc = pthread_create(&s2c_th, &rattr, s2c_relay_thread, &sa);
    pthread_attr_destroy(&rattr);
    if (rrc == 0) {
        handle_c2s(app, cfd, sfd, &alive);
        alive = 0;
        shutdown(sfd, SHUT_RDWR);
        shutdown(cfd, SHUT_RDWR);
        pthread_join(s2c_th, NULL);
    }

done:
    if (touch) rd_touch_ensure_up(touch);
    /* Unregister client & clear active_fds BEFORE closing cfd to prevent FD reuse race */
    if (cid >= 0) {
        rd_unregister_client(app, cid);
        rd_log("[vnc] 客户端断开 #%d (%s)", cid, ca->ip);
    }
    pthread_mutex_lock(&proxy->lock);
    if (ca->slot >= 0 && ca->slot < RD_MAX_VNC_THREADS) {
        proxy->active_fds[ca->slot] = -1;
    }
    pthread_mutex_unlock(&proxy->lock);
    rd_safe_close(&sfd);
    rd_safe_close(&cfd);
    if (acquired) rd_x11vnc_release(xmgr);
    free(ca);
    pthread_mutex_lock(&proxy->lock);
    if (proxy->active_threads > 0) proxy->active_threads--;
    pthread_cond_broadcast(&proxy->cond);
    pthread_mutex_unlock(&proxy->lock);
    return NULL;
}

static void *vnc_accept_thread(void *arg) {
    rd_vnc_proxy_t *p = (rd_vnc_proxy_t *)arg;
    while (p->running) {
        struct pollfd pfd = { .fd = p->listen_fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, 500);
        if (pr <= 0) continue;
        struct sockaddr_in addr;
        socklen_t alen = sizeof(addr);
        int cfd = accept(p->listen_fd, (struct sockaddr *)&addr, &alen);
        if (cfd < 0) {
            if (errno == EINTR) continue;
            if (!p->running) break;
            continue;
        }

        int slot = -1;
        pthread_mutex_lock(&p->lock);
        if (p->running && p->active_threads < RD_MAX_VNC_THREADS) {
            for (int i = 0; i < RD_MAX_VNC_THREADS; i++) {
                if (p->active_fds[i] < 0) {
                    slot = i;
                    p->active_fds[i] = cfd;
                    p->active_threads++;
                    break;
                }
            }
        }
        pthread_mutex_unlock(&p->lock);
        if (slot < 0) {
            close(cfd);
            continue;
        }

        vnc_client_arg_t *ca = (vnc_client_arg_t *)calloc(1, sizeof(*ca));
        if (!ca) {
            pthread_mutex_lock(&p->lock);
            p->active_fds[slot] = -1;
            if (p->active_threads > 0) p->active_threads--;
            pthread_cond_broadcast(&p->cond);
            pthread_mutex_unlock(&p->lock);
            close(cfd);
            continue;
        }
        ca->proxy = p;
        ca->cfd = cfd;
        ca->slot = slot;
        inet_ntop(AF_INET, &addr.sin_addr, ca->ip, sizeof(ca->ip));

        pthread_t th;
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        (void)pthread_attr_setstacksize(&attr, RD_THREAD_STACK_SIZE);
        if (pthread_create(&th, &attr, vnc_client_thread, ca) != 0) {
            pthread_mutex_lock(&p->lock);
            p->active_fds[slot] = -1;
            if (p->active_threads > 0) p->active_threads--;
            pthread_cond_broadcast(&p->cond);
            pthread_mutex_unlock(&p->lock);
            close(cfd);
            free(ca);
        }
        pthread_attr_destroy(&attr);
    }
    return NULL;
}

int rd_vnc_proxy_start(rd_vnc_proxy_t *p, rd_app_t *app, int port) {
    if (!p->sync_inited) {
        memset(p, 0, sizeof(*p));
        pthread_mutex_init(&p->lock, NULL);
        pthread_cond_init(&p->cond, NULL);
        p->listen_fd = -1;
        for (int i = 0; i < RD_MAX_VNC_THREADS; i++) p->active_fds[i] = -1;
        p->sync_inited = true;
    }
    p->app = app;
    if (p->started) return 0;
    if (port <= 0) return 0;

    int lfd = rd_tcp_listen("0.0.0.0", port);
    if (lfd < 0) {
        rd_log("[vnc] 监听 0.0.0.0:%d 失败: %s", port, strerror(errno));
        return -1;
    }
    p->listen_fd = lfd;
    pthread_mutex_lock(&p->lock);
    p->running = 1;
    pthread_mutex_unlock(&p->lock);
    if (pthread_create(&p->accept_thread, NULL, vnc_accept_thread, p) != 0) {
        rd_safe_close(&p->listen_fd);
        pthread_mutex_lock(&p->lock);
        p->running = 0;
        pthread_mutex_unlock(&p->lock);
        return -1;
    }
    p->started = true;
    rd_log("[vnc] 原生 VNC 代理已监听 :%d (强制 VNC Auth DES)", port);
    return 0;
}

void rd_vnc_proxy_stop(rd_vnc_proxy_t *p) {
    if (!p) return;
    if (!p->sync_inited) {
        p->running = 0;
        return;
    }
    bool was_started = p->started;
    pthread_mutex_lock(&p->lock);
    p->running = 0;
    for (int i = 0; i < RD_MAX_VNC_THREADS; i++) {
        if (p->active_fds[i] >= 0) {
            shutdown(p->active_fds[i], SHUT_RDWR);
        }
    }
    pthread_mutex_unlock(&p->lock);

    rd_safe_close(&p->listen_fd);
    if (p->started) {
        pthread_join(p->accept_thread, NULL);
        p->started = false;
    }

    pthread_mutex_lock(&p->lock);
    for (int i = 0; i < RD_MAX_VNC_THREADS; i++) {
        if (p->active_fds[i] >= 0) {
            shutdown(p->active_fds[i], SHUT_RDWR);
        }
    }
    while (p->active_threads > 0) {
        pthread_cond_wait(&p->cond, &p->lock);
    }
    pthread_mutex_unlock(&p->lock);
    if (was_started) {
        rd_log("[vnc] 原生 VNC 代理已停止");
    }
}
