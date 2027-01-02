#ifndef REMOTEDESK_COMMON_H
#define REMOTEDESK_COMMON_H

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <pthread.h>
#include <time.h>

#define RD_APP_ID "remote.desktop"
#define RD_VERSION "1.4.1"

#define RD_DEFAULT_WEB_PORT 6080
#define RD_DEFAULT_VNC_PORT 5900
#define RD_DEFAULT_CTRL_PORT 49560
#define RD_DEFAULT_INTERNAL_VNC_PORT 15900
#define RD_DEFAULT_KEEP_AWAKE_PORT 4035
#define RD_KEEP_AWAKE_LEASE_MIN 10
#define RD_KEEP_AWAKE_RENEW_SEC 240
#define RD_DEFAULT_BACKLIGHT_FILE "/sys/class/backlight/1-003c/brightness"
#define RD_DEFAULT_TOUCH_DEV "/dev/input/touch"
#define RD_DEFAULT_DISPLAY ":0"
#define RD_DEFAULT_X11VNC_BIN "/usr/bin/x11vnc"
#define RD_DEFAULT_CHECK_PARK "/opt/games/usr/appstore/bin/appstore-ctl.sh"
#define RD_DEFAULT_STATE_DIR "/opt/games/var/Plugin.remote.desktop"
#define RD_DEFAULT_SVC_DIR "/run/appstore/services/remote.desktop"
#define RD_DEFAULT_STATUSBAR_FILE "/run/appstore/statusbar/remote.desktop.json"
#define RD_DEFAULT_HTTP_DIR "/opt/games/usr/appstore/webapps/remote.desktop/http"

#define RD_MAX_HTTP_HDR 16384
#define RD_MAX_HTTP_BODY 65536
#define RD_MAX_WS_PAYLOAD 65536
#define RD_MAX_RECT_BYTES (1920u * 1200u * 4u * 2u)
#define RD_MAX_CLIENTS 32
#define RD_MAX_SESSIONS 32
#define RD_MAX_HTTP_THREADS 16
#define RD_MAX_VNC_THREADS 8
#define RD_THREAD_STACK_SIZE (256u * 1024u)
#define RD_HANDSHAKE_TIMEOUT_SEC 10
#define RD_AUTH_MAX_FAILS 5
#define RD_AUTH_LOCKOUT_SEC 30
#define RD_LOG_MAX_BYTES (256u * 1024u)
#define RD_IDLE_STOP_SECS 60

typedef enum {
    RD_QUALITY_ULTRAFAST = 0, /* 0.33x scale, JPEG Q=35 */
    RD_QUALITY_FAST = 1,      /* 0.5x scale, JPEG Q=48 */
    RD_QUALITY_BALANCED = 2,  /* 0.75x scale, JPEG Q=62 (default) */
    RD_QUALITY_HD = 3,        /* 1.0x scale, JPEG Q=78 (4:4:4) */
    RD_QUALITY_LOSSLESS = 4   /* 1.0x lossless Zlib/Raw */
} rd_quality_t;

typedef struct {
    int web_port;
    int vnc_port;
    int ctrl_port;
    int internal_vnc_port;
    int external_vnc_port; /* >0 skips spawning x11vnc and connects here */
    bool vnc_enabled;
    bool readonly;
    bool park_lock;
    bool keep_awake;
    int keep_awake_port;
    int wait_ms;
    rd_quality_t quality_preset;
    char pin[32];
    char touch_dev[256];
    char backlight_file[256];
    bool backlight_file_explicit;
    char wake_cmd[256];
    char display[64];
    char x11vnc_bin[256];
    char check_park_bin[256];
    char state_dir[256];
    char svc_dir[256];
    char http_dir[256];
    char statusbar_file[256];
    char bridge_token[128];
} rd_config_t;

typedef struct {
    int id;
    char kind[8];    /* "web" or "vnc" */
    char ip[64];
    int64_t connected_at;
    int fd;          /* socket fd for kick */
    bool active;
} rd_client_info_t;

