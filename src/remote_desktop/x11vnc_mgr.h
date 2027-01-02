#ifndef REMOTEDESK_X11VNC_MGR_H
#define REMOTEDESK_X11VNC_MGR_H

#include "common.h"

typedef struct {
    pthread_mutex_t lock;
    rd_app_t *app;
    pid_t pid;
    int active_refs;
    int64_t last_release_sec;
    int port;
    bool external_mode;
    bool compat_capture;
} rd_x11vnc_mgr_t;

void rd_x11vnc_init(rd_x11vnc_mgr_t *m, rd_app_t *app);
int rd_x11vnc_acquire(rd_x11vnc_mgr_t *m);
void rd_x11vnc_release(rd_x11vnc_mgr_t *m);
void rd_x11vnc_check_idle(rd_x11vnc_mgr_t *m);
void rd_x11vnc_stop(rd_x11vnc_mgr_t *m);
void rd_x11vnc_restart(rd_x11vnc_mgr_t *m);
int rd_x11vnc_get_port(rd_x11vnc_mgr_t *m);
bool rd_x11vnc_is_running(rd_x11vnc_mgr_t *m, int *pid_out);

#endif
