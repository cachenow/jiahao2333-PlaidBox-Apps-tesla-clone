#ifndef REMOTEDESK_RFB_CLIENT_H
#define REMOTEDESK_RFB_CLIENT_H

#include "common.h"
#include <zlib.h>

#define RD_TILE_SIZE 64
#define RD_FRAME_PACKET 0x05
#define RD_FRAME_FLAG_KEYFRAME 0x01
#define RD_FRAME_FLAG_FULL_REFRESH 0x02

typedef void (*rd_rfb_init_cb)(void *ctx, int fb_w, int fb_h);
typedef void (*rd_rfb_frame_cb)(void *ctx, const uint8_t *frame, size_t len);
typedef void (*rd_rfb_close_cb)(void *ctx);

typedef struct {
    pthread_mutex_t lifecycle_lock;
    pthread_mutex_t lock;
    pthread_mutex_t write_lock;
    int fd;
    pthread_t thread;
    bool thread_started;
    volatile int running;
    volatile int need_full;
    volatile int force_reemit;
    volatile int quality;
    uint32_t frame_id;
    int fb_w;
    int fb_h;
    int port;

    uint8_t *fb_cur;
    int tiles_x;
    int tiles_y;
    int num_tiles;
    uint64_t *tile_hashes;
    uint8_t *tile_valid;
    uint8_t *tile_cand;
    uint8_t *tile_dirty;

    z_stream zs;
    bool zs_ready;

    void *cb_ctx;
    rd_rfb_init_cb on_init;
    rd_rfb_frame_cb on_frame;
    rd_rfb_close_cb on_close;
} rd_rfb_client_t;

void rd_rfb_client_init(
    rd_rfb_client_t *c,
    void *cb_ctx,
    rd_rfb_init_cb on_init,
    rd_rfb_frame_cb on_frame,
    rd_rfb_close_cb on_close
);

int rd_rfb_client_start(rd_rfb_client_t *c, int upstream_port);
void rd_rfb_client_stop(rd_rfb_client_t *c);
bool rd_rfb_client_is_running(rd_rfb_client_t *c);
void rd_rfb_client_request_full(rd_rfb_client_t *c);
void rd_rfb_client_set_quality(rd_rfb_client_t *c, rd_quality_t q);
int rd_rfb_client_send_key(rd_rfb_client_t *c, uint32_t keysym, bool down);

#endif
