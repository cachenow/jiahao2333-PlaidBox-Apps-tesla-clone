#include "common.h"
#include "crypto.h"
#include "rfb_client.h"
#include "touch.h"
#include "vnc_proxy.h"
#include "web_server.h"
#include "x11vnc_mgr.h"

#include <arpa/inet.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop_req = 0;
static pthread_mutex_t g_file_io_lock = PTHREAD_MUTEX_INITIALIZER;

static void on_sig(int sig) {
    (void)sig;
    g_stop_req = 1;
}

/* ---- Core utility helpers ---- */
int64_t rd_now_sec(void) {
    return (int64_t)time(NULL);
}

int64_t rd_now_ms(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (int64_t)tv.tv_sec * 1000LL + (int64_t)(tv.tv_usec / 1000);
}

void rd_log(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    fputc('\n', stderr);
    fflush(stderr);
    va_end(ap);
}

int rd_send_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, p + sent, len - sent, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        sent += (size_t)n;
    }
    return 0;
}

int rd_recv_all(int fd, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    while (got < len) {
        ssize_t n = recv(fd, p + got, len - got, 0);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        got += (size_t)n;
    }
    return 0;
}

int rd_tcp_listen(const char *host, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)port);
    if (inet_pton(AF_INET, host, &addr.sin_addr) != 1) {
        close(fd);
        return -1;
    }
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(fd, 16) != 0) {
        int e = errno;
        close(fd);
        errno = e;
        return -1;
    }
    return fd;
}

int rd_tcp_connect(const char *host, int port, int timeout_ms) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags >= 0) fcntl(fd, F_SETFL, flags | O_NONBLOCK);

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)port);
    if (inet_pton(AF_INET, host, &addr.sin_addr) != 1) {
        close(fd);
        return -1;
    }
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    if (rc < 0 && errno != EINPROGRESS) {
        close(fd);
        return -1;
    }
    if (rc != 0) {
        struct pollfd pfd = { .fd = fd, .events = POLLOUT, .revents = 0 };
        int pr = poll(&pfd, 1, timeout_ms > 0 ? timeout_ms : 2000);
        if (pr <= 0) {
            close(fd);
            return -1;
        }
        int so_err = 0;
        socklen_t slen = sizeof(so_err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) != 0 || so_err != 0) {
            close(fd);
            return -1;
        }
    }
    if (flags >= 0) fcntl(fd, F_SETFL, flags);
    return fd;
}

void rd_safe_close(int *fd) {
    if (fd && *fd >= 0) {
        int old = *fd;
        *fd = -1;
        shutdown(old, SHUT_RDWR);
        close(old);
    }
}

/* ---- Minimal JSON helpers ---- */
void rd_json_escape(const char *src, char *dst, size_t dst_sz) {
    if (!dst_sz) return;
    size_t j = 0;
    for (size_t i = 0; src && src[i] && j + 2 < dst_sz; i++) {
        unsigned char c = (unsigned char)src[i];
        if (c == '"' || c == '\\') {
            if (j + 3 >= dst_sz) break;
            dst[j++] = '\\';
            dst[j++] = (char)c;
        } else if (c == '\n') {
            if (j + 3 >= dst_sz) break;
            dst[j++] = '\\';
            dst[j++] = 'n';
        } else if (c == '\r') {
            if (j + 3 >= dst_sz) break;
            dst[j++] = '\\';
            dst[j++] = 'r';
        } else if (c == '\t') {
            if (j + 3 >= dst_sz) break;
            dst[j++] = '\\';
            dst[j++] = 't';
        } else if (c < 0x20) {
            continue;
        } else {
            dst[j++] = (char)c;
        }
    }
    dst[j] = '\0';
}

static const char *find_json_key(const char *json, const char *key) {
    if (!json || !key) return NULL;
    char needle[128];
    snprintf(needle, sizeof(needle), "\"%s\"", key);
    const char *p = json;
    while ((p = strstr(p, needle)) != NULL) {
        const char *q = p + strlen(needle);
        while (*q && isspace((unsigned char)*q)) q++;
        if (*q == ':') {
            q++;
            while (*q && isspace((unsigned char)*q)) q++;
            return q;
        }
        p += strlen(needle);
    }
    return NULL;
}

bool rd_json_get_str(const char *json, const char *key, char *out, size_t out_sz) {
    const char *v = find_json_key(json, key);
    if (!v || *v != '"') return false;
    v++;
    size_t j = 0;
    while (*v && *v != '"' && j + 1 < out_sz) {
        if (*v == '\\' && v[1]) {
            v++;
            if (*v == 'n') out[j++] = '\n';
            else if (*v == 'r') out[j++] = '\r';
            else if (*v == 't') out[j++] = '\t';
            else out[j++] = *v;
            v++;
        } else {
            out[j++] = *v++;
        }
    }
    out[j] = '\0';
    return true;
}

bool rd_json_get_int(const char *json, const char *key, int *out) {
    const char *v = find_json_key(json, key);
    if (!v) return false;
    char *end = NULL;
    long n = strtol(v, &end, 10);
    if (end == v) return false;
    *out = (int)n;
    return true;
}

bool rd_json_get_bool(const char *json, const char *key, bool *out) {
    const char *v = find_json_key(json, key);
    if (!v) return false;
    if (strncmp(v, "true", 4) == 0) { *out = true; return true; }
    if (strncmp(v, "false", 5) == 0) { *out = false; return true; }
    return false;
}

bool rd_json_get_double(const char *json, const char *key, double *out) {
    const char *v = find_json_key(json, key);
    if (!v) return false;
    char *end = NULL;
    double d = strtod(v, &end);
    if (end == v) return false;
    *out = d;
    return true;
}

void rd_set_nodelay(int fd) {
    if (fd < 0) return;
    int one = 1;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
}

const char *rd_quality_name(rd_quality_t q) {
    switch (q) {
        case RD_QUALITY_ULTRAFAST: return "ultrafast";
        case RD_QUALITY_FAST: return "fast";
        case RD_QUALITY_BALANCED: return "balanced";
        case RD_QUALITY_HD: return "hd";
        case RD_QUALITY_LOSSLESS: return "lossless";
        default: return "balanced";
    }
}

bool rd_quality_from_name(const char *s, rd_quality_t *out) {
    if (!s || !out) return false;
    if (strcmp(s, "ultrafast") == 0) { *out = RD_QUALITY_ULTRAFAST; return true; }
    if (strcmp(s, "fast") == 0) { *out = RD_QUALITY_FAST; return true; }
    if (strcmp(s, "balanced") == 0) { *out = RD_QUALITY_BALANCED; return true; }
    if (strcmp(s, "hd") == 0) { *out = RD_QUALITY_HD; return true; }
    if (strcmp(s, "lossless") == 0) { *out = RD_QUALITY_LOSSLESS; return true; }
    return false;
}

/* ---- Thread-safe AppState accessors ---- */
bool rd_is_input_locked(rd_app_t *app) {
    pthread_mutex_lock(&app->lock);
    bool locked = app->cfg.readonly || (app->cfg.park_lock && !app->is_park);
    pthread_mutex_unlock(&app->lock);
    return locked;
}

void rd_get_pin(rd_app_t *app, char *out, size_t out_sz) {
    pthread_mutex_lock(&app->lock);
    snprintf(out, out_sz, "%s", app->cfg.pin);
    pthread_mutex_unlock(&app->lock);
}

bool rd_get_readonly(rd_app_t *app) {
    pthread_mutex_lock(&app->lock);
    bool r = app->cfg.readonly;
    pthread_mutex_unlock(&app->lock);
    return r;
}

bool rd_get_park_lock(rd_app_t *app) {
    pthread_mutex_lock(&app->lock);
    bool r = app->cfg.park_lock;
    pthread_mutex_unlock(&app->lock);
    return r;
}

bool rd_get_is_park(rd_app_t *app, char *gear_out, size_t gear_sz) {
    pthread_mutex_lock(&app->lock);
    bool p = app->is_park;
    if (gear_out && gear_sz) snprintf(gear_out, gear_sz, "%s", app->gear_label);
    pthread_mutex_unlock(&app->lock);
    return p;
}

typedef enum {
    BG_KEEP_AWAKE = 0,
    BG_WAKE_SCREEN = 1,
    BG_SLEEP_SCREEN = 2
} bg_action_t;

static void spawn_bg_job(rd_app_t *app, bg_action_t action, bool dim);
static void refresh_gear_cache_only(rd_app_t *app);

int rd_register_client(rd_app_t *app, const char *kind, const char *ip, int fd) {
    int id = -1;
    bool need_awake = false;
    int64_t now = rd_now_sec();
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (!app->clients[i].active) {
            app->next_client_id++;
            id = app->next_client_id;
            app->clients[i].active = true;
            app->clients[i].id = id;
            snprintf(app->clients[i].kind, sizeof(app->clients[i].kind), "%s", kind);
            snprintf(app->clients[i].ip, sizeof(app->clients[i].ip), "%s", ip ? ip : "");
            app->clients[i].connected_at = now;
            app->clients[i].fd = fd;
            if (app->cfg.keep_awake && app->cfg.keep_awake_port > 0 &&
                (!app->awake_lease_active || (now - app->last_awake_ping_sec) >= RD_KEEP_AWAKE_RENEW_SEC)) {
                need_awake = true;
            }
            break;
        }
    }
    pthread_mutex_unlock(&app->lock);
    if (id >= 0) {
        refresh_gear_cache_only(app);
        rd_write_statusbar(app);
    }
    if (need_awake) {
        spawn_bg_job(app, BG_KEEP_AWAKE, false);
    }
    return id;
}