typedef struct {
    char token[64];
    int64_t created_at;
    bool active;
} rd_session_t;

typedef struct {
    pthread_mutex_t lock;
    volatile int running;
    volatile int restart_vnc_flag;

    rd_config_t cfg;

    int fb_w;
    int fb_h;
    int touch_max_x;
    int touch_max_y;

    bool is_park;
    char gear_label[64];
    bool screen_on;
    bool display_keepalive_held;
    bool vnc_bound;
    int backlight_val;
    int64_t last_awake_ping_sec;
    bool awake_lease_active;
    int bg_jobs;
    bool x11vnc_running;
    int x11vnc_pid;

    int next_client_id;
    rd_client_info_t clients[RD_MAX_CLIENTS];
    rd_session_t sessions[RD_MAX_SESSIONS];

    /* Global PIN brute-force limiter (protected by lock) */
    int auth_fail_count;
    int64_t auth_lockout_until_sec;

    /* Periodic I/O throttling & statusbar dedup (protected by lock) */
    int64_t last_heartbeat_sec;
    int64_t last_statusbar_sec;
    char last_statusbar_sig[512];

    /* Runtime hooks populated by main.c */
    void *touch;
    void *x11vnc;
    void *rfb;
    void *web;
    void *vnc;
} rd_app_t;

int64_t rd_now_sec(void);
int64_t rd_now_ms(void);
void rd_log(const char *fmt, ...);

/* Thread-safe helpers in main.c */
bool rd_is_input_locked(rd_app_t *app);
void rd_get_pin(rd_app_t *app, char *out, size_t out_sz);
bool rd_get_readonly(rd_app_t *app);
bool rd_get_park_lock(rd_app_t *app);
bool rd_get_is_park(rd_app_t *app, char *gear_out, size_t gear_sz);
int rd_register_client(rd_app_t *app, const char *kind, const char *ip, int fd);
void rd_unregister_client(rd_app_t *app, int client_id);
int rd_count_clients(rd_app_t *app);
int rd_kick_all_clients(rd_app_t *app);
int rd_kick_vnc_clients(rd_app_t *app);
bool rd_create_session(rd_app_t *app, char *token_out, size_t out_sz);
bool rd_check_session(rd_app_t *app, const char *token);
void rd_remove_session(rd_app_t *app, const char *token);
void rd_clear_sessions(rd_app_t *app);
bool rd_auth_is_locked_out(rd_app_t *app, int64_t *retry_after_out);
bool rd_auth_record_failure(rd_app_t *app);
void rd_auth_reset_failures(rd_app_t *app);
void rd_invalidate_and_rotate_pin(rd_app_t *app, char *pin_out, size_t out_sz);
int rd_save_config(rd_app_t *app);
void rd_write_statusbar(rd_app_t *app);
void rd_write_heartbeat(rd_app_t *app);
bool rd_send_keep_awake(rd_app_t *app, const char *reason);
bool rd_trigger_wake_screen(rd_app_t *app, bool dim);
void rd_trigger_wake_async(rd_app_t *app, bool dim);
bool rd_trigger_sleep_screen(rd_app_t *app);
void rd_trigger_sleep_async(rd_app_t *app);

const char *rd_quality_name(rd_quality_t q);
bool rd_quality_from_name(const char *s, rd_quality_t *out);

/* Socket helpers */
void rd_set_nodelay(int fd);
int rd_send_all(int fd, const void *buf, size_t len);
int rd_recv_all(int fd, void *buf, size_t len);
int rd_tcp_listen(const char *host, int port);
int rd_tcp_connect(const char *host, int port, int timeout_ms);
void rd_safe_close(int *fd);

/* Minimal JSON string helpers */
void rd_json_escape(const char *src, char *dst, size_t dst_sz);
bool rd_json_get_str(const char *json, const char *key, char *out, size_t out_sz);
bool rd_json_get_int(const char *json, const char *key, int *out);
bool rd_json_get_bool(const char *json, const char *key, bool *out);
bool rd_json_get_double(const char *json, const char *key, double *out);

#endif
