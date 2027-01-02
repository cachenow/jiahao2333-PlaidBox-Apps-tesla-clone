#ifndef REMOTEDESK_VNC_PROXY_H
#define REMOTEDESK_VNC_PROXY_H

#include "common.h"

typedef struct {
    rd_app_t *app;
    int listen_fd;
    pthread_t accept_thread;
    bool started;
    bool sync_inited;
    volatile int running;
    pthread_mutex_t lock;
    pthread_cond_t cond;
    int active_threads;
    int active_fds[RD_MAX_VNC_THREADS];
} rd_vnc_proxy_t;

int rd_vnc_proxy_start(rd_vnc_proxy_t *p, rd_app_t *app, int port);
void rd_vnc_proxy_stop(rd_vnc_proxy_t *p);

#endif