void rd_unregister_client(rd_app_t *app, int client_id) {
    bool need_sleep = false;
    bool removed = false;
    pthread_mutex_lock(&app->lock);
    int remaining = 0;
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (app->clients[i].active && app->clients[i].id == client_id) {
            app->clients[i].active = false;
            app->clients[i].fd = -1;
            removed = true;
        } else if (app->clients[i].active) {
            remaining++;
        }
    }
    if (remaining == 0) {
        app->awake_lease_active = false;
        if (app->display_keepalive_held) {
            app->display_keepalive_held = false;
            need_sleep = true;
        }
    }
    pthread_mutex_unlock(&app->lock);
    if (removed) {
        rd_write_statusbar(app);
    }
    if (need_sleep) {
        spawn_bg_job(app, BG_SLEEP_SCREEN, false);
    }
}

int rd_count_clients(rd_app_t *app) {
    int n = 0;
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (app->clients[i].active) n++;
    }
    pthread_mutex_unlock(&app->lock);
    return n;
}

static int kick_clients_by_kind(rd_app_t *app, const char *kind_filter) {
    int n = 0;
    /* Call shutdown() while holding app->lock so fd cannot be closed & reused concurrently */
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (!app->clients[i].active || app->clients[i].fd < 0) continue;
        if (kind_filter && strcmp(app->clients[i].kind, kind_filter) != 0) continue;
        shutdown(app->clients[i].fd, SHUT_RDWR);
        n++;
    }
    pthread_mutex_unlock(&app->lock);
    if (app->touch) rd_touch_ensure_up((rd_touch_t *)app->touch);
    return n;
}

int rd_kick_all_clients(rd_app_t *app) {
    return kick_clients_by_kind(app, NULL);
}

int rd_kick_vnc_clients(rd_app_t *app) {
    return kick_clients_by_kind(app, "vnc");
}

bool rd_create_session(rd_app_t *app, char *token_out, size_t out_sz) {
    char tok[33];
    rd_gen_token_hex(tok);
    bool ok = false;
    int64_t now = rd_now_sec();
    pthread_mutex_lock(&app->lock);
    int slot = -1;
    int64_t oldest = now + 1;
    int oldest_idx = 0;
    for (int i = 0; i < RD_MAX_SESSIONS; i++) {
        if (!app->sessions[i].active) { slot = i; break; }
        if (app->sessions[i].created_at < oldest) {
            oldest = app->sessions[i].created_at;
            oldest_idx = i;
        }
    }
    if (slot < 0) slot = oldest_idx; /* evict oldest session */
    app->sessions[slot].active = true;
    app->sessions[slot].created_at = now;
    snprintf(app->sessions[slot].token, sizeof(app->sessions[slot].token), "%s", tok);
    ok = true;
    pthread_mutex_unlock(&app->lock);
    if (ok) snprintf(token_out, out_sz, "%s", tok);
    return ok;
}

bool rd_check_session(rd_app_t *app, const char *token) {
    if (!token || !token[0]) return false;
    bool match = false;
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_SESSIONS; i++) {
        if (app->sessions[i].active && rd_ct_equal(app->sessions[i].token, token)) {
            match = true;
            break;
        }
    }
    pthread_mutex_unlock(&app->lock);
    return match;
}

void rd_remove_session(rd_app_t *app, const char *token) {
    if (!token || !token[0]) return;
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_SESSIONS; i++) {
        if (app->sessions[i].active && rd_ct_equal(app->sessions[i].token, token)) {
            app->sessions[i].active = false;
            app->sessions[i].token[0] = '\0';
        }
    }
    pthread_mutex_unlock(&app->lock);
}

void rd_clear_sessions(rd_app_t *app) {
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_SESSIONS; i++) app->sessions[i].active = false;
    pthread_mutex_unlock(&app->lock);
}

bool rd_auth_is_locked_out(rd_app_t *app, int64_t *retry_after_out) {
    int64_t now = rd_now_sec();
    bool locked = false;
    int64_t rem = 0;
    pthread_mutex_lock(&app->lock);
    if (app->auth_lockout_until_sec > 0) {
        if (now < app->auth_lockout_until_sec) {
            locked = true;
            rem = app->auth_lockout_until_sec - now;
        } else {
            app->auth_lockout_until_sec = 0;
            app->auth_fail_count = 0;
        }
    }
    pthread_mutex_unlock(&app->lock);
    if (retry_after_out) *retry_after_out = rem;
    return locked;
}

bool rd_auth_record_failure(rd_app_t *app) {
    int64_t now = rd_now_sec();
    bool triggered = false;
    pthread_mutex_lock(&app->lock);
    if (app->auth_lockout_until_sec > 0 && now >= app->auth_lockout_until_sec) {
        app->auth_lockout_until_sec = 0;
        app->auth_fail_count = 0;
    }
    app->auth_fail_count++;
    if (app->auth_fail_count >= RD_AUTH_MAX_FAILS) {
        app->auth_lockout_until_sec = now + RD_AUTH_LOCKOUT_SEC;
        triggered = true;
    }
    pthread_mutex_unlock(&app->lock);
    return triggered;
}

void rd_auth_reset_failures(rd_app_t *app) {
    pthread_mutex_lock(&app->lock);
    app->auth_fail_count = 0;
    app->auth_lockout_until_sec = 0;
    pthread_mutex_unlock(&app->lock);
}

void rd_invalidate_and_rotate_pin(rd_app_t *app, char *pin_out, size_t out_sz) {
    char npin[7];
    rd_gen_pin(npin);
    pthread_mutex_lock(&app->lock);
    snprintf(app->cfg.pin, sizeof(app->cfg.pin), "%s", npin);
    for (int i = 0; i < RD_MAX_SESSIONS; i++) app->sessions[i].active = false;
    app->auth_fail_count = 0;
    app->auth_lockout_until_sec = 0;
    pthread_mutex_unlock(&app->lock);
    if (pin_out && out_sz) snprintf(pin_out, out_sz, "%s", npin);
    (void)rd_save_config(app);
    (void)rd_kick_all_clients(app);
}

/* ---- Config persistence ---- */
static void mkdir_p_simple(const char *path) {
    char tmp[320];
    snprintf(tmp, sizeof(tmp), "%s", path);
    for (char *p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            mkdir(tmp, 0755);
            *p = '/';
        }
    }
    mkdir(tmp, 0755);
}

static void load_config(rd_app_t *app) {
    char path[320];
    snprintf(path, sizeof(path), "%s/config.json", app->cfg.state_dir);
    FILE *f = fopen(path, "r");
    if (!f) return;
    char buf[4096];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = '\0';

    char s[128];
    int iv = 0;
    bool bv = false;
    if (rd_json_get_str(buf, "pin", s, sizeof(s)) && strlen(s) >= 4 && strlen(s) < sizeof(app->cfg.pin)) {
        snprintf(app->cfg.pin, sizeof(app->cfg.pin), "%.31s", s);
    }
    if (rd_json_get_int(buf, "web_port", &iv) && iv > 0 && iv < 65536) app->cfg.web_port = iv;
    if (rd_json_get_int(buf, "vnc_port", &iv) && iv > 0 && iv < 65536) app->cfg.vnc_port = iv;
    if (rd_json_get_int(buf, "wait_ms", &iv) && iv >= 5 && iv <= 500) app->cfg.wait_ms = iv;
    if (rd_json_get_str(buf, "quality", s, sizeof(s))) {
        rd_quality_t qp = RD_QUALITY_BALANCED;
        if (rd_quality_from_name(s, &qp)) app->cfg.quality_preset = qp;
    }
    if (rd_json_get_bool(buf, "vnc_enabled", &bv)) app->cfg.vnc_enabled = bv;
    if (rd_json_get_bool(buf, "readonly", &bv)) app->cfg.readonly = bv;
    if (rd_json_get_bool(buf, "park_lock", &bv)) app->cfg.park_lock = bv;
    if (rd_json_get_bool(buf, "keep_awake", &bv)) app->cfg.keep_awake = bv;
}

int rd_save_config(rd_app_t *app) {
    char dir[256], path[320], tmp[336], esc_pin[64];
    pthread_mutex_lock(&g_file_io_lock);
    pthread_mutex_lock(&app->lock);
    snprintf(dir, sizeof(dir), "%s", app->cfg.state_dir);
    rd_json_escape(app->cfg.pin, esc_pin, sizeof(esc_pin));
    int web_port = app->cfg.web_port;
    int vnc_port = app->cfg.vnc_port;
    int wait_ms = app->cfg.wait_ms;
    rd_quality_t qp = app->cfg.quality_preset;
    bool vnc_en = app->cfg.vnc_enabled;
    bool ro = app->cfg.readonly;
    bool pl = app->cfg.park_lock;
    bool ka = app->cfg.keep_awake;
    pthread_mutex_unlock(&app->lock);

    mkdir_p_simple(dir);
    snprintf(path, sizeof(path), "%s/config.json", dir);
    snprintf(tmp, sizeof(tmp), "%s/config.json.tmp.%d", dir, (int)getpid());
    int tfd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (tfd < 0) {
        pthread_mutex_unlock(&g_file_io_lock);
        return -1;
    }
    (void)fchmod(tfd, 0600);
    FILE *f = fdopen(tfd, "w");
    if (!f) {
        close(tfd);
        unlink(tmp);
        pthread_mutex_unlock(&g_file_io_lock);
        return -1;
    }
    fprintf(f,
            "{\n"
            "  \"pin\": \"%s\",\n"
            "  \"web_port\": %d,\n"
            "  \"vnc_port\": %d,\n"
            "  \"wait_ms\": %d,\n"
            "  \"quality\": \"%s\",\n"
            "  \"vnc_enabled\": %s,\n"
            "  \"readonly\": %s,\n"
            "  \"park_lock\": %s,\n"
            "  \"keep_awake\": %s\n"
            "}\n",
            esc_pin, web_port, vnc_port, wait_ms, rd_quality_name(qp),
            vnc_en ? "true" : "false",
            ro ? "true" : "false",
            pl ? "true" : "false",
            ka ? "true" : "false");
    int rc = (fclose(f) == 0 && rename(tmp, path) == 0) ? 0 : -1;
    if (rc != 0) unlink(tmp);
    pthread_mutex_unlock(&g_file_io_lock);
    return rc;
}

