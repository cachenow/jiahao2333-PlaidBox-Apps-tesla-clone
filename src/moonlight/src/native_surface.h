// SPDX-License-Identifier: AGPL-3.0-only
#ifndef ML_SURFACE_H
#define ML_SURFACE_H
#include "native.h"
#include <X11/Xlib.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext_drm.h>

struct geometry { int x,y,w,h,sx,sy,sw,sh; };
struct view {
    Display *d;
    Window parent, child;
    XWindowAttributes attr;
    bool gl, slow_gl, resize_pending, repaint;
    struct geometry dst;
    struct layout overlay;
};
bool view_start(struct view *v,bool allow_cpu);
bool view_set(struct view *v,const struct layout *ui);
unsigned view_draw(struct view *v,const AVFrame *image,const AVDRMFrameDescriptor *drm,bool hw);
void view_end(struct view *v);
bool gpu_init(struct view *v);
void gpu_end(void);
void gpu_prepare_ui(struct view *v,struct layout *ui);
bool gpu_draw(struct view *v,const AVFrame *frame,const AVDRMFrameDescriptor *drm);
#endif
