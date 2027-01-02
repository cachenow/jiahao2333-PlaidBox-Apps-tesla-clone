#include "x11vnc_mgr.h"

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>

void rd_x11vnc_init(rd_x11vnc_mgr_t *m, rd_app_t *app) {
    memset(m, 0, sizeof(*m));
    pthread_mutex_init(&m->lock, NULL);
    m->app = app;
    m->pid = -1;
    m->last_release_sec = rd_now_sec();
    if (app->cfg.external_vnc_port > 0) {
        m->external_mode = true;
        m->port = app->cfg.external_vnc_port;
    } else {
        m->external_mode = false;
        m->port = app->cfg.internal_vnc_port > 0 ? app->cfg.internal_vnc_port : RD_DEFAULT_INTERNAL_VNC_PORT;
    }
}

int rd_x11vnc_get_port(rd_x11vnc_mgr_t *m) {
    return m->port;
}

static bool pid_alive_locked(rd_x11vnc_mgr_t *m) {
    if (m->pid <= 0) return false;
    int status = 0;
    pid_t r = waitpid(m->pid, &status, WNOHANG);
    if (r == m->pid || (r < 0 && errno == ECHILD)) {
        m->pid = -1;
        return false;
    }
    return kill(m->pid, 0) == 0;
}

static void stop_locked(rd_x11vnc_mgr_t *m) {
    if (m->external_mode || m->pid <= 0) {
        m->pid = -1;
        return;
    }
    pid_t p = m->pid;
    rd_log("[x11vnc] 正在停止 pid=%d", (int)p);
    kill(p, SIGTERM);
    for (int i = 0; i < 20; i++) {
        int st = 0;
        pid_t r = waitpid(p, &st, WNOHANG);
        if (r == p || (r < 0 && errno == ECHILD)) {
            m->pid = -1;
            return;
        }
        usleep(100000);
    }
    kill(p, SIGKILL);
    (void)waitpid(p, NULL, 0);
    m->pid = -1;
}

static int start_locked(rd_x11vnc_mgr_t *m) {
    if (m->external_mode) return 0;
    if (pid_alive_locked(m)) return 0;

    char port_buf[16];
    char wait_buf[16];
    char log_path[320];
    snprintf(port_buf, sizeof(port_buf), "%d", m->port);
    snprintf(wait_buf, sizeof(wait_buf), "%d", m->app->cfg.wait_ms > 0 ? m->app->cfg.wait_ms : 15);
    snprintf(log_path, sizeof(log_path), "%s/x11vnc.log", m->app->cfg.svc_dir);

    bool view_only = rd_is_input_locked(m->app);

    pid_t pid = fork();
    if (pid < 0) {
        rd_log("[x11vnc] fork 失败: %s", strerror(errno));
        return -1;
    }
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        int logfd = open(log_path, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
        if (logfd >= 0) {
            dup2(logfd, STDOUT_FILENO);
            dup2(logfd, STDERR_FILENO);
            if (logfd > STDERR_FILENO) close(logfd);
        }
        /* Keep argv clean so AppArmor profile /usr/bin/x11vnc never blocks paths */
        const char *argv[32];
        int i = 0;
        argv[i++] = m->app->cfg.x11vnc_bin;
        argv[i++] = "-display";
        argv[i++] = m->app->cfg.display;
        argv[i++] = "-localhost";
        argv[i++] = "-noipv6";
        argv[i++] = "-rfbport";
        argv[i++] = port_buf;
        argv[i++] = "-forever";
        argv[i++] = "-shared";
        argv[i++] = "-nopw";
        argv[i++] = "-nowf";
        if (m->compat_capture) {
            argv[i++] = "-noshm";
            argv[i++] = "-noxdamage";
        }
        argv[i++] = "-cursor";
        argv[i++] = "none";
        argv[i++] = "-threads";
        argv[i++] = "-wait";
        argv[i++] = wait_buf;
        argv[i++] = "-defer";
        argv[i++] = wait_buf;
        argv[i++] = "-nodragging";
        if (view_only) {
            argv[i++] = "-viewonly";
        }
        argv[i] = NULL;
        execv(m->app->cfg.x11vnc_bin, (char *const *)argv);
        _exit(127);
    }

    m->pid = pid;
    /* Wait up to 4s for internal RFB port to listen */
    for (int i = 0; i < 40; i++) {
        if (!pid_alive_locked(m)) {
            rd_log("[x11vnc] 进程提前退出，查看 %s", log_path);
            if (!m->compat_capture) {
                rd_log("[x11vnc] XShm/XDamage 模式失败，回退兼容抓屏模式");
                m->compat_capture = true;
                return start_locked(m);
            }
            return -1;
        }
        int fd = rd_tcp_connect("127.0.0.1", m->port, 200);
        if (fd >= 0) {
            char banner[12];
            int ok = rd_recv_all(fd, banner, 12);
            close(fd);
            if (ok == 0 && memcmp(banner, "RFB ", 4) == 0) {
                rd_log("[x11vnc] 已就绪 pid=%d port=127.0.0.1:%d viewonly=%d",
                       (int)m->pid, m->port, view_only ? 1 : 0);
                return 0;
            }
        }
        usleep(100000);
    }
    rd_log("[x11vnc] 等待端口 127.0.0.1:%d 就绪超时", m->port);
    stop_locked(m);
    if (!m->compat_capture) {
        rd_log("[x11vnc] XShm/XDamage 模式超时，回退兼容抓屏模式");
        m->compat_capture = true;
        return start_locked(m);
    }
    return -1;
}