/* ---- PlaidBox heartbeat / statusbar / park check ---- */
static void rd_write_heartbeat_ex(rd_app_t *app, bool force, int64_t min_interval_sec) {
    if (!app->cfg.svc_dir[0]) return;
    int64_t now = rd_now_sec();
    pthread_mutex_lock(&g_file_io_lock);
    pthread_mutex_lock(&app->lock);
    if (!force && app->last_heartbeat_sec > 0 && (now - app->last_heartbeat_sec) < min_interval_sec) {
        pthread_mutex_unlock(&app->lock);
        pthread_mutex_unlock(&g_file_io_lock);
        return;
    }
    app->last_heartbeat_sec = now;
    char svc_dir[256];
    snprintf(svc_dir, sizeof(svc_dir), "%s", app->cfg.svc_dir);
    pthread_mutex_unlock(&app->lock);

    mkdir_p_simple(svc_dir);
    char path[320], tmp[336];
    snprintf(path, sizeof(path), "%s/heartbeat.json", svc_dir);
    snprintf(tmp, sizeof(tmp), "%s.tmp", path);
    int tfd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (tfd >= 0) {
        FILE *f = fdopen(tfd, "w");
        if (f) {
            fprintf(f, "{\"app_id\":\"%s\",\"pid\":%d,\"ppid\":%d,\"uid\":%d,\"ts\":%lld}\n",
                    RD_APP_ID, (int)getpid(), (int)getppid(), (int)getuid(), (long long)now);
            if (fclose(f) != 0 || rename(tmp, path) != 0) unlink(tmp);
        } else {
            close(tfd);
            unlink(tmp);
        }
    }
    pthread_mutex_unlock(&g_file_io_lock);
}

void rd_write_heartbeat(rd_app_t *app) {
    rd_write_heartbeat_ex(app, true, 0);
}

static void rd_write_statusbar_ex(rd_app_t *app, bool force, int64_t max_age_sec) {
    if (!app->cfg.statusbar_file[0]) return;
    int ncli = 0;
    char detail[64], subtitle[192], esc_gear[64], gear[64], sb_file[256];
    int64_t now = rd_now_sec();

    pthread_mutex_lock(&g_file_io_lock);
    pthread_mutex_lock(&app->lock);
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (app->clients[i].active) ncli++;
    }
    bool is_park = app->is_park;
    snprintf(gear, sizeof(gear), "%s", app->gear_label);
    bool locked = app->cfg.readonly || (app->cfg.park_lock && !is_park);
    int wp = app->cfg.web_port;
    int vp = app->cfg.vnc_port;
    bool ven = app->cfg.vnc_enabled;
    bool awake_act = app->awake_lease_active;
    bool scr_on = app->screen_on;
    snprintf(sb_file, sizeof(sb_file), "%s", app->cfg.statusbar_file);

    rd_json_escape(gear, esc_gear, sizeof(esc_gear));
    if (ncli > 0) {
        snprintf(detail, sizeof(detail), "%d人连接%s", ncli, locked ? "·只读" : "");
    } else {
        snprintf(detail, sizeof(detail), "待命 :%d", wp);
    }
    snprintf(subtitle, sizeof(subtitle), "网页 :%d · VNC %s · %s · %s · %s",
             wp, ven ? (vp > 0 ? "开" : "关") : "关",
             is_park ? "P档" : esc_gear,
             locked ? "只读" : "交互",
             awake_act ? "保活中" : (scr_on ? "亮屏" : "息屏"));
    const char *dot = ncli > 0 ? "blue" : "green";

    char sig[512];
    snprintf(sig, sizeof(sig), "%s|%s|%s", detail, subtitle, dot);
    if (!force && app->last_statusbar_sec > 0 &&
        strcmp(sig, app->last_statusbar_sig) == 0 &&
        (now - app->last_statusbar_sec) < max_age_sec) {
        pthread_mutex_unlock(&app->lock);
        pthread_mutex_unlock(&g_file_io_lock);
        return;
    }
    snprintf(app->last_statusbar_sig, sizeof(app->last_statusbar_sig), "%s", sig);
    app->last_statusbar_sec = now;
    pthread_mutex_unlock(&app->lock);

    char dir[256];
    snprintf(dir, sizeof(dir), "%s", sb_file);
    char *sl = strrchr(dir, '/');
    if (sl) { *sl = '\0'; mkdir_p_simple(dir); }

    char tmp[336];
    snprintf(tmp, sizeof(tmp), "%s.tmp", sb_file);
    int tfd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (tfd >= 0) {
        FILE *f = fdopen(tfd, "w");
        if (f) {
            fprintf(f,
                    "{\n"
                    "  \"app_id\": \"%s\",\n"
                    "  \"label\": \"远程\",\n"
                    "  \"detail\": \"%s\",\n"
                    "  \"title\": \"特斯拉远程桌面\",\n"
                    "  \"subtitle\": \"%s\",\n"
                    "  \"dot\": \"%s\",\n"
                    "  \"online\": true,\n"
                    "  \"theme\": \"auto\",\n"
                    "  \"display_mode\": \"full\",\n"
                    "  \"radius\": 16,\n"
                    "  \"show_dot\": true,\n"
                    "  \"anchor\": \"auto_left\",\n"
                    "  \"updated_at\": %lld\n"
                    "}\n",
                    RD_APP_ID, detail, subtitle, dot,
                    (long long)now);
            if (fclose(f) != 0 || rename(tmp, sb_file) != 0) unlink(tmp);
        } else {
            close(tfd);
            unlink(tmp);
        }
    }
    pthread_mutex_unlock(&g_file_io_lock);
}

void rd_write_statusbar(rd_app_t *app) {
    rd_write_statusbar_ex(app, true, 0);
}

static bool read_gear_cache(bool *is_park_out, char *label_out, size_t label_sz) {
    const char *path = getenv("PLAIDBOX_GEAR_CACHE");
    if (!path || !path[0]) path = "/run/appstore/gear.cache";

    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;

    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        return false;
    }
    int64_t age = rd_now_sec() - (int64_t)st.st_mtime;
    if (age > 30 || age < -30) {
        close(fd);
        return false;
    }

    char buf[64];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return false;
    buf[n] = '\0';

    char *s = buf;
    while (*s && isspace((unsigned char)*s)) s++;
    char *nl = strpbrk(s, "\r\n");
    if (nl) *nl = '\0';
    size_t len = strlen(s);
    while (len > 0 && isspace((unsigned char)s[len - 1])) s[--len] = '\0';
    if (len == 0) return false;

    bool is_p = (strcasecmp(s, "P") == 0 || strcasecmp(s, "PARK") == 0);
    *is_park_out = is_p;
    if (label_out && label_sz > 0) {
        if (is_p) snprintf(label_out, label_sz, "PARK (P)");
        else snprintf(label_out, label_sz, "%s", s);
    }
    return true;
}

static void apply_park_state(rd_app_t *app, bool is_p, const char *label) {
    bool prev_locked = false;
    bool now_locked = false;
    bool state_changed = false;
    bool scr_on = false;
    int ncli = 0;
    char new_label[64];

    pthread_mutex_lock(&app->lock);
    prev_locked = app->cfg.readonly || (app->cfg.park_lock && !app->is_park);
    bool prev_park = app->is_park;
    char prev_label[64];
    snprintf(prev_label, sizeof(prev_label), "%s", app->gear_label);

    app->is_park = is_p;
    if (label && label[0]) snprintf(app->gear_label, sizeof(app->gear_label), "%s", label);
    else snprintf(app->gear_label, sizeof(app->gear_label), "%s", is_p ? "PARK (P)" : "NOT_PARK");
    snprintf(new_label, sizeof(new_label), "%s", app->gear_label);

    now_locked = app->cfg.readonly || (app->cfg.park_lock && !app->is_park);
    state_changed = (prev_park != is_p) || (strcmp(prev_label, app->gear_label) != 0);
    scr_on = app->screen_on;
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (app->clients[i].active) ncli++;
    }
    pthread_mutex_unlock(&app->lock);

    if (prev_locked != now_locked) {
        rd_log("[park] 档位锁变化 -> %s (%s)", now_locked ? "只读锁定" : "允许交互", new_label);
        if (now_locked && app->touch) rd_touch_ensure_up((rd_touch_t *)app->touch);
        if (app->web) rd_web_broadcast_status((rd_web_server_t *)app->web);
        rd_write_statusbar(app);
    } else if (state_changed) {
        if (app->web && ncli > 0) rd_web_broadcast_status((rd_web_server_t *)app->web);
        if (ncli > 0 || scr_on) rd_write_statusbar(app);
    }
}

