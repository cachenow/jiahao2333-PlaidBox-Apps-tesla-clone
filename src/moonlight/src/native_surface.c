// SPDX-License-Identifier: AGPL-3.0-only
// An input-transparent child of the exact, mapped Moonlight Chromium
// WebApp. Never create a top-level window, change focus or reconfigure
// the parent. Only the presentation thread touches this display.
#include "native_surface.h"
#include <dlfcn.h>
#include <string.h>
#include <stdlib.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/extensions/shape.h>
#include <X11/extensions/XShm.h>
#include <libswscale/swscale.h>
#include <X11/extensions/Xrender.h>

#define X_API(X) X(XOpenDisplay) X(XCloseDisplay) X(XQueryTree) X(XGetWindowProperty) \
    X(XGetClassHint) X(XGetWindowAttributes) X(XInternAtom) X(XFree) X(XSetErrorHandler) \
    X(XPending) X(XNextEvent) X(XSelectInput) X(XCreateSimpleWindow) X(XResizeWindow) X(XDestroyWindow) \
    X(XMapWindow) X(XUnmapWindow) X(XSync) X(XCreateGC) X(XFreeGC) X(XPutImage) X(XCreateImage) X(XClearWindow) \
    X(XCreatePixmap) X(XFreePixmap)
#define SHAPE_API(X) X(XShapeQueryVersion) X(XShapeCombineRectangles)
#define SHM_API(X) X(XShmQueryExtension) X(XShmAttach) X(XShmDetach) X(XShmCreateImage) X(XShmPutImage)
#define SWS_API(X) X(swscale_version) X(sws_getCachedContext) X(sws_freeContext) X(sws_scale) \
    X(sws_setColorspaceDetails) X(sws_getCoefficients)
#define DECL(f) static __typeof__(&f) p_##f;
#define RENDER_API(X) X(XRenderQueryVersion) X(XRenderFindVisualFormat) X(XRenderCreatePicture) \
    X(XRenderFreePicture) X(XRenderSetPictureFilter) X(XRenderSetPictureTransform) X(XRenderComposite)
RENDER_API(DECL)
X_API(DECL)
SHAPE_API(DECL)
SHM_API(DECL)
SWS_API(DECL)
#define LOAD(f) if (!lib || !(p_##f=(__typeof__(&f))dlsym(lib,#f))) return false;

static Atom title_atom, pid_atom, class_atom;
static bool xfault, mapped, have_shape;
static unsigned fit;
static struct layout last;
static XErrorHandler previous_handler;
static GC gc;
static XImage *image;
static XShmSegmentInfo segment;
static bool use_shm, attached;
static int sw_color=-1, sw_range=-1, sw_format=-1;
static struct geometry sw_rect;
static struct SwsContext *scaler;
static int handle_error(Display *display,XErrorEvent *event) {
    (void)display; (void)event; xfault=true;return 0;
}
static bool match(Display *d,Window w) {
    Atom actual;
    int format;
    unsigned long count,more;
    unsigned char *data=NULL;
    const char title[]="WebApp.moonlight.stream";
    int r=p_XGetWindowProperty(d,w,title_atom,0,16,False,AnyPropertyType,
                               &actual,&format,&count,&more,&data);
    bool ok=r==Success && data && format==8 && !more &&
            count==sizeof(title)-1 && !memcmp(title,data,count);
    if (data) p_XFree(data);
    if (!ok) return false;
    data=NULL;
    r=p_XGetWindowProperty(d,w,pid_atom,0,1,False,XA_CARDINAL,
                           &actual,&format,&count,&more,&data);
    ok=r==Success && data && format==32 && !more && count==1 && *(unsigned long*)data>1;
    if (data) p_XFree(data);
    XClassHint hint={0};
    if (!ok || !p_XGetClassHint(d,w,&hint)) return false;
    ok=hint.res_class && (!strcmp(hint.res_class,"Chromium-browser") ||
        !strcmp(hint.res_class,"Chromium") || !strcmp(hint.res_class,"Tesla-chromium"));
    if (hint.res_class) p_XFree(hint.res_class);
    if (hint.res_name) p_XFree(hint.res_name);
    return ok;
}
static bool usable(const XWindowAttributes *a) {
    return a->map_state==IsViewable && a->class==InputOutput &&
           a->width>=480 && a->height>=260 && a->width<=3072 && a->height<=2048 &&
           (a->depth==24 || a->depth==32) && a->visual &&
           a->visual->red_mask==0xff0000 && a->visual->green_mask==0xff00 &&
           a->visual->blue_mask==0xff;
}

