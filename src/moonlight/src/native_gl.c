// SPDX-License-Identifier: AGPL-3.0-only
// EGL/GLES on the WebApp child. Accept only 8-bit 4:2:0 frames. DMABUF
// import is optional; the server cannot supply fds, strides or modifiers.
#include "native_surface.h"
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <limits.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <libdrm/drm_fourcc.h>
#define EGL_FUN(X) X(eglGetDisplay) X(eglInitialize) X(eglBindAPI) X(eglChooseConfig) \
    X(eglGetConfigAttrib) X(eglCreateWindowSurface) X(eglCreateContext) X(eglMakeCurrent) \
    X(eglSwapInterval) X(eglSwapBuffers) X(eglGetProcAddress) X(eglQueryString) \
    X(eglDestroyContext) X(eglDestroySurface) X(eglTerminate)
#define GL_FUN(X) X(glGetString) X(glGetError) X(glCreateShader) X(glShaderSource) \
    X(glCompileShader) X(glGetShaderiv) X(glDeleteShader) X(glCreateProgram) \
    X(glAttachShader) X(glBindAttribLocation) X(glLinkProgram) X(glGetProgramiv) \
    X(glUseProgram) X(glGetUniformLocation) X(glUniform1i) X(glUniform1f) X(glGenTextures) \
    X(glActiveTexture) X(glBindTexture) X(glTexParameteri) X(glPixelStorei) X(glTexImage2D) \
    X(glTexSubImage2D) X(glDeleteTextures) X(glVertexAttribPointer) X(glEnableVertexAttribArray) \
    X(glViewport) X(glClearColor) X(glClear) X(glDrawArrays) X(glFinish) \
    X(glEnable) X(glDisable) X(glBlendFunc) X(glDeleteProgram)
#define DECL(f) static __typeof__(&f) p_##f;
EGL_FUN(DECL)
GL_FUN(DECL)
#define LOAD(f) if (!lib || !(p_##f=(__typeof__(&f))dlsym(lib,#f))) return false;
static PFNEGLCREATEIMAGEKHRPROC make_image;
static PFNEGLDESTROYIMAGEKHRPROC drop_image;
static PFNGLEGLIMAGETARGETTEXTURE2DOESPROC bind_image;
static EGLDisplay display;
static EGLContext ctx;
static EGLSurface surface;
static bool initialized,mods;
static GLuint program, textures[3], imports[2];
static int widths[3],heights[3],formats[3];
static GLint kind_loc, full_loc, hd_loc;
static uint8_t *staging;
static size_t capacity;

static bool extension(const char *list,const char *name) {
    if (!list) return false;
    size_t n=strlen(name);
    for (const char *s=list; (s=strstr(s,name));s+=n)
        if ((s==list || s[-1]==' ') && (!s[n] || s[n]==' ')) return true;
    return false;
}
static const char vertex[]=
    "attribute vec2 pos, uv; varying vec2 tc;"
    "void main(){gl_Position=vec4(pos,0.,1.);tc=uv;}";
static const char fragment[]=
    "precision mediump float; varying vec2 tc; uniform sampler2D yp,up,vp;"
    "uniform int kind; uniform float hd,full;"
    "void main(){"
    "float y=texture2D(yp,tc).r; vec4 uv=texture2D(up,tc);"
    "float u=uv.r-128./255.;"
    "float v=(kind==0?texture2D(vp,tc).r:(kind==1?uv.a:uv.g))-128./255.;"
    "y=mix((y-16./255.)*(255./219.),y,full);"
    "vec2 c=vec2(u,v)*mix(255./224.,1.,full);"
    "vec3 rgb=vec3(y)+c.x*mix(vec3(0.,-.344136,1.772),vec3(0.,-.187324,1.8556),hd)"
    "+c.y*mix(vec3(1.402,-.714136,0.),vec3(1.5748,-.468124,0.),hd);"
    "gl_FragColor=vec4(rgb,1.);}";