static void refresh_gear_cache_only(rd_app_t *app) {
    bool is_p = true;
    char label[64] = "";
    if (read_gear_cache(&is_p, label, sizeof(label))) {
        apply_park_state(app, is_p, label);
    }
}

static void check_park_status(rd_app_t *app) {
    bool is_p = true;
    char label[64] = "";
    /* 1. Zero-fork fast path via fresh /run/appstore/gear.cache */
    if (read_gear_cache(&is_p, label, sizeof(label))) {
        apply_park_state(app, is_p, label);
        return;
    }

    /* 2. Never fork when 0 clients are connected or in external-vnc test mode */
    if (rd_count_clients(app) <= 0) {
        return;
    }
    if (app->cfg.external_vnc_port > 0 || !app->cfg.check_park_bin[0]) {
        return;
    }
    if (access(app->cfg.check_park_bin, R_OK) != 0) {
        return;
    }

    char cmd[384];
    snprintf(cmd, sizeof(cmd), "/bin/bash %s check-park 2>&1", app->cfg.check_park_bin);
    FILE *fp = popen(cmd, "r");
    if (!fp) return;
    char line[128] = "";
    char last[128] = "";
    while (fgets(line, sizeof(line), fp)) {
        size_t l = strlen(line);
        while (l > 0 && (line[l - 1] == '\n' || line[l - 1] == '\r')) line[--l] = '\0';
        if (l > 0) snprintf(last, sizeof(last), "%s", line);
    }
    int st = pclose(fp);
    is_p = (WIFEXITED(st) && WEXITSTATUS(st) == 0);
    apply_park_state(app, is_p, last);
}

static bool read_int_file(const char *path, int *out) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    char buf[64];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return false;
    buf[n] = '\0';
    char *s = buf;
    while (*s && isspace((unsigned char)*s)) s++;
    char *end = NULL;
    long v = strtol(s, &end, 10);
    if (end == s) return false;
    *out = (int)v;
    return true;
}

static bool is_runsvdir_sleeping(void) {
    const char *rdir = getenv("PLAIDBOX_RUNSVDIR_DIR");
    if (!rdir || !rdir[0]) rdir = "/run/runit/runsvdir";
    char cur_path[320];
    snprintf(cur_path, sizeof(cur_path), "%s/current", rdir);

    char target[512];
    ssize_t n = readlink(cur_path, target, sizeof(target) - 1);
    if (n <= 0) return false;
    target[n] = '\0';
    while (n > 1 && target[n - 1] == '/') target[--n] = '\0';

    const char *base = strrchr(target, '/');
    base = base ? base + 1 : target;
    return (strcmp(base, "loadshed") == 0 ||
            strcmp(base, "lowpower") == 0 ||
            strcmp(base, "sentry") == 0);
}

static void cap_log_file(const char *path, off_t max_bytes) {
    if (!path || !path[0]) return;
    struct stat st;
    if (stat(path, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > max_bytes) {
        (void)truncate(path, 0);
    }
}

static void maintain_logs(rd_app_t *app) {
    char svc_dir[256];
    pthread_mutex_lock(&app->lock);
    snprintf(svc_dir, sizeof(svc_dir), "%s", app->cfg.svc_dir);
    pthread_mutex_unlock(&app->lock);
    if (!svc_dir[0]) return;

    char p1[320], p2[320];
    snprintf(p1, sizeof(p1), "%s/remotedesk.log", svc_dir);
    snprintf(p2, sizeof(p2), "%s/x11vnc.log", svc_dir);
    cap_log_file(p1, (off_t)RD_LOG_MAX_BYTES);
    cap_log_file(p2, (off_t)RD_LOG_MAX_BYTES);
}

/* ---- Keep-awake lease (localhost:4035) & Display backlight/wake ---- */
static bool read_backlight_state(rd_app_t *app, bool notify_ws) {
    char explicit_path[256];
    bool explicit_set = false;
    pthread_mutex_lock(&app->lock);
    snprintf(explicit_path, sizeof(explicit_path), "%s", app->cfg.backlight_file);
    explicit_set = app->cfg.backlight_file_explicit;
    pthread_mutex_unlock(&app->lock);

    bool in_loadshed = is_runsvdir_sleeping();
    bool new_on = true;
    int new_val = -1;

    if (in_loadshed) {
        new_on = false;
        new_val = 0;
    } else {
        bool read_ok = false;
        if (explicit_set && explicit_path[0]) {
            int v = 0;
            if (read_int_file(explicit_path, &v)) {
                new_val = v;
                new_on = (v > 0);
                read_ok = true;
            }
        }
        if (!read_ok) {
            const char *bdir = getenv("PLAIDBOX_BACKLIGHT_DIR");
            if (!bdir || !bdir[0]) bdir = "/sys/class/backlight";
            DIR *dir = opendir(bdir);
            if (dir) {
                int found = 0;
                bool any_on = false;
                int best_val = -1;
                struct dirent *ent;
                while ((ent = readdir(dir)) != NULL) {
                    if (ent->d_name[0] == '.' &&
                        (ent->d_name[1] == '\0' || (ent->d_name[1] == '.' && ent->d_name[2] == '\0'))) {
                        continue;
                    }
                    char epath[512];
                    int en = snprintf(epath, sizeof(epath), "%s/%s", bdir, ent->d_name);
                    if (en <= 0 || (size_t)en >= sizeof(epath)) continue;
                    struct stat st;
                    if (stat(epath, &st) != 0 || !S_ISDIR(st.st_mode)) continue;

                    char fpath[544];
                    int pwr = 0, bri = 0;
                    snprintf(fpath, sizeof(fpath), "%s/bl_power", epath);
                    bool has_pwr = read_int_file(fpath, &pwr);

                    snprintf(fpath, sizeof(fpath), "%s/actual_brightness", epath);
                    bool has_bri = read_int_file(fpath, &bri);
                    if (!has_bri) {
                        snprintf(fpath, sizeof(fpath), "%s/brightness", epath);
                        has_bri = read_int_file(fpath, &bri);
                    }
                    if (!has_pwr && !has_bri) continue;

                    found++;
                    bool pwr_on = !has_pwr || (pwr == 0);
                    bool bri_on = !has_bri || (bri > 0);
                    if (pwr_on && bri_on) any_on = true;
                    int eff_bri = has_bri ? (pwr_on ? bri : 0) : (pwr_on ? 1 : 0);
                    if (eff_bri > best_val) best_val = eff_bri;
                }
                closedir(dir);
                if (found > 0) {
                    new_on = any_on;
                    new_val = best_val;
                } else {
                    new_on = true; /* fail-open when no readable backlight node exists */
                    new_val = -1;
                }
            }
        }
    }

    bool changed = false;
    bool woke_up = false;
    int ncli = 0;
    pthread_mutex_lock(&app->lock);
    bool prev_on = app->screen_on;
    bool effective_on = in_loadshed ? false : (new_on || app->display_keepalive_held);
    if (app->screen_on != effective_on || app->backlight_val != new_val) {
        changed = (app->screen_on != effective_on);
        woke_up = (!prev_on && effective_on);
        app->screen_on = effective_on;
        app->backlight_val = new_val;
    }
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (app->clients[i].active) ncli++;
    }
    pthread_mutex_unlock(&app->lock);
    if (notify_ws && changed && ncli > 0 && app->web) {
        rd_web_broadcast_status((rd_web_server_t *)app->web);
    }
    return woke_up;
}

bool rd_send_keep_awake(rd_app_t *app, const char *reason) {
    int port = 0;
    pthread_mutex_lock(&app->lock);
    port = app->cfg.keep_awake_port;
    pthread_mutex_unlock(&app->lock);
    if (port <= 0) return false;

    int fd = rd_tcp_connect("127.0.0.1", port, 2000);
    if (fd < 0) return false;

    struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

    const char *rsn = (reason && reason[0]) ? reason : "plaidbox-remotedesk";
    char req[256];
    int n = snprintf(req, sizeof(req),
                     "GET /permissive_do_not_sleep?minutes=%d&reason=%s HTTP/1.1\r\n"
                     "Host: localhost\r\n"
                     "Connection: close\r\n\r\n",
                     RD_KEEP_AWAKE_LEASE_MIN, rsn);
    bool ok = false;
    if (n > 0 && rd_send_all(fd, req, (size_t)n) == 0) {
        char resp[128] = "";
        ssize_t r = recv(fd, resp, sizeof(resp) - 1, 0);
        if (r > 0) {
            resp[r] = '\0';
            if (strncmp(resp, "HTTP/1.1 2", 10) == 0 || strncmp(resp, "HTTP/1.0 2", 10) == 0) {
                ok = true;
            }
        }
    }
    close(fd);

    if (ok) {
        pthread_mutex_lock(&app->lock);
        app->last_awake_ping_sec = rd_now_sec();
        int cnt = 0;
        for (int i = 0; i < RD_MAX_CLIENTS; i++) {
            if (app->clients[i].active) cnt++;
        }
        if (cnt > 0 || (reason && strstr(reason, "wake") != NULL)) {
            app->awake_lease_active = (cnt > 0);
        }
        pthread_mutex_unlock(&app->lock);
        rd_log("[awake] 已续租 %d 分钟防休眠 (%s)", RD_KEEP_AWAKE_LEASE_MIN, rsn);
        if (app->web) rd_web_broadcast_status((rd_web_server_t *)app->web);
    }
    return ok;
}