static bool find_app(struct view *v) {
    Display *d=v->d;
    title_atom=p_XInternAtom(d,"_NET_WM_NAME",True);
    pid_atom=p_XInternAtom(d,"_NET_WM_PID",True);
    class_atom=XA_WM_CLASS;
    if (!title_atom || !pid_atom) return false;
    Window root,parent,*wins=NULL;
    unsigned n=0, found=0;
    if (!p_XQueryTree(d,DefaultRootWindow(d),&root,&parent,&wins,&n)) return false;
    if (n<=512) for (unsigned i=0;i<n;i++) {
        if (!match(d,wins[i])) continue;
        XWindowAttributes a;
        if (!p_XGetWindowAttributes(d,wins[i],&a) || !usable(&a)) continue;
        v->parent=wins[i];v->attr=a;found++;
    }
    if (wins) p_XFree(wins);
    if (found!=1) return false;
    p_XSelectInput(d,v->parent,StructureNotifyMask|PropertyChangeMask);
    return match(d,v->parent) && !xfault;
}

static bool open_x(void) {
    void *lib=dlopen("libX11.so.6",RTLD_NOW|RTLD_LOCAL);
    X_API(LOAD)
    lib=dlopen("libXext.so.6",RTLD_NOW|RTLD_LOCAL);
    SHAPE_API(LOAD)
    return true;
}
static bool shm_supported(Display *d) {
    void *lib=dlopen("libXext.so.6",RTLD_NOW|RTLD_LOCAL);
    SHM_API(LOAD)
    return p_XShmQueryExtension(d);
}
static bool cpu_init(struct view *v) {
    void *lib=dlopen("libswscale.so.7",RTLD_NOW|RTLD_LOCAL);
    SWS_API(LOAD)
    if (p_swscale_version()>>16!=7) return false;
    gc=p_XCreateGC(v->d,v->child,0,NULL);
    use_shm=shm_supported(v->d);
    return gc!=NULL;
}
static void free_image(Display *d) {
    if (!image) return;
    if (attached) {
        p_XShmDetach(d,&segment);
        p_XSync(d,False);
        attached=false;
    }
    if (segment.shmaddr && segment.shmaddr!=(void*)-1) {
        shmdt(segment.shmaddr);
        image->data=NULL;
        segment.shmaddr=NULL;
    }
    XDestroyImage(image);image=NULL;
}
static bool shared(struct view *v) {
    Display *d=v->d;
    memset(&segment,0,sizeof(segment));
    image=p_XShmCreateImage(d,v->attr.visual,v->attr.depth,ZPixmap,NULL,&segment,v->attr.width,v->attr.height);
    if (!image || image->bits_per_pixel!=32 || image->bytes_per_line!=v->attr.width*4) return false;
    segment.shmid=shmget(IPC_PRIVATE,(size_t)image->bytes_per_line*image->height+64,IPC_CREAT|0600);
    if (segment.shmid<0) return false;
    segment.shmaddr=shmat(segment.shmid,NULL,0);
    // Linux permits shmat() on a segment marked for deletion. Never
    // leave a persistent block behind even if the client disappears.
    if (shmctl(segment.shmid,IPC_RMID,NULL)<0 || segment.shmaddr==(void*)-1) return false;
    image->data=segment.shmaddr;
    segment.readOnly=True;
    bool ok=p_XShmAttach(d,&segment);
    p_XSync(d,False);
    attached=ok&&!xfault;
    xfault=false;
    return attached;
}
static bool allocate_image(struct view *v) {
    if (image && image->data && image->width==v->attr.width && image->height==v->attr.height)
        return true;
    free_image(v->d);
    if (use_shm && shared(v)) return true;
    free_image(v->d);use_shm=false;
    image=p_XCreateImage(v->d,v->attr.visual,v->attr.depth,ZPixmap,0,NULL,
                         v->attr.width,v->attr.height,32,0);
    if (!image || image->bits_per_pixel!=32 || image->bytes_per_line!=v->attr.width*4) {
        free_image(v->d);return false;
    }
    image->data=calloc(1,(size_t)image->bytes_per_line*image->height+64);
    return image->data!=NULL;
}
static bool visible(struct view *v) {
    while (p_XPending(v->d)) {
        XEvent e;
        p_XNextEvent(v->d,&e);
        if (e.xany.window!=v->parent) continue;
        if (e.type==DestroyNotify || e.type==UnmapNotify || e.type==ReparentNotify) return false;
        if (e.type==ConfigureNotify && (e.xconfigure.width!=v->attr.width ||
                                         e.xconfigure.height!=v->attr.height)) v->resize_pending=true;
        if (e.type==PropertyNotify && (e.xproperty.atom==title_atom ||
            e.xproperty.atom==pid_atom || e.xproperty.atom==class_atom) &&
            !match(v->d,v->parent)) return false;
    }
    return !xfault;
}
bool view_start(struct view *v,bool allow_cpu) {
    memset(v,0,sizeof(*v));
    mapped=xfault=have_shape=false;
    fit=0;
    if (!open_x() || !(v->d=p_XOpenDisplay(":0"))) return false;
    previous_handler=p_XSetErrorHandler(handle_error);
    int major=0,minor=0;
    if (!p_XShapeQueryVersion(v->d,&major,&minor) || (major==1 && minor<1) ||
        major<1 || !find_app(v)) return false;
    v->child=p_XCreateSimpleWindow(v->d,v->parent,0,0,v->attr.width,v->attr.height,0,0,0);
    if (!v->child) return false;
    // The WebApp remains the sole touch and focus target.
    p_XShapeCombineRectangles(v->d,v->child,ShapeInput,0,0,NULL,0,ShapeSet,Unsorted);
    p_XSync(v->d,False);
    if (xfault) return false;
    v->gl=gpu_init(v);
    if (!v->gl) {
        gpu_end();
        if (!allow_cpu || !cpu_init(v)) return false;
    }
    return visible(v);
}

