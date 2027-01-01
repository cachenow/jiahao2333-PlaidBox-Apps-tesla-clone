// SPDX-License-Identifier: AGPL-3.0-only
// No real surface, DRM fd, GL driver or X server needed. Verify the
// importer arguments independently from driver support on the vehicle.
#undef NDEBUG
#include "../src/native_surface.c"
#include "../src/native_tiles.c"
#include "../src/native_gl.c"
#include <assert.h>
#include <stdio.h>

static unsigned called;
static EGLint arguments[17];
static EGLImageKHR EGLAPIENTRY mock_import(EGLDisplay d, EGLContext c, EGLenum target,
                                          EGLClientBuffer b, const EGLint *attrs) {
    assert(!c && target==EGL_LINUX_DMA_BUF_EXT && !b);
    called++;
    memcpy(arguments,attrs,sizeof(arguments));
    return (EGLImageKHR)(uintptr_t)1;
}
static int arg(EGLint key) {
    for(unsigned j=0;j<16 && arguments[j]!=EGL_NONE;j+=2)
        if(arguments[j]==key)return arguments[j+1];
    return -1;
}
static void test_import(void){
    make_image=mock_import;
    AVDRMFrameDescriptor desc={.nb_objects=1,.nb_layers=1};
    desc.objects[0]=(AVDRMObjectDescriptor){.fd=48,.size=1280*720*3/2,.format_modifier=DRM_FORMAT_MOD_INVALID};
    AVDRMLayerDescriptor *layer=desc.layers;
    layer->format=DRM_FORMAT_NV12; layer->nb_planes=2;
    layer->planes[0]=(AVDRMPlaneDescriptor){.pitch=1280};
    layer->planes[1]=(AVDRMPlaneDescriptor){.pitch=1280,.offset=1280*720};
    assert(import_plane(&desc,0,1280,720));
    assert(called==1 && arg(EGL_WIDTH)==1280 && arg(EGL_HEIGHT)==720);
    assert(arg(EGL_LINUX_DRM_FOURCC_EXT)==DRM_FORMAT_R8);
    assert(arg(EGL_DMA_BUF_PLANE0_FD_EXT)==48 && arg(EGL_DMA_BUF_PLANE0_OFFSET_EXT)==0);
    assert(import_plane(&desc,1,1280,720));
    assert(called==2 && arg(EGL_WIDTH)==640 && arg(EGL_HEIGHT)==360);
    assert(arg(EGL_LINUX_DRM_FOURCC_EXT)==DRM_FORMAT_GR88);
    assert(arg(EGL_DMA_BUF_PLANE0_PITCH_EXT)==1280 && arg(EGL_DMA_BUF_PLANE0_OFFSET_EXT)==1280*720);
    assert(arg(EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT)==-1);
    desc.objects[0].format_modifier=0x90000000023ULL;
    assert(!import_plane(&desc,1,1280,720));
    mods=true;
    assert(import_plane(&desc,1,1280,720));
    assert(arg(EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT)==0x23);
    assert(arg(EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT)==0x900);
    layer->planes[1].object_index=-1;
    assert(!import_plane(&desc,1,1280,720));
    layer->planes[1].object_index=0;
    layer->planes[1].offset=desc.objects[0].size;
    assert(!import_plane(&desc,1,1280,720));
    layer->planes[1].offset=0;layer->planes[1].pitch=639;
    assert(!import_plane(&desc,1,1280,720));
    assert(called==3);
    desc.nb_layers=2;layer->format=DRM_FORMAT_R8;layer->nb_planes=1;
    layer[1]=*layer;layer[1].format=DRM_FORMAT_GR88;
    layer[1].planes[0].offset=1280*720;
    assert(import_plane(&desc,0,1280,720) && import_plane(&desc,1,1280,720));
    assert(called==5);
    desc.objects[0].fd=-1;
    assert(!import_plane(&desc,0,1280,720));
}
static void test_parent(void){
    Visual visual={.red_mask=0xff0000,.green_mask=0xff00,.blue_mask=0xff};
    XWindowAttributes a={.width=1920,.height=1200,.map_state=IsViewable,
                         .class=InputOutput,.depth=24,.visual=&visual};
    assert(usable(&a));
    a.width=1180; a.height=1040;
    assert(usable(&a));
    a.map_state=IsUnviewable; assert(!usable(&a)); a.map_state=IsViewable;
    a.width=0; assert(!usable(&a)); a.width=1920;
    a.height=2049; assert(!usable(&a)); a.height=1200;
    a.class=InputOnly; assert(!usable(&a)); a.class=InputOutput;
    a.depth=16; assert(!usable(&a)); a.depth=32; assert(usable(&a));
    a.visual=NULL; assert(!usable(&a)); a.visual=&visual;
    visual.blue_mask=0xff0000; assert(!usable(&a));
}
static void test_tiles(void){
    // Three pixels, a translucent pair followed by one opaque literal.
    uint8_t msg[]={14,3,0,9,0,3,0,1,0,0,0,10,0,0,0,0,129,255,20,0,128,0,22,33,44,255};
    assert(!tiles_receive(msg,16));
    assert(tiles_receive(msg,21));
    assert(!tiles_take(3,9).pixels);
    uint8_t second[21];memcpy(second,msg,16);memcpy(second+16,msg+21,5);
    second[15]=6;assert(!tiles_receive(second,21));
    second[15]=5;assert(tiles_receive(second,21));
    assert(!tiles_take(3,8).pixels);
    struct tile_image t=tiles_take(3,9);
    const uint8_t expected[]={128,10,0,128,128,10,0,128,22,33,44,255};
    assert(t.pixels && t.w==3 && t.h==1 && !memcmp(t.pixels,expected,12));free(t.pixels);
    assert(!tiles_take(3,9).pixels);
    msg[16]=131;assert(!tiles_receive(msg,sizeof msg));
    msg[16]=127;assert(!tiles_receive(msg,sizeof msg));
    msg[16]=129;msg[1]=MAX_HOLES;assert(!tiles_receive(msg,sizeof msg));
    msg[1]=0;msg[4]=255;assert(!tiles_receive(msg,sizeof msg));
    msg[4]=0;msg[7]=2;assert(!tiles_receive(msg,sizeof msg));
    msg[7]=1;assert(tiles_receive(msg,sizeof msg));tiles_clear();
    assert(!tiles_take(0,9).pixels);
    puts("ok: local RGBA, partial update, bounds, stale and malformed tiles");
}
int main(void){
    test_tiles();
    test_parent();
    static const int frames[][2]={{960,540},{1280,720},{1280,800},{1600,900},{1920,1080},{1920,1200}};
    static const int targets[][2]={{480,260},{1024,768},{1180,1040},{1876,1098},{1920,1200},{3072,2048}};
    unsigned count=0;
    for(unsigned i=0;i<sizeof(frames)/sizeof(*frames);i++)
    for(unsigned j=0;j<sizeof(targets)/sizeof(*targets);j++)for(unsigned fit_mode=0;fit_mode<3;fit_mode++){
        int sw=frames[i][0],sh=frames[i][1],w=targets[j][0],h=targets[j][1];
        struct geometry g=region(w,h,sw,sh,fit_mode);
        assert(g.w>0 && g.h>0 && g.sw>0 && g.sh>0);
        assert(g.x>=0 && g.y>=0 && g.x+g.w<=w && g.y+g.h<=h);
        assert(g.sx>=0 && g.sy>=0 && g.sx+g.sw<=sw && g.sy+g.sh<=sh);
        assert(((g.sx|g.sy|g.sw|g.sh)&1)==0);
        if(fit_mode!=1)assert(g.sw==sw && g.sh==sh);
        if(fit_mode!=0)assert(g.w==w && g.h==h);
        if(fit_mode!=2)assert(abs(g.w*g.sh-g.h*g.sw)<=2*(w+h+sw+sh));
        count++;
    }
    test_import();
    printf("ok: %u geometries, NV12 single/two-layer, modifiers and rejected descriptors\n",count);
    return 0;
}