static int run_cmd_timeout(char *const argv[], int timeout_ms) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            dup2(devnull, STDOUT_FILENO);
            dup2(devnull, STDERR_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        execv(argv[0], argv);
        _exit(127);
    }
    int elapsed = 0;
    while (elapsed < timeout_ms) {
        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? 0 : -1;
        if (r < 0) return -1;
        usleep(50000);
        elapsed += 50;
    }
    kill(pid, SIGKILL);
    (void)waitpid(pid, NULL, 0);
    return -1;
}

bool rd_trigger_wake_screen(rd_app_t *app, bool dim) {
    char wake_cmd[256];
    int ka_port = 0;
    pthread_mutex_lock(&app->lock);
    snprintf(wake_cmd, sizeof(wake_cmd), "%s", app->cfg.wake_cmd);
    ka_port = app->cfg.keep_awake_port;
    pthread_mutex_unlock(&app->lock);

    bool ok = false;
    if (ka_port > 0) {
        (void)rd_send_keep_awake(app, "plaidbox-remotedesk-wake");
    }

    if (wake_cmd[0]) {
        char *argv[] = { wake_cmd, dim ? "dim" : "normal", NULL };
        ok = (run_cmd_timeout(argv, 3000) == 0);
        if (ok) {
            pthread_mutex_lock(&app->lock);
            app->display_keepalive_held = true;
            pthread_mutex_unlock(&app->lock);
        }
        rd_log("[wake] 执行自定义唤醒命令 %s %s -> %s", wake_cmd, argv[1], ok ? "ok" : "fail");
    } else {
        bool sdv_ok = false;
        bool dbus_ok = false;
        if (access("/usr/local/bin/sdv", X_OK) == 0) {
            char *argv_ka[] = { "/usr/local/bin/sdv", "GUI_enableDisplayKeepAlive", "true", NULL };
            char *argv_fs1[] = { "/usr/local/bin/sdv", "GUI_fullScreenAppMode", "true", NULL };
            char *argv_fs0[] = { "/usr/local/bin/sdv", "GUI_fullScreenAppMode", "false", NULL };
            int r_ka = run_cmd_timeout(argv_ka, 3000);
            int r_fs1 = run_cmd_timeout(argv_fs1, 3000);
            usleep(400000);
            int r_fs0 = run_cmd_timeout(argv_fs0, 3000);
            if (r_ka == 0 || r_fs1 == 0) {
                sdv_ok = true;
                pthread_mutex_lock(&app->lock);
                app->display_keepalive_held = true;
                pthread_mutex_unlock(&app->lock);
            }
            rd_log("[wake] sdv 唤醒 keepalive=%d fs_on=%d fs_off=%d", r_ka, r_fs1, r_fs0);
        }
        if (access("/usr/bin/dbus-send", X_OK) == 0) {
            char *argv_res[] = {
                "/usr/bin/dbus-send", "--system",
                "--dest=com.tesla.DisplayManager", "--type=method_call",
                "--reply-timeout=1500", "/CenterDisplay",
                "com.tesla.DisplayManager.Resume", NULL
            };
            char *argv_pwr[] = {
                "/usr/bin/dbus-send", "--system",
                "--dest=com.tesla.DisplayManager", "--type=method_call",
                "--reply-timeout=1500", "/CenterDisplay",
                "com.tesla.DisplayManager.SetPower", "boolean:true", NULL
            };
            int r1 = run_cmd_timeout(argv_res, 2500);
            int r2 = run_cmd_timeout(argv_pwr, 2500);
            dbus_ok = (r1 == 0 || r2 == 0);
            rd_log("[wake] dbus 面板唤醒 resume=%d power=%d", r1, r2);
        }
        if (dim) {
            usleep(600000);
            int r_bl = -1, r_ctl = -1;
            if (access("/usr/bin/dbus-send", X_OK) == 0) {
                char *argv_bl[] = {
                    "/usr/bin/dbus-send", "--system",
                    "--dest=com.tesla.DisplayManager", "--type=method_call",
                    "--reply-timeout=1500", "/CenterDisplay",
                    "com.tesla.DisplayManager.BacklightControl", "double:0.1", NULL
                };
                r_bl = run_cmd_timeout(argv_bl, 2500);
            }
            if (access("/usr/sbin/backlight-ctl", X_OK) == 0) {
                char *argv_ctl[] = {
                    "/usr/sbin/backlight-ctl", "-d", "1-003c", "-b", "0.1", NULL
                };
                r_ctl = run_cmd_timeout(argv_ctl, 2500);
            }
            rd_log("[wake] 暗屏背光设置 dbus_bl=%d backlight_ctl=%d", r_bl, r_ctl);
        }
        ok = sdv_ok || dbus_ok;
    }

    if (!rd_is_input_locked(app) && app->touch) {
        rd_touch_t *touch = (rd_touch_t *)app->touch;
        if (rd_touch_down(touch, 2, 2) == 0) {
            usleep(40000);
            (void)rd_touch_up(touch);
        }
    }

    (void)read_backlight_state(app, false);
    if (app->rfb) rd_rfb_client_request_full((rd_rfb_client_t *)app->rfb);
    if (app->web) rd_web_broadcast_status((rd_web_server_t *)app->web);
    rd_write_statusbar(app);
    return ok;
}

bool rd_trigger_sleep_screen(rd_app_t *app) {
    char wake_cmd[256];
    pthread_mutex_lock(&app->lock);
    snprintf(wake_cmd, sizeof(wake_cmd), "%s", app->cfg.wake_cmd);
    app->display_keepalive_held = false;
    pthread_mutex_unlock(&app->lock);

    bool ok = false;
    if (wake_cmd[0]) {
        char *argv[] = { wake_cmd, "sleep", NULL };
        ok = (run_cmd_timeout(argv, 3000) == 0);
        rd_log("[wake] 执行自定义息屏命令 %s sleep -> %s", wake_cmd, ok ? "ok" : "fail");
    } else if (access("/usr/local/bin/sdv", X_OK) == 0) {
        char *argv_fs0[] = { "/usr/local/bin/sdv", "GUI_fullScreenAppMode", "false", NULL };
        char *argv_ka0[] = { "/usr/local/bin/sdv", "GUI_enableDisplayKeepAlive", "false", NULL };
        int r_fs0 = run_cmd_timeout(argv_fs0, 3000);
        int r_ka0 = run_cmd_timeout(argv_ka0, 3000);
        ok = (r_ka0 == 0);
        rd_log("[wake] 已释放亮屏保持 (GUI_fullScreenAppMode=false:%d GUI_enableDisplayKeepAlive=false:%d)", r_fs0, r_ka0);
    } else {
        rd_log("[wake] 已释放亮屏保持 (GUI_enableDisplayKeepAlive=false)");
    }

    (void)read_backlight_state(app, false);
    if (app->web) rd_web_broadcast_status((rd_web_server_t *)app->web);
    rd_write_statusbar(app);
    return ok;
}

typedef struct {
    rd_app_t *app;
    bg_action_t action;
    bool dim;
} bg_job_arg_t;

static void *bg_job_thread(void *arg) {
    bg_job_arg_t *ja = (bg_job_arg_t *)arg;
    if (ja->action == BG_WAKE_SCREEN) {
        (void)rd_trigger_wake_screen(ja->app, ja->dim);
    } else if (ja->action == BG_SLEEP_SCREEN) {
        (void)rd_trigger_sleep_screen(ja->app);
    } else {
        (void)rd_send_keep_awake(ja->app, "plaidbox-remotedesk");
        rd_write_statusbar(ja->app);
    }
    pthread_mutex_lock(&ja->app->lock);
    if (ja->app->bg_jobs > 0) ja->app->bg_jobs--;
    pthread_mutex_unlock(&ja->app->lock);
    free(ja);
    return NULL;
}

static void spawn_bg_job(rd_app_t *app, bg_action_t action, bool dim) {
    pthread_mutex_lock(&app->lock);
    if (app->bg_jobs >= 4) {
        pthread_mutex_unlock(&app->lock);
        return;
    }
    app->bg_jobs++;
    pthread_mutex_unlock(&app->lock);

    bg_job_arg_t *ja = (bg_job_arg_t *)malloc(sizeof(*ja));
    if (!ja) {
        pthread_mutex_lock(&app->lock);
        if (app->bg_jobs > 0) app->bg_jobs--;
        pthread_mutex_unlock(&app->lock);
        return;
    }
    ja->app = app;
    ja->action = action;
    ja->dim = dim;
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    (void)pthread_attr_setstacksize(&attr, RD_THREAD_STACK_SIZE);
    if (pthread_create(&th, &attr, bg_job_thread, ja) != 0) {
        pthread_mutex_lock(&app->lock);
        if (app->bg_jobs > 0) app->bg_jobs--;
        pthread_mutex_unlock(&app->lock);
        free(ja);
    }
    pthread_attr_destroy(&attr);
}

void rd_trigger_wake_async(rd_app_t *app, bool dim) {
    spawn_bg_job(app, BG_WAKE_SCREEN, dim);
}

void rd_trigger_sleep_async(rd_app_t *app) {
    spawn_bg_job(app, BG_SLEEP_SCREEN, false);
}