// QtCar resizes the Chromium parent. Coalesce ConfigureNotify events and
// use only the final server-reported bounds. Never resize the parent or
// change the target in the middle of a draw (e.g. an XRender retry).
static bool follow_parent(struct view *v) {
    if (!v->resize_pending) return true;
    v->resize_pending=false;
    XWindowAttributes a;
    if (!v->child || !match(v->d,v->parent) ||
        !p_XGetWindowAttributes(v->d,v->parent,&a) || !usable(&a) ||
        a.depth!=v->attr.depth || a.visual!=v->attr.visual || xfault) return false;
    if (a.width==v->attr.width && a.height==v->attr.height) return true;
    if (!p_XResizeWindow(v->d,v->child,(unsigned)a.width,(unsigned)a.height)) return false;
    v->attr=a;
    have_shape=false;
    v->repaint=true;
    // Remove any pixels left behind when the letterbox bars change.
    if (!v->gl) p_XClearWindow(v->d,v->child);
    p_XSync(v->d,False);
    return !xfault;
}

bool view_set(struct view *v,const struct layout *ui) {
    if (!visible(v) || !follow_parent(v)) return false;
    if (!ui || !(ui->flags&UI_VISIBLE) || (ui->flags&UI_HIDE) ||
        mono_us() >= ui->at+LEASE_MS*1000u) {
        if (mapped) { p_XUnmapWindow(v->d,v->child); p_XSync(v->d,False); mapped=false; }
        return !xfault;
    }
    if (fit!=ui->fit) {
        if (image) p_XClearWindow(v->d,v->child);
        v->repaint=true;
    }
    fit=ui->fit;
    // Subtract only DOM controls for which a matching texture is unavailable.
    // X11-only output and the editable input continue to use the browser.
    struct layout visible_holes=*ui;
    if(v->gl)gpu_prepare_ui(v,&visible_holes);
    ui=&visible_holes;
    if (!have_shape || last.count!=ui->count || memcmp(last.holes,ui->holes,ui->count*sizeof(*ui->holes))) {
        XRectangle clips[MAX_HOLES];
        int w=v->attr.width,h=v->attr.height;
        XRectangle all={0,0,(unsigned short)w,(unsigned short)h};
        for (int i=0;i<ui->count;i++) {
            const struct rect *r=ui->holes+i;
            clips[i]=(XRectangle){r->x*w/65535,r->y*h/65535,(r->w*w+65534)/65535+1,(r->h*h+65534)/65535+1};
        }
        p_XShapeCombineRectangles(v->d,v->child,ShapeBounding,0,0,&all,1,ShapeSet,Unsorted);
        if (ui->count)
            p_XShapeCombineRectangles(v->d,v->child,ShapeBounding,0,0,clips,ui->count,ShapeSubtract,Unsorted);
        last=*ui;have_shape=true;v->repaint=true;
    }
    if (!mapped) {
        if (!match(v->d,v->parent)) return false;
        p_XMapWindow(v->d,v->child);mapped=true;
    }
    return !xfault;
}
static struct geometry region(int w,int h,int sw,int sh,unsigned mode) {
    struct geometry g={0,0,w,h,0,0,sw,sh};
    if (mode==0) {
        if (sw*h>sh*w) g.h=(w*sh/sw)&~1;
        else g.w=(h*sw/sh)&~1;
        g.y=(h-g.h)/2; g.x=(w-g.w)/2;
    } else if (mode==1) {
        if (sw*h>sh*w) g.sw=(sh*w/h)&~1;
        else g.sh=(sw*h/w)&~1;
        g.sx=((sw-g.sw)/2)&~1;g.sy=((sh-g.sh)/2)&~1;
    }
    return g;
}
// Use the server scaler on X11 when enlarging a lower-resolution stream.
// In that case the client uploads only the original source pixels. XRender
// never composites outside the child. Failure downgrades to swscale once.
static bool xr_disabled;
static Pixmap xr_pixmap;
static Picture xr_input,xr_output;
static struct geometry xr_geometry;

