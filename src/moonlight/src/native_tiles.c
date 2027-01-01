// SPDX-License-Identifier: AGPL-3.0-only
// Private local UI updates. A single assembler runs on the input thread.
// A tile is published only after its complete bounded RGBA stream validates.
#include "native.h"
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
enum { TILE_BYTES=196608, TILE_PIXELS=360000 };
static struct {
    uint8_t data[TILE_BYTES];
    unsigned total,len,slot,w,h,rev;
} update;
static struct tile_image pending_tiles[MAX_HOLES];
static pthread_mutex_t tile_lock=PTHREAD_MUTEX_INITIALIZER;

static unsigned read16(const uint8_t *p) {
    return ((unsigned)p[0]<<8)|p[1];
}
static unsigned read32(const uint8_t *p) {
    return (read16(p)<<16)|read16(p+2);
}
// A run is header + one pixel. A literal is header + 1..128 pixels.
// Convert to premultiplied RGBA once to avoid fringes at scaled edges.
static bool unpack(uint8_t *out,unsigned left,const uint8_t *p,unsigned n) {
    while(n) {
        unsigned code=*p++,len=(code&127)+1,bytes=code&128?4:len*4;
        if(bytes>--n || len>left)return false;
        left-=len;
        for(unsigned i=0;i<len;i++) {
            const uint8_t *s=p+((code&128)?0:i*4);
            unsigned a=s[3];
            for(int k=0;k<3;k++)*out++=(uint8_t)((s[k]*a+127)/255);
            *out++=(uint8_t)a;
        }
        p+=bytes;n-=bytes;
    }
    return left==0;
}
bool tiles_receive(const uint8_t *p,size_t n) {
    if(n<=16 || n>16400 || p[0]!=14 || p[1]>=MAX_HOLES)return false;
    unsigned slot=p[1],rev=read16(p+2),w=read16(p+4),h=read16(p+6);
    unsigned total=read32(p+8),off=read32(p+12);
    if(!rev || !w || !h || w>2048 || h>1024 || w*h>TILE_PIXELS ||
       !total || total>TILE_BYTES || off>=total || n-16>total-off)return false;
    if(!off) {
        update.total=total;update.slot=slot;update.rev=rev;
        update.len=0;update.w=w;update.h=h;
    }
    if(update.total!=total || update.slot!=slot || update.rev!=rev ||
       update.len!=off || update.w!=w || update.h!=h)return false;
    memcpy(update.data+off,p+16,n-16);
    update.len+=(unsigned)(n-16);
    if(update.len<total)return true;
    update.total=0;
    uint8_t *pixels=malloc(w*h*4u);
    if(!pixels || !unpack(pixels,w*h,update.data,total)){free(pixels);return false;}
    pthread_mutex_lock(&tile_lock);
    uint8_t *old=pending_tiles[slot].pixels;
    pending_tiles[slot]=(struct tile_image){w,h,rev,pixels};
    pthread_mutex_unlock(&tile_lock);
    free(old);
    return true;
}
struct tile_image tiles_take(unsigned slot,unsigned rev) {
    struct tile_image t={0};
    if(slot>=MAX_HOLES || rev==0)return t;
    pthread_mutex_lock(&tile_lock);
    if(pending_tiles[slot].rev==rev) {
        t=pending_tiles[slot];pending_tiles[slot]=(struct tile_image){0};
    }
    pthread_mutex_unlock(&tile_lock);
    return t;
}
void tiles_clear(void) {
    pthread_mutex_lock(&tile_lock);
    for(unsigned i=0;i<MAX_HOLES;i++){
        free(pending_tiles[i].pixels);
        pending_tiles[i]=(struct tile_image){0};
    }
    pthread_mutex_unlock(&tile_lock);
}