int rd_x11vnc_acquire(rd_x11vnc_mgr_t *m) {
    pthread_mutex_lock(&m->lock);
    int rc = start_locked(m);
    if (rc == 0) {
        m->active_refs++;
    }
    pthread_mutex_unlock(&m->lock);
    return rc;
}

void rd_x11vnc_release(rd_x11vnc_mgr_t *m) {
    pthread_mutex_lock(&m->lock);
    if (m->active_refs > 0) m->active_refs--;
    if (m->active_refs == 0) {
        m->last_release_sec = rd_now_sec();
    }
    pthread_mutex_unlock(&m->lock);
}

void rd_x11vnc_check_idle(rd_x11vnc_mgr_t *m) {
    pthread_mutex_lock(&m->lock);
    if (!m->external_mode && m->pid > 0) {
        if (!pid_alive_locked(m)) {
            pthread_mutex_unlock(&m->lock);
            return;
        }
        if (m->active_refs == 0 && (rd_now_sec() - m->last_release_sec) >= RD_IDLE_STOP_SECS) {
            rd_log("[x11vnc] 空闲超过 %d 秒，自动回收", RD_IDLE_STOP_SECS);
            stop_locked(m);
        }
    }
    pthread_mutex_unlock(&m->lock);
}

void rd_x11vnc_stop(rd_x11vnc_mgr_t *m) {
    pthread_mutex_lock(&m->lock);
    stop_locked(m);
    pthread_mutex_unlock(&m->lock);
}

void rd_x11vnc_restart(rd_x11vnc_mgr_t *m) {
    pthread_mutex_lock(&m->lock);
    if (!m->external_mode) {
        bool had = pid_alive_locked(m);
        stop_locked(m);
        if (had || m->active_refs > 0) {
            (void)start_locked(m);
        }
    }
    pthread_mutex_unlock(&m->lock);
}

bool rd_x11vnc_is_running(rd_x11vnc_mgr_t *m, int *pid_out) {
    pthread_mutex_lock(&m->lock);
    bool alive = m->external_mode ? true : pid_alive_locked(m);
    if (pid_out) *pid_out = m->external_mode ? 0 : (int)m->pid;
    pthread_mutex_unlock(&m->lock);
    return alive;
}