/* ---- Local control API (127.0.0.1:49560, protected by bridge_token) ---- */
static void load_bridge_token(rd_app_t *app) {
    if (app->cfg.bridge_token[0]) return;
    const char *env = getenv("RD_BRIDGE_TOKEN");
    if (env && env[0]) {
        snprintf(app->cfg.bridge_token, sizeof(app->cfg.bridge_token), "%s", env);
        return;
    }
    /* Read bridge_token from PlaidBox installed.json if available */
    FILE *f = fopen("/opt/games/usr/appstore/state/installed.json", "r");
    if (!f) return;
    char *buf = (char *)calloc(1, 262144);
    if (!buf) { fclose(f); return; }
    size_t n = fread(buf, 1, 262143, f);
    fclose(f);
    buf[n] = '\0';
    const char *sec = strstr(buf, "\"" RD_APP_ID "\"");
    if (sec) {
        char tok[128] = "";
        if (rd_json_get_str(sec, "bridge_token", tok, sizeof(tok))) {
            snprintf(app->cfg.bridge_token, sizeof(app->cfg.bridge_token), "%s", tok);
        }
    }
    free(buf);
}

static void ctrl_send_json(int fd, const char *status, const char *json) {
    char hdr[512];
    size_t blen = strlen(json);
    int n = snprintf(hdr, sizeof(hdr),
                     "HTTP/1.1 %s\r\n"
                     "Content-Type: application/json; charset=utf-8\r\n"
                     "Content-Length: %zu\r\n"
                     "Access-Control-Allow-Origin: *\r\n"
                     "Access-Control-Allow-Headers: Content-Type, X-Auth-Token\r\n"
                     "Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n"
                     "Cache-Control: no-store\r\n"
                     "Connection: close\r\n\r\n",
                     status, blen);
    if (n > 0) (void)rd_send_all(fd, hdr, (size_t)n);
    (void)rd_send_all(fd, json, blen);
}

static bool ctrl_check_token(rd_app_t *app, const char *hdrs) {
    if (!app->cfg.bridge_token[0]) return true; /* Standalone dev mode without token */
    char got[256] = "";
    const char *p = hdrs;
    while (*p) {
        const char *eol = strstr(p, "\r\n");
        size_t llen = eol ? (size_t)(eol - p) : strlen(p);
        if (llen == 0) break; /* Stop at blank line separating HTTP headers and body */
        if (llen > 13 && strncasecmp(p, "X-Auth-Token:", 13) == 0) {
            const char *v = p + 13;
            while (*v == ' ' || *v == '\t') v++;
            size_t vl = (size_t)((p + llen) - v);
            if (vl >= sizeof(got)) vl = sizeof(got) - 1;
            memcpy(got, v, vl);
            got[vl] = '\0';
            break;
        }
        if (!eol) break;
        p = eol + 2;
    }
    return rd_ct_equal(got, app->cfg.bridge_token);
}

static void build_ctrl_status_json(rd_app_t *app, char *out, size_t out_sz) {
    int xpid = 0;
    bool xrun = app->x11vnc ? rd_x11vnc_is_running((rd_x11vnc_mgr_t *)app->x11vnc, &xpid) : false;
    int tx = 0, ty = 0;
    if (app->touch) rd_touch_get_range((rd_touch_t *)app->touch, &tx, &ty);

    char clients_json[2048];
    size_t cj = 0;
    clients_json[cj++] = '[';
    pthread_mutex_lock(&app->lock);
    char esc_pin[64], esc_gear[128];
    rd_json_escape(app->cfg.pin, esc_pin, sizeof(esc_pin));
    rd_json_escape(app->gear_label, esc_gear, sizeof(esc_gear));
    int wp = app->cfg.web_port;
    int vp = app->cfg.vnc_port;
    int wm = app->cfg.wait_ms;
    rd_quality_t qp = app->cfg.quality_preset;
    bool ven = app->cfg.vnc_enabled;
    bool ro = app->cfg.readonly;
    bool pl = app->cfg.park_lock;
    bool ka = app->cfg.keep_awake;
    bool ka_act = app->awake_lease_active;
    bool scr_on = app->screen_on;
    bool disp_held = app->display_keepalive_held;
    bool vnc_bound = app->vnc_bound;
    int bl_val = app->backlight_val;
    bool is_p = app->is_park;
    int fw = app->fb_w;
    int fh = app->fb_h;
    int cnt = 0;
    for (int i = 0; i < RD_MAX_CLIENTS; i++) {
        if (!app->clients[i].active) continue;
        char eip[128];
        rd_json_escape(app->clients[i].ip, eip, sizeof(eip));
        int w = snprintf(clients_json + cj, sizeof(clients_json) - cj - 2,
                         "%s{\"id\":%d,\"kind\":\"%s\",\"ip\":\"%s\",\"connected_at\":%lld}",
                         cnt > 0 ? "," : "",
                         app->clients[i].id, app->clients[i].kind, eip,
                         (long long)app->clients[i].connected_at);
        if (w > 0 && cj + (size_t)w < sizeof(clients_json) - 2) {
            cj += (size_t)w;
            cnt++;
        }
    }
    pthread_mutex_unlock(&app->lock);
    clients_json[cj++] = ']';
    clients_json[cj] = '\0';

    snprintf(out, out_sz,
             "{\"ok\":true,\"version\":\"%s\",\"pin\":\"%s\","
             "\"web_port\":%d,\"vnc_port\":%d,\"vnc_enabled\":%s,\"vnc_bound\":%s,\"wait_ms\":%d,\"quality\":\"%s\","
             "\"readonly\":%s,\"park_lock\":%s,\"is_park\":%s,\"gear\":\"%s\","
             "\"keep_awake\":%s,\"awake_lease_active\":%s,"
             "\"screen_on\":%s,\"display_keepalive_held\":%s,\"backlight\":%d,"
             "\"input_locked\":%s,\"fb_w\":%d,\"fb_h\":%d,"
             "\"touch_max_x\":%d,\"touch_max_y\":%d,"
             "\"x11vnc_running\":%s,\"x11vnc_pid\":%d,"
             "\"client_count\":%d,\"clients\":%s}",
             RD_VERSION, esc_pin, wp, vp,
             ven ? "true" : "false", vnc_bound ? "true" : "false", wm, rd_quality_name(qp),
             ro ? "true" : "false", pl ? "true" : "false",
             is_p ? "true" : "false", esc_gear,
             ka ? "true" : "false", ka_act ? "true" : "false",
             scr_on ? "true" : "false", disp_held ? "true" : "false", bl_val,
             (ro || (pl && !is_p)) ? "true" : "false",
             fw, fh, tx, ty,
             xrun ? "true" : "false", xpid,
             cnt, clients_json);
}

