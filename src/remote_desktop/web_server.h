#ifndef REMOTEDESK_WEB_SERVER_H
#define REMOTEDESK_WEB_SERVER_H

#include "common.h"

#define RD_MAX_WS_CLIENTS 1

struct rd_web_server;

typedef struct {
    struct rd_web_server *web;
    int fd;
    int client_id;
    pthread_mutex_t write_lock;
    pthread_mutex_t queue_lock;
    pthread_cond_t queue_cond;
    uint8_t *queued_frame;
    size_t queued_len;
    pthread_t writer_thread;
    bool writer_started;
    bool writer_stop;
    bool client_view_only;
    bool active;
} rd_ws_slot_t;

typedef struct rd_web_server {
    rd_app_t *app;
    int listen_fd;
    pthread_t accept_thread;
    bool started;
    volatile int running;

    pthread_mutex_t rfb_lifecycle_lock;
    pthread_mutex_t ws_lock;
    pthread_cond_t ws_cond;
    rd_ws_slot_t ws_clients[RD_MAX_WS_CLIENTS];
    int active_http_threads;
    int active_http_fds[RD_MAX_HTTP_THREADS];
    bool rfb_acquired;

    pthread_mutex_t frame_lock;
    pthread_cond_t frame_cond;
    uint8_t *pending_frame;
    size_t pending_len;
    bool frame_sender_started;
    pthread_t frame_sender_thread;
} rd_web_server_t;

int rd_web_server_start(rd_web_server_t *w, rd_app_t *app, int port);
void rd_web_server_stop(rd_web_server_t *w);
void rd_web_broadcast_status(rd_web_server_t *w);

#endif