static bool compile(GLuint target,GLenum type,const char *source) {
    GLuint s=p_glCreateShader(type);
    if (!s) return false;
    p_glShaderSource(s,1,&source,NULL);
    p_glCompileShader(s);
    GLint ok=0;
    p_glGetShaderiv(s,GL_COMPILE_STATUS,&ok);
    if (ok) p_glAttachShader(target,s);
    p_glDeleteShader(s);
    return ok!=0;
}
static void sampler(int index,GLuint texture) {
    p_glActiveTexture(GL_TEXTURE0+index);
    p_glBindTexture(GL_TEXTURE_2D,texture);
    p_glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_MIN_FILTER,GL_LINEAR);
    p_glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_MAG_FILTER,GL_LINEAR);
    p_glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_WRAP_S,GL_CLAMP_TO_EDGE);
    p_glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_WRAP_T,GL_CLAMP_TO_EDGE);
}
#include "layer_gl.h"
bool gpu_init(struct view *v) {
    void *lib=dlopen("libEGL.so.1",RTLD_NOW|RTLD_LOCAL);
    EGL_FUN(LOAD)
    lib=dlopen("libGLESv2.so.2",RTLD_NOW|RTLD_LOCAL);
    GL_FUN(LOAD)
    display=p_eglGetDisplay((EGLNativeDisplayType)v->d);
    if (!display || !p_eglInitialize(display,NULL,NULL)) return false;
    initialized=true;
    if (!p_eglBindAPI(EGL_OPENGL_ES_API)) return false;
    EGLint attrs[]={EGL_SURFACE_TYPE,EGL_WINDOW_BIT,EGL_RENDERABLE_TYPE,EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE,8,EGL_GREEN_SIZE,8,EGL_BLUE_SIZE,8,EGL_NONE};
    EGLConfig conf[256],choice=NULL;
    EGLint n=0;
    if (!p_eglChooseConfig(display,attrs,conf,256,&n)) return false;
    for (int i=0;i<n;i++) {
        EGLint id=0;
        if (p_eglGetConfigAttrib(display,conf[i],EGL_NATIVE_VISUAL_ID,&id)
            && (unsigned long)id==v->attr.visual->visualid) { choice=conf[i];break; }
    }
    if (!choice) return false;
    EGLint options[]={EGL_CONTEXT_CLIENT_VERSION,2,EGL_NONE};
    surface=p_eglCreateWindowSurface(display,choice,v->child,NULL);
    ctx=p_eglCreateContext(display,choice,EGL_NO_CONTEXT,options);
    if (!surface || !ctx || !p_eglMakeCurrent(display,surface,surface,ctx)) return false;
    p_eglSwapInterval(display,0);
    const char *gpu=(const char*)p_glGetString(GL_RENDERER);
    v->slow_gl=gpu && (strstr(gpu,"llvmpipe")||strstr(gpu,"softpipe")||
                        strstr(gpu,"swrast")||strstr(gpu,"SwiftShader"));
    const char *ext=p_eglQueryString(display,EGL_EXTENSIONS);
    mods=extension(ext,"EGL_EXT_image_dma_buf_import_modifiers");
    if (extension(ext,"EGL_EXT_image_dma_buf_import") &&
        extension((const char *)p_glGetString(GL_EXTENSIONS),"GL_OES_EGL_image")) {
        make_image=(PFNEGLCREATEIMAGEKHRPROC)p_eglGetProcAddress("eglCreateImageKHR");
        drop_image=(PFNEGLDESTROYIMAGEKHRPROC)p_eglGetProcAddress("eglDestroyImageKHR");
        bind_image=(PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)p_eglGetProcAddress("glEGLImageTargetTexture2DOES");
    }
    program=p_glCreateProgram();
    if (!program || !compile(program,GL_VERTEX_SHADER,vertex) || !compile(program,GL_FRAGMENT_SHADER,fragment)) return false;
    p_glBindAttribLocation(program,0,"pos");
    p_glBindAttribLocation(program,1,"uv");
    p_glLinkProgram(program);
    GLint linked=0;
    p_glGetProgramiv(program,GL_LINK_STATUS,&linked);
    if (!linked) return false;
    p_glUseProgram(program);
    p_glEnableVertexAttribArray(0);p_glEnableVertexAttribArray(1);
    p_glUniform1i(p_glGetUniformLocation(program,"yp"),0);
    p_glUniform1i(p_glGetUniformLocation(program,"up"),1);
    p_glUniform1i(p_glGetUniformLocation(program,"vp"),2);
    kind_loc=p_glGetUniformLocation(program,"kind");
    full_loc=p_glGetUniformLocation(program,"full");
    hd_loc=p_glGetUniformLocation(program,"hd");
    p_glGenTextures(3,textures);p_glGenTextures(2,imports);
    p_glPixelStorei(GL_UNPACK_ALIGNMENT,1);
    for (int i=0;i<3;i++) {
        sampler(i,textures[i]);
        uint8_t neutral=128;
        p_glTexImage2D(GL_TEXTURE_2D,0,GL_LUMINANCE,1,1,0,GL_LUMINANCE,GL_UNSIGNED_BYTE,&neutral);
    }
    p_glClearColor(0,0,0,1);
    if(p_glGetError()!=GL_NO_ERROR)return false;
    layer_init();
    return true;
}
void gpu_end(void) {
    layer_reset();
    if (initialized) {
        p_eglMakeCurrent(display,EGL_NO_SURFACE,EGL_NO_SURFACE,EGL_NO_CONTEXT);
        if (ctx) p_eglDestroyContext(display,ctx);
        if (surface) p_eglDestroySurface(display,surface);
        p_eglTerminate(display);
    }
    initialized=false;ctx=EGL_NO_CONTEXT;display=EGL_NO_DISPLAY;surface=EGL_NO_SURFACE;
    make_image=NULL;drop_image=NULL;bind_image=NULL;
    memset(widths,0,sizeof(widths));
    free(staging);staging=NULL;capacity=0;
}