static void handle_ctrl_conn(rd_app_t *app, int fd) {
    char req[8192];
    size_t got = 0;
    char *hdr_end = NULL;
    while (got < sizeof(req) - 1) {
        ssize_t n = recv(fd, req + got, sizeof(req) - 1 - got, 0);
        if (n <= 0) break;
        got += (size_t)n;
        req[got] = '\0';
        hdr_end = strstr(req, "\r\n\r\n");
        if (hdr_end) break;
    }
    if (!hdr_end) return;
    char *line_end = strstr(req, "\r\n");
    if (!line_end) return;
    *line_end = '\0';

    char method[16], path[256];
    if (sscanf(req, "%15s %255s", method, path) != 2) return;
    if (strcmp(method, "OPTIONS") == 0) {
        ctrl_send_json(fd, "204 No Content", "");
        return;
    }
    const char *hdrs = line_end + 2;
    if (!ctrl_check_token(app, hdrs)) {
        ctrl_send_json(fd, "401 Unauthorized", "{\"ok\":false,\"message\":\"unauthorized\"}");
        return;
    }

    size_t hdr_bytes = (size_t)(hdr_end - req) + 4;
    size_t have = got - hdr_bytes;
    char body[4096];
    memset(body, 0, sizeof(body));
    size_t cl = 0;
    for (const char *p = hdrs; *p && p < hdr_end; ) {
        const char *eol = strstr(p, "\r\n");
        size_t llen = eol ? (size_t)(eol - p) : strlen(p);
        if (llen == 0) break;
        if (llen > 15 && strncasecmp(p, "Content-Length:", 15) == 0) {
            const char *v = p + 15;
            while (v < p + llen && (*v == ' ' || *v == '\t')) v++;
            char *endp = NULL;
            long t = strtol(v, &endp, 10);
            if (endp != v && t > 0 && (size_t)t < sizeof(body)) cl = (size_t)t;
            break;
        }
        if (!eol) break;
        p = eol + 2;
    }
    size_t cp = have > cl ? cl : have;
    if (cp > 0) memcpy(body, hdr_end + 4, cp);
    if (cp < cl) (void)rd_recv_all(fd, body + cp, cl - cp);

    if (strcmp(method, "GET") == 0 && strcmp(path, "/api/ctrl/status") == 0) {
        char out[4096];
        build_ctrl_status_json(app, out, sizeof(out));
        ctrl_send_json(fd, "200 OK", out);
        return;
    }
    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/ctrl/config") == 0) {
        bool changed = false;
        bool kick = false;
        bool q_changed = false;
        rd_quality_t new_q = RD_QUALITY_BALANCED;
        bool bv = false;
        int iv = 0;
        char sv[64] = "";

        bool prev_vnc_en = false;
        bool new_vnc_en = false;
        bool was_vnc_bound = false;
        int vnc_port = 0;

        pthread_mutex_lock(&app->lock);
        prev_vnc_en = app->cfg.vnc_enabled;
        was_vnc_bound = app->vnc_bound;
        vnc_port = app->cfg.vnc_port;
        if (rd_json_get_str(body, "pin", sv, sizeof(sv)) && strlen(sv) >= 4 && strlen(sv) <= 16) {
            if (strcmp(app->cfg.pin, sv) != 0) {
                snprintf(app->cfg.pin, sizeof(app->cfg.pin), "%s", sv);
                for (int i = 0; i < RD_MAX_SESSIONS; i++) app->sessions[i].active = false;
                app->auth_fail_count = 0;
                app->auth_lockout_until_sec = 0;
                changed = true;
                kick = true;
            }
        }
        if (rd_json_get_bool(body, "readonly", &bv)) { app->cfg.readonly = bv; changed = true; }
        if (rd_json_get_bool(body, "park_lock", &bv)) { app->cfg.park_lock = bv; changed = true; }
        if (rd_json_get_bool(body, "vnc_enabled", &bv)) { app->cfg.vnc_enabled = bv; changed = true; }
        if (rd_json_get_bool(body, "keep_awake", &bv)) {
            app->cfg.keep_awake = bv;
            if (!bv) app->awake_lease_active = false;
            changed = true;
        }
        if (rd_json_get_int(body, "wait_ms", &iv) && iv >= 5 && iv <= 500) {
            app->cfg.wait_ms = iv;
            changed = true;
        }
        if (rd_json_get_str(body, "quality", sv, sizeof(sv)) && rd_quality_from_name(sv, &new_q)) {
            app->cfg.quality_preset = new_q;
            q_changed = true;
            changed = true;
        }
        new_vnc_en = app->cfg.vnc_enabled;
        pthread_mutex_unlock(&app->lock);

        if (app->vnc) {
            rd_vnc_proxy_t *vnc = (rd_vnc_proxy_t *)app->vnc;
            if (!prev_vnc_en && new_vnc_en && vnc_port > 0) {
                bool bound = (rd_vnc_proxy_start(vnc, app, vnc_port) == 0);
                pthread_mutex_lock(&app->lock);
                app->vnc_bound = bound;
                pthread_mutex_unlock(&app->lock);
            } else if (prev_vnc_en && !new_vnc_en) {
                (void)rd_kick_vnc_clients(app);
                rd_vnc_proxy_stop(vnc);
                pthread_mutex_lock(&app->lock);
                app->vnc_bound = false;
                pthread_mutex_unlock(&app->lock);
            } else if (new_vnc_en && !was_vnc_bound && vnc_port > 0) {
                bool bound = (rd_vnc_proxy_start(vnc, app, vnc_port) == 0);
                pthread_mutex_lock(&app->lock);
                app->vnc_bound = bound;
                pthread_mutex_unlock(&app->lock);
            }
        }

        if (q_changed && app->rfb) {
            rd_rfb_client_set_quality((rd_rfb_client_t *)app->rfb, new_q);
        }

        if (changed) {
            (void)rd_save_config(app);
            if (kick) (void)rd_kick_all_clients(app);
            if (rd_is_input_locked(app) && app->touch) rd_touch_ensure_up((rd_touch_t *)app->touch);
            if (app->web) rd_web_broadcast_status((rd_web_server_t *)app->web);
            rd_write_statusbar(app);
        }
        char out[4096];
        build_ctrl_status_json(app, out, sizeof(out));
        ctrl_send_json(fd, "200 OK", out);
        return;
    }
    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/ctrl/rotate-pin") == 0) {
        char npin[16];
        rd_invalidate_and_rotate_pin(app, npin, sizeof(npin));
        rd_write_statusbar(app);
        char out[256];
        snprintf(out, sizeof(out), "{\"ok\":true,\"pin\":\"%s\"}", npin);
        ctrl_send_json(fd, "200 OK", out);
        return;
    }
    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/ctrl/wake") == 0) {
        bool dim = false;
        (void)rd_json_get_bool(body, "dim", &dim);
        bool ok = rd_trigger_wake_screen(app, dim);
        char out[4096];
        build_ctrl_status_json(app, out, sizeof(out));
        /* Keep top-level ok reflecting wake result while returning full status */
        if (!ok) {
            snprintf(out, sizeof(out), "{\"ok\":false,\"dim\":%s,\"message\":\"wake command returned non-zero\"}", dim ? "true" : "false");
            ctrl_send_json(fd, "200 OK", out);
        } else {
            ctrl_send_json(fd, "200 OK", out);
        }
        return;
    }
    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/ctrl/sleep-screen") == 0) {
        (void)rd_trigger_sleep_screen(app);
        char out[4096];
        build_ctrl_status_json(app, out, sizeof(out));
        ctrl_send_json(fd, "200 OK", out);
        return;
    }
    if (strcmp(method, "POST") == 0 && strcmp(path, "/api/ctrl/kick-all") == 0) {
        int kicked = rd_kick_all_clients(app);
        rd_clear_sessions(app);
        rd_write_statusbar(app);
        char out[128];
        snprintf(out, sizeof(out), "{\"ok\":true,\"kicked\":%d}", kicked);
        ctrl_send_json(fd, "200 OK", out);
        return;
    }
    ctrl_send_json(fd, "404 Not Found", "{\"ok\":false,\"message\":\"not found\"}");
}

typedef struct {
    rd_app_t *app;
    int listen_fd;
    pthread_t thread;
    bool started;
} ctrl_srv_t;