static void xr_close(struct view *v) {
    if (xr_input) p_XRenderFreePicture(v->d,xr_input);
    if (xr_output) p_XRenderFreePicture(v->d,xr_output);
    if (xr_pixmap) p_XFreePixmap(v->d,xr_pixmap);
    xr_input=xr_output=0;xr_pixmap=0;
}
static bool xr_start(struct view *v,int width,int height) {
    void *lib=dlopen("libXrender.so.1",RTLD_NOW|RTLD_LOCAL);
    RENDER_API(LOAD)
    int major,minor;
    if (!p_XRenderQueryVersion(v->d,&major,&minor) || (major==0 && minor<10)) return false;
    XRenderPictFormat *fmt=p_XRenderFindVisualFormat(v->d,v->attr.visual);
    if (!fmt || fmt->type!=PictTypeDirect) return false;
    xr_pixmap=p_XCreatePixmap(v->d,v->child,width,height,v->attr.depth);
    if (!xr_pixmap) return false;
    XRenderPictureAttributes attrs={.repeat=RepeatPad};
    xr_input=p_XRenderCreatePicture(v->d,xr_pixmap,fmt,CPRepeat,&attrs);
    xr_output=p_XRenderCreatePicture(v->d,v->child,fmt,0,NULL);
    if (!xr_input || !xr_output) return false;
    p_XRenderSetPictureFilter(v->d,xr_input,FilterBilinear,NULL,0);
    p_XSync(v->d,False);
    return !xfault;
}
static void xr_transform(struct view *v) {
    const struct geometry r=v->dst;
    if (r.x==xr_geometry.x && r.y==xr_geometry.y && r.w==xr_geometry.w &&
        r.h==xr_geometry.h && r.sx==xr_geometry.sx && r.sy==xr_geometry.sy &&
        r.sw==xr_geometry.sw && r.sh==xr_geometry.sh) return;
    XTransform m={{{XDoubleToFixed((double)r.sw/r.w),0,XDoubleToFixed(r.sx)},
                   {0,XDoubleToFixed((double)r.sh/r.h),XDoubleToFixed(r.sy)},
                   {0,0,XDoubleToFixed(1.0)}}};
    p_XRenderSetPictureTransform(v->d,xr_input,&m);
    xr_geometry=r;
}
static bool xr_fallback(struct view *v) {
    xr_close(v);
    free_image(v->d);
    p_XSync(v->d,False);
    xfault=false;
    xr_disabled=true;
    return visible(v) && match(v->d,v->parent);
}