static bool upload(const AVFrame *f) {
    bool nv=f->format==AV_PIX_FMT_NV12;
    for (int i=0;i<(nv?2:3);i++) {
        int width=i?f->width/2:f->width;
        int height=i?f->height/2:f->height;
        int pitch=(i&&nv)?width*2:width;
        int format=i&&nv?GL_LUMINANCE_ALPHA:GL_LUMINANCE;
        const uint8_t *p=f->data[i];
        if (pitch!=f->linesize[i]) {
            size_t need=(size_t)pitch*height;
            if (need>capacity) {
                uint8_t *tmp=realloc(staging,need);
                if (!tmp) return false;
                staging=tmp;capacity=need;
            }
            for (int y=0;y<height;y++)
                memcpy(staging+y*pitch,p+y*f->linesize[i],pitch);
            p=staging;
        }
        p_glActiveTexture(GL_TEXTURE0+i);
        p_glBindTexture(GL_TEXTURE_2D,textures[i]);
        if (widths[i]!=width || heights[i]!=height || formats[i]!=format) {
            p_glTexImage2D(GL_TEXTURE_2D,0,format,width,height,0,format,GL_UNSIGNED_BYTE,p);
            widths[i]=width;heights[i]=height;formats[i]=format;
        } else p_glTexSubImage2D(GL_TEXTURE_2D,0,0,0,width,height,format,GL_UNSIGNED_BYTE,p);
    }
    return p_glGetError()==GL_NO_ERROR;
}
// Import separate R8/GR88 layers from a VA surface. For composed NV12 use
// each plane's own offset/pitch. Reject unknown layouts instead of guessing.
static EGLImageKHR import_plane(const AVDRMFrameDescriptor *drm,int i,int w,int h) {
    if (drm->nb_objects<1 || drm->nb_objects>AV_DRM_MAX_PLANES) return EGL_NO_IMAGE_KHR;
    const AVDRMPlaneDescriptor *p;
    int fmt=i?DRM_FORMAT_GR88:DRM_FORMAT_R8;
    if (drm->nb_layers==2 && drm->layers[i].nb_planes==1 && drm->layers[i].format==(unsigned)fmt)
        p=&drm->layers[i].planes[0];
    else if (drm->nb_layers==1 && drm->layers[0].format==DRM_FORMAT_NV12 &&
             drm->layers[0].nb_planes==2) p=&drm->layers[0].planes[i];
    else return EGL_NO_IMAGE_KHR;
    if (p->object_index<0 || p->object_index>=drm->nb_objects ||
        p->pitch<w || p->pitch>INT_MAX || p->offset<0 || p->offset>INT_MAX) return EGL_NO_IMAGE_KHR;
    const AVDRMObjectDescriptor *obj=&drm->objects[p->object_index];
    if (obj->fd<0 || (obj->size && (size_t)p->offset>=obj->size)) return EGL_NO_IMAGE_KHR;
    uint64_t modifier=obj->format_modifier;
    EGLint args[20]={EGL_WIDTH,i?w/2:w,EGL_HEIGHT,i?h/2:h,EGL_LINUX_DRM_FOURCC_EXT,fmt,
        EGL_DMA_BUF_PLANE0_FD_EXT,obj->fd,EGL_DMA_BUF_PLANE0_PITCH_EXT,(int)p->pitch,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,(int)p->offset,EGL_NONE};
    if (modifier!=DRM_FORMAT_MOD_INVALID) {
        if (!mods && modifier!=DRM_FORMAT_MOD_LINEAR) return EGL_NO_IMAGE_KHR;
        if (mods) {
            args[12]=EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT;args[13]=(EGLint)modifier;
            args[14]=EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT;args[15]=(EGLint)(modifier>>32);
            args[16]=EGL_NONE;
        }
    }
    return make_image(display,EGL_NO_CONTEXT,EGL_LINUX_DMA_BUF_EXT,NULL,args);
}
bool gpu_draw(struct view *v,const AVFrame *f,const AVDRMFrameDescriptor *drm) {
    EGLImageKHR leases[2]={EGL_NO_IMAGE_KHR,EGL_NO_IMAGE_KHR};
    bool success=false;
    if (drm) {
        if (!make_image || !drop_image || !bind_image) return false;
        for (int i=0;i<2;i++) {
            leases[i]=import_plane(drm,i,f->width,f->height);
            if (!leases[i]) goto finish;
            sampler(i,imports[i]);
            bind_image(GL_TEXTURE_2D,leases[i]);
            if (p_glGetError()!=GL_NO_ERROR) goto finish;
        }
    } else if (!upload(f)) return false;
    const struct geometry r=v->dst;
    float a=(float)r.sx/f->width, b=(float)r.sy/f->height;
    float x=(float)(r.sx+r.sw)/f->width, y=(float)(r.sy+r.sh)/f->height;
    const GLfloat points[]={-1,1,a,b, -1,-1,a,y, 1,1,x,b, 1,-1,x,y};
    p_glViewport(r.x,v->attr.height-r.y-r.h,r.w,r.h);
    p_glClear(GL_COLOR_BUFFER_BIT);
    p_glUniform1i(kind_loc,drm?2:f->format==AV_PIX_FMT_NV12?1:0);
    p_glUniform1f(full_loc,f->color_range==AVCOL_RANGE_JPEG || f->format==AV_PIX_FMT_YUVJ420P);
    p_glUniform1f(hd_loc,f->colorspace!=AVCOL_SPC_BT470BG && f->colorspace!=AVCOL_SPC_SMPTE170M);
    p_glVertexAttribPointer(0,2,GL_FLOAT,GL_FALSE,4*sizeof(GLfloat),points);
    p_glVertexAttribPointer(1,2,GL_FLOAT,GL_FALSE,4*sizeof(GLfloat),points+2);
    p_glDrawArrays(GL_TRIANGLE_STRIP,0,4);
    if(v->overlay.count)layer_draw(v);
    // Keep the mapped VA frame alive until the GPU has consumed both planes.
    if (drm) p_glFinish();
    success=p_glGetError()==GL_NO_ERROR && p_eglSwapBuffers(display,surface);
finish:
    for (int i=0;i<2;i++) if (leases[i]) drop_image(display,leases[i]);
    return success;
}