static void *ctrl_thread_fn(void *arg) {
    ctrl_srv_t *cs = (ctrl_srv_t *)arg;
    while (cs->app->running) {
        struct pollfd pfd = { .fd = cs->listen_fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, 500);
        if (pr <= 0) continue;
        int cfd = accept(cs->listen_fd, NULL, NULL);
        if (cfd < 0) continue;
        struct timeval tv = { .tv_sec = 3, .tv_usec = 0 };
        setsockopt(cfd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        handle_ctrl_conn(cs->app, cfd);
        close(cfd);
    }
    return NULL;
}

static void init_defaults(rd_app_t *app) {
    memset(app, 0, sizeof(*app));
    pthread_mutex_init(&app->lock, NULL);
    app->running = 1;
    app->fb_w = 1920;
    app->fb_h = 1200;
    app->is_park = true;
    app->screen_on = true;
    app->backlight_val = -1;
    snprintf(app->gear_label, sizeof(app->gear_label), "PARK (P)");

    app->cfg.web_port = RD_DEFAULT_WEB_PORT;
    app->cfg.vnc_port = RD_DEFAULT_VNC_PORT;
    app->cfg.ctrl_port = RD_DEFAULT_CTRL_PORT;
    app->cfg.internal_vnc_port = RD_DEFAULT_INTERNAL_VNC_PORT;
    app->cfg.keep_awake_port = RD_DEFAULT_KEEP_AWAKE_PORT;
    app->cfg.vnc_enabled = true;
    app->cfg.readonly = false;
    app->cfg.park_lock = true;
    app->cfg.keep_awake = true;
    app->cfg.wait_ms = 15;
    app->cfg.quality_preset = RD_QUALITY_BALANCED;
    rd_gen_pin(app->cfg.pin);
    snprintf(app->cfg.touch_dev, sizeof(app->cfg.touch_dev), "%s", RD_DEFAULT_TOUCH_DEV);
    app->cfg.backlight_file[0] = '\0';
    app->cfg.backlight_file_explicit = false;
    snprintf(app->cfg.display, sizeof(app->cfg.display), "%s", RD_DEFAULT_DISPLAY);
    snprintf(app->cfg.x11vnc_bin, sizeof(app->cfg.x11vnc_bin), "%s", RD_DEFAULT_X11VNC_BIN);
    snprintf(app->cfg.check_park_bin, sizeof(app->cfg.check_park_bin), "%s", RD_DEFAULT_CHECK_PARK);
    snprintf(app->cfg.state_dir, sizeof(app->cfg.state_dir), "%s", RD_DEFAULT_STATE_DIR);
    snprintf(app->cfg.svc_dir, sizeof(app->cfg.svc_dir), "%s", RD_DEFAULT_SVC_DIR);
    snprintf(app->cfg.http_dir, sizeof(app->cfg.http_dir), "%s", RD_DEFAULT_HTTP_DIR);
    snprintf(app->cfg.statusbar_file, sizeof(app->cfg.statusbar_file), "%s", RD_DEFAULT_STATUSBAR_FILE);
}

static void usage(const char *prog) {
    fprintf(stderr,
            "Usage: %s [options]\n"
            "  --version                 Print version\n"
            "  --web-port PORT           HTTP/WS port (default 6080)\n"
            "  --vnc-port PORT           VNC proxy port (default 5900, 0 disable)\n"
            "  --ctrl-port PORT          Local control API port (default 49560)\n"
            "  --internal-vnc-port PORT  Internal x11vnc loopback port (default 15900)\n"
            "  --external-vnc-port PORT  Use external RFB server (skip x11vnc fork)\n"
            "  --touch-dev PATH          Touch evdev path (default /dev/input/touch)\n"
            "  --state-dir PATH          Persistent config directory\n"
            "  --svc-dir PATH            Runtime service directory\n"
            "  --http-dir PATH           Directory containing remote.html\n"
            "  --statusbar-file PATH     PlaidBox statusbar JSON path\n"
            "  --bridge-token TOKEN      Override control API X-Auth-Token\n"
            "  --pin PIN                 Set initial PIN\n"
            "  --keep-awake-port PORT    Local keep-ice-alive port (default 4035, 0 disable)\n"
            "  --backlight-file PATH     Sysfs backlight brightness path\n"
            "  --wake-cmd PATH           Custom wake script (<normal|dim>)\n"
            "  --no-keep-awake           Disable automatic keep-awake leasing\n"
            "  --no-park-lock            Disable automatic P-gear lock\n"
            "  --readonly                Start in read-only mode\n",
            prog);
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--version") == 0) {
            printf("%s\n", RD_VERSION);
            return 0;
        }
        if (strcmp(argv[i], "--help") == 0 || strcmp(argv[i], "-h") == 0) {
            usage(argv[0]);
            return 0;
        }
    }

    rd_app_t app;
    init_defaults(&app);

    /* First pass: locate state_dir so config.json loads before CLI overrides */
    for (int i = 1; i + 1 < argc; i++) {
        if (strcmp(argv[i], "--state-dir") == 0) {
            snprintf(app.cfg.state_dir, sizeof(app.cfg.state_dir), "%s", argv[++i]);
        }
    }
    load_config(&app);

    for (int i = 1; i < argc; i++) {
        const char *a = argv[i];
        if (strcmp(a, "--web-port") == 0 && i + 1 < argc) app.cfg.web_port = atoi(argv[++i]);
        else if (strcmp(a, "--vnc-port") == 0 && i + 1 < argc) app.cfg.vnc_port = atoi(argv[++i]);
        else if (strcmp(a, "--ctrl-port") == 0 && i + 1 < argc) app.cfg.ctrl_port = atoi(argv[++i]);
        else if (strcmp(a, "--internal-vnc-port") == 0 && i + 1 < argc) app.cfg.internal_vnc_port = atoi(argv[++i]);
        else if (strcmp(a, "--external-vnc-port") == 0 && i + 1 < argc) app.cfg.external_vnc_port = atoi(argv[++i]);
        else if (strcmp(a, "--touch-dev") == 0 && i + 1 < argc) snprintf(app.cfg.touch_dev, sizeof(app.cfg.touch_dev), "%s", argv[++i]);
        else if (strcmp(a, "--state-dir") == 0 && i + 1 < argc) i++;
        else if (strcmp(a, "--svc-dir") == 0 && i + 1 < argc) snprintf(app.cfg.svc_dir, sizeof(app.cfg.svc_dir), "%s", argv[++i]);
        else if (strcmp(a, "--http-dir") == 0 && i + 1 < argc) snprintf(app.cfg.http_dir, sizeof(app.cfg.http_dir), "%s", argv[++i]);
        else if (strcmp(a, "--statusbar-file") == 0 && i + 1 < argc) snprintf(app.cfg.statusbar_file, sizeof(app.cfg.statusbar_file), "%s", argv[++i]);
        else if (strcmp(a, "--bridge-token") == 0 && i + 1 < argc) snprintf(app.cfg.bridge_token, sizeof(app.cfg.bridge_token), "%s", argv[++i]);
        else if (strcmp(a, "--pin") == 0 && i + 1 < argc) snprintf(app.cfg.pin, sizeof(app.cfg.pin), "%s", argv[++i]);
        else if (strcmp(a, "--keep-awake-port") == 0 && i + 1 < argc) app.cfg.keep_awake_port = atoi(argv[++i]);
        else if (strcmp(a, "--backlight-file") == 0 && i + 1 < argc) {
            snprintf(app.cfg.backlight_file, sizeof(app.cfg.backlight_file), "%s", argv[++i]);
            app.cfg.backlight_file_explicit = true;
        }
        else if (strcmp(a, "--wake-cmd") == 0 && i + 1 < argc) snprintf(app.cfg.wake_cmd, sizeof(app.cfg.wake_cmd), "%s", argv[++i]);
        else if (strcmp(a, "--no-keep-awake") == 0) app.cfg.keep_awake = false;
        else if (strcmp(a, "--no-park-lock") == 0) app.cfg.park_lock = false;
        else if (strcmp(a, "--readonly") == 0) app.cfg.readonly = true;
    }

    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    mkdir_p_simple(app.cfg.state_dir);
    mkdir_p_simple(app.cfg.svc_dir);
    load_bridge_token(&app);
    (void)rd_save_config(&app);

    rd_touch_t touch;
    (void)rd_touch_init(&touch, app.cfg.touch_dev, app.fb_w, app.fb_h);
    app.touch = &touch;

    rd_x11vnc_mgr_t xmgr;
    rd_x11vnc_init(&xmgr, &app);
    app.x11vnc = &xmgr;

    rd_rfb_client_t rfb;
    memset(&rfb, 0, sizeof(rfb));
    rfb.fd = -1;
    app.rfb = &rfb;

    rd_web_server_t web;
    memset(&web, 0, sizeof(web));
    web.listen_fd = -1;
    app.web = &web;

    rd_vnc_proxy_t vnc;
    memset(&vnc, 0, sizeof(vnc));
    vnc.listen_fd = -1;
    app.vnc = &vnc;

    if (rd_web_server_start(&web, &app, app.cfg.web_port) != 0) {
        rd_touch_close(&touch);
        return 1;
    }
    if (app.cfg.vnc_enabled && app.cfg.vnc_port > 0) {
        if (rd_vnc_proxy_start(&vnc, &app, app.cfg.vnc_port) != 0) {
            rd_log("[vnc] 监听 0.0.0.0:%d 失败，降级为仅网页远控模式（请关闭占用 %d 端口的其他程序后重启本服务）",
                   app.cfg.vnc_port, app.cfg.vnc_port);
            app.vnc_bound = false;
        } else {
            app.vnc_bound = true;
        }
    } else {
        app.vnc_bound = false;
    }

    ctrl_srv_t cs = { .app = &app, .listen_fd = -1, .started = false };
    if (app.cfg.ctrl_port > 0) {
        cs.listen_fd = rd_tcp_listen("127.0.0.1", app.cfg.ctrl_port);
        if (cs.listen_fd < 0) {
            rd_log("[ctrl] 监听 127.0.0.1:%d 失败: %s", app.cfg.ctrl_port, strerror(errno));
            rd_vnc_proxy_stop(&vnc);
            rd_web_server_stop(&web);
            rd_touch_close(&touch);
            return 1;
        }
        if (pthread_create(&cs.thread, NULL, ctrl_thread_fn, &cs) == 0) {
            cs.started = true;
            rd_log("[ctrl] 控制 API 已监听 127.0.0.1:%d", app.cfg.ctrl_port);
        }
    }

    (void)read_backlight_state(&app, false);
    check_park_status(&app);
    rd_write_heartbeat(&app);
    rd_write_statusbar(&app);
    rd_log("[remotedesk-d] v%s 启动完成 (web=:%d vnc=:%d vnc_en=%d ctrl=127.0.0.1:%d pin=******)",
           RD_VERSION, app.cfg.web_port, app.cfg.vnc_port, app.cfg.vnc_enabled ? 1 : 0, app.cfg.ctrl_port);

    int tick = 0;
    while (!g_stop_req) {
        usleep(250000);
        tick++;
        if (tick >= 12) { /* every ~3 seconds */
            tick = 0;
            bool woke_up = read_backlight_state(&app, true);
            int ncli = rd_count_clients(&app);
            pthread_mutex_lock(&app.lock);
            bool scr_on = app.screen_on;
            pthread_mutex_unlock(&app.lock);

            if (ncli == 0 && !scr_on) {
                /* Screen-off / loadshed quiet mode: zero forks, zero tmpfs writes */
                rd_x11vnc_check_idle(&xmgr);
                continue;
            }

            check_park_status(&app);
            if (ncli > 0) {
                bool renew = false;
                int64_t now = rd_now_sec();
                pthread_mutex_lock(&app.lock);
                if (app.cfg.keep_awake && app.cfg.keep_awake_port > 0 &&
                    (!app.awake_lease_active || (now - app.last_awake_ping_sec) >= RD_KEEP_AWAKE_RENEW_SEC)) {
                    renew = true;
                }
                pthread_mutex_unlock(&app.lock);
                if (renew) spawn_bg_job(&app, BG_KEEP_AWAKE, false);
            }
            rd_x11vnc_check_idle(&xmgr);
            maintain_logs(&app);
            rd_write_heartbeat_ex(&app, false, 15);
            if (woke_up) {
                rd_write_statusbar(&app);
            } else {
                rd_write_statusbar_ex(&app, false, 30);
            }
        }
    }

    rd_log("[remotedesk-d] 正在退出并清理资源...");
    app.running = 0;
    rd_safe_close(&cs.listen_fd);
    if (cs.started) pthread_join(cs.thread, NULL);
    (void)rd_kick_all_clients(&app);
    rd_vnc_proxy_stop(&vnc);
    rd_web_server_stop(&web);
    for (int i = 0; i < 60; i++) {
        pthread_mutex_lock(&app.lock);
        int bg = app.bg_jobs;
        pthread_mutex_unlock(&app.lock);
        if (bg == 0) break;
        usleep(50000);
    }
    pthread_mutex_lock(&app.lock);
    bool held = app.display_keepalive_held;
    pthread_mutex_unlock(&app.lock);
    if (held) {
        (void)rd_trigger_sleep_screen(&app);
    }
    rd_x11vnc_stop(&xmgr);
    rd_touch_close(&touch);
    rd_log("[remotedesk-d] 已退出");
    return 0;
}