static bool cpu_draw(struct view *v,const AVFrame *f) {
    struct view storage=*v;
    struct geometry r=v->dst;
    if (!xr_pixmap && !xr_disabled) {
        if (f->width*f->height>=v->attr.width*v->attr.height*9/10) xr_disabled=true;
        else if (!xr_start(v,f->width,f->height) && !xr_fallback(v)) return false;
    }
    if (xr_pixmap) {
        storage.attr.width=f->width;storage.attr.height=f->height;
        r=(struct geometry){0,0,f->width,f->height,0,0,f->width,f->height};
    }
    if (!allocate_image(&storage)) return false;
    bool resize=!scaler || r.w!=sw_rect.w || r.h!=sw_rect.h || r.sw!=sw_rect.sw ||
                r.sh!=sw_rect.sh || f->format!=sw_format;
    if (resize) {
        scaler=p_sws_getCachedContext(scaler,r.sw,r.sh,f->format,r.w,r.h,AV_PIX_FMT_BGRA,
                                       SWS_FAST_BILINEAR,NULL,NULL,NULL);
        if (!scaler) return false;
        sw_rect=r;sw_format=f->format;
        sw_color=sw_range=-1;
    }
    bool full=f->color_range==AVCOL_RANGE_JPEG || f->format==AV_PIX_FMT_YUVJ420P;
    int space=(f->colorspace==AVCOL_SPC_BT470BG||f->colorspace==AVCOL_SPC_SMPTE170M)?SWS_CS_ITU601:SWS_CS_ITU709;
    if (space!=sw_color || full!=sw_range) {
        const int *matrix=p_sws_getCoefficients(space);
        if (!matrix || p_sws_setColorspaceDetails(scaler,matrix,full,matrix,1,0,65536,65536)<0) return false;
        sw_color=space;sw_range=full;
    }
    const uint8_t *in[4]={0};
    for (int i=0;i<(f->format==AV_PIX_FMT_NV12?2:3);i++) {
        int x=(i && f->format!=AV_PIX_FMT_NV12)?r.sx/2:r.sx;
        in[i]=f->data[i]+(i?r.sy/2:r.sy)*f->linesize[i]+x;
    }
    uint8_t *out[4]={(uint8_t*)image->data+r.y*image->bytes_per_line+4*r.x};
    int stride[4]={image->bytes_per_line};
    if (p_sws_scale(scaler,in,f->linesize,0,r.sh,out,stride)!=r.h) return false;
    Drawable target=xr_pixmap?xr_pixmap:v->child;
    if (attached) {
        if (!p_XShmPutImage(v->d,target,gc,image,r.x,r.y,r.x,r.y,r.w,r.h,False)) return false;
    } else p_XPutImage(v->d,target,gc,image,r.x,r.y,r.x,r.y,r.w,r.h);
    if (xr_pixmap) {
        xr_transform(v);
        p_XRenderComposite(v->d,PictOpSrc,xr_input,None,xr_output,0,0,0,0,
                           v->dst.x,v->dst.y,v->dst.w,v->dst.h);
    }
    // Completion (including MIT-SHM consumption), never physical scan-out.
    p_XSync(v->d,False);
    if (xfault && xr_pixmap && xr_fallback(v)) return cpu_draw(v,f);
    return !xfault;
}
unsigned view_draw(struct view *v,const AVFrame *frame,const AVDRMFrameDescriptor *drm,bool hw) {
    if (!mapped || xfault) return 0;
    v->dst=region(v->attr.width,v->attr.height,frame->width,frame->height,fit);
    if (v->dst.w<2 || v->dst.h<2 || v->dst.sw<2 || v->dst.sh<2) return 0;
    if (v->gl) {
        if (!gpu_draw(v,frame,drm) || xfault) return 0;
        return drm?PATH_DMABUF:hw?PATH_EGL_HW:PATH_EGL_CPU;
    }
    if (drm || !cpu_draw(v,frame)) return 0;
    if (xr_pixmap) return hw?PATH_RENDER_HW:PATH_RENDER_CPU;
    if (attached) return hw?PATH_SHM_HW:PATH_SHM_CPU;
    return hw?PATH_X11_HW:PATH_X11_CPU;
}
void view_end(struct view *v) {
    tiles_clear();
    if (!v->d) return;
    if (v->gl) gpu_end();
    if (scaler) {p_sws_freeContext(scaler);scaler=NULL;}
    xr_close(v);
    free_image(v->d);
    if (gc) {p_XFreeGC(v->d,gc);gc=NULL;}
    if (v->child) p_XDestroyWindow(v->d,v->child);
    p_XSync(v->d,False);
    p_XCloseDisplay(v->d);
    p_XSetErrorHandler(previous_handler);
    memset(v,0,sizeof(*v));
}
