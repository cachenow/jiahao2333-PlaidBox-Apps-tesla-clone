#ifndef REMOTEDESK_VNC_PROXY_H
#define REMOTEDESK_VNC_PROXY_H

#include "common.h"

typedef struct {
    rd_app_t *app;
    int listen_fd;
    pthread_t accept_thread;
    bool started;
    volatile int running;
} rd_vnc_proxy_t;

int rd_vnc_proxy_start(rd_vnc_proxy_t *p, rd_app_t *app, int port);
void rd_vnc_proxy_stop(rd_vnc_proxy_t *p);

#endif
