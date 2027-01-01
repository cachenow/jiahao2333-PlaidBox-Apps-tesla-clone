// SPDX-License-Identifier: AGPL-3.0-only
// Private worker. Binary messages only on its inherited pipes. It never opens an HTTP listener.
#include <Limelight.h>
#include <opus/opus_multistream.h>
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/prctl.h>
#include "compat.h"
#include "native.h"

#define MAX_PACKET (8u*1024*1024)
static pthread_mutex_t out_lock = PTHREAD_MUTEX_INITIALIZER;
static int outfd;
static _Atomic int done;
static OpusMSDecoder *opus;
static int nb_samples;
static bool compatibility, planar;
static unsigned decode_errors;
static int video_format;
static atomic_uint submitted_frames;
static atomic_uint last_host_latency;
static atomic_uint requested_idrs;
static atomic_uint decoded_audio;
static atomic_uint last_frame;
static atomic_uint lost_frames;
static uint8_t controller_mask, fresh_pads;
static uint64_t last_idr;
static uint8_t native;
static struct layout ui;
static bool in_native, waiting_for_idr, sound_attempted;
static bool has_lease(uint64_t now) {
    return ui.at && (ui.flags&UI_VISIBLE) && now<ui.at+LEASE_MS*1000u;
}

static uint16_t u16(const uint8_t *p){return (uint16_t)(((unsigned)p[0]<<8)|p[1]);}


static int transfer(int fd, void *p, size_t n, int sending) {
    while (n>0) {
        ssize_t r=sending?write(fd,p,n):read(fd,p,n);
        if (r<0 && errno==EINTR) continue;
        if (r<=0) return -1;
        p=(char*)p+r;
        n-=(size_t)r;
    }
    return 0;
}
static void packet(char tag, const void *buf, size_t len) {
    if (len > MAX_PACKET || atomic_load(&done)) return;
    uint8_t head[5]={tag}; uint32_t n=htonl((uint32_t)len);
    memcpy(head+1,&n,4);
    pthread_mutex_lock(&out_lock);
    if (transfer(outfd,head,5,1) || transfer(outfd,(void*)buf,len,1)) atomic_store(&done,1);
    pthread_mutex_unlock(&out_lock);
}
static void note(char tag,int code) {
    char s[48]; int n=snprintf(s,sizeof(s),"%d",code);
    if(n>0) packet(tag,s,(size_t)n);
}
static uint32_t word(const uint8_t *data) {
    uint32_t v; memcpy(&v,data,4); return ntohl(v);
}
static uint8_t *receive(char tag,size_t *size,size_t limit) {
    uint8_t head[5];
    if (transfer(0,head,5,0) || head[0]!=tag) return NULL;
    *size=word(head+1);
    if (*size>limit) return NULL;
    uint8_t *buf=calloc(1,*size+1);
    if (buf && transfer(0,buf,*size,0)) { free(buf); return NULL; }
    return buf;
}
static uint8_t *field(uint8_t *p,const void *src,size_t len) {
    uint32_t n=htonl((uint32_t)len);memcpy(p,&n,4);
    if (src && len) memcpy(p+4,src,len);
    return p+4+len;
}
static size_t length(const char *s){return s?strlen(s):0;}
static int request(PHTTP_REQUEST_DATA req) {
    if (req->postBodyLength>MAX_PACKET) return -1;
    size_t len=25+length(req->path)+length(req->query)+length(req->unverifiedCertPem)+length(req->contentType)+req->postBodyLength;
    if (len>MAX_PACKET) return -1;
    uint8_t *b=malloc(len); if (!b) return -1;
    b[0]=req->useHttps;
    uint32_t timeout=htonl(req->timeoutMs); memcpy(b+1,&timeout,4);
    uint8_t *p=field(b+5,req->path,length(req->path));
    p=field(p,req->query,length(req->query));
    p=field(p,req->unverifiedCertPem,length(req->unverifiedCertPem));
    p=field(p,req->contentType,length(req->contentType));
    p=field(p,req->postBody,req->postBodyLength);
    packet('R',b,p-b);free(b); return 0;
}
static int pair(void) {
    size_t n;
    uint8_t *init=receive('P',&n,128);
    if (!init || n!=20) return 2;
    char pin[5]={0};memcpy(pin,init,4);
    // Each approved installation has a distinct name, including when a
    // previous installation still appears in Sunshine's paired devices.
    char device[40];
    snprintf(device,sizeof(device),"Moonlight-MCU-%.16s",(const char *)init+4);
    CLIENT_KEYPAIR_CONFIG cfg={.algorithm="RSA",.parameter="2048",.commonName=device};
    PCLIENT_KEYPAIR key=LiGenerateClientKeyPair(&cfg);
    if(!key){note('D',LI_PS_CRYPTO_ERROR);return 1;}
    PAIRING_CONFIG pc={.pin=pin,.clientCertPem=key->clientCertPem,.clientKeyPem=key->clientKeyPem,
        .uniqueId=(char*)init+4,.clientDeviceName=device};
    PPAIRING_CONTEXT ctx=LiAllocatePairingContext(&pc);
    if(!ctx){note('D',LI_PS_CRYPTO_ERROR); LiFreeClientKeyPair(key);return 1;}
    packet('C',pc.clientCertPem,strlen(pc.clientCertPem));
    packet('K',pc.clientKeyPem,strlen(pc.clientKeyPem));
    uint8_t *prev=NULL; n=0; int status=LI_PS_FAILED;
    for(int i=0;i<16;i++) {
        PHTTP_REQUEST_DATA req=NULL;
        status=LiNextPairingStep(ctx,&req,prev,n);
        free(prev);prev=NULL;n=0;
        if(status!=LI_PS_SEND_REQ || !req) break;
        int err=request(req); LiFreeHttpRequestData(req);
        if(err) break;
        prev=receive('B',&n,1024*1024);
        if(!prev) break;
        if(!n){free(prev);prev=NULL;}
    }
    free(prev); note('D',status); LiFreePairingContext(ctx);LiFreeClientKeyPair(key);
    free(init); return status==LI_PS_OK?0:1;
}

static int video_setup(int fmt,int width,int height,int rate,void *ctx,int flags) {
    if (fmt!=video_format || width<1 || width>1920 || height<1 || height>1200) return -1;
    const char *codec=fmt==VIDEO_FORMAT_H264?"h264":fmt==VIDEO_FORMAT_H265?"hevc":"av1";
    char s[60];int n=snprintf(s,sizeof(s),"%dx%d@%d/%s",width,height,rate,codec);
    if (n>0) packet('H',s,(size_t)n);
    return 0;
}
static int video_submit(PDECODE_UNIT u) {
    if (!u || u->fullLength<=0 || u->fullLength>MAX_PACKET-5) return DR_NEED_IDR;
    uint64_t arrival=mono_us();
    size_t cap=(size_t)u->fullLength+5;
    uint8_t *p=malloc(cap);if(!p)return DR_NEED_IDR;
    p[0]=u->frameType==FRAME_TYPE_IDR;
    uint32_t seq=htonl((uint32_t)u->frameNumber);memcpy(p+1,&seq,4);
    size_t off=5;
    for(PLENTRY e=u->bufferList;e;e=e->next) {
        if(e->length<0 || (size_t)e->length>cap-off) {free(p);return DR_NEED_IDR;}
        memcpy(p+off,e->data,(size_t)e->length);off+=e->length;
    }
    atomic_fetch_add(&submitted_frames,1);
    atomic_store(&last_host_latency,u->frameHostProcessingLatency);
    unsigned previous=atomic_exchange(&last_frame,(unsigned)u->frameNumber);
    unsigned gap=(unsigned)u->frameNumber-previous;
    if(previous && gap>1 && gap<2000)atomic_fetch_add(&lost_frames,gap-1);
    bool ok=off==cap;
    if(ok && video_active()) {
        in_native=true;
        ok=video_packet(p+5,off-5,p[0],arrival);
        free(p);return ok?DR_OK:DR_NEED_IDR;
    }
    // If the local surface is lost, do not send a chain of unusable
    // interframes to a cold browser decoder. Rejoin at a clean boundary.
    if(in_native) {in_native=false;waiting_for_idr=true;}
    if(waiting_for_idr && !p[0]) {free(p);return DR_NEED_IDR;}
    waiting_for_idr=false;
    if(ok && compatibility) {
        ok=compat_decode(p+5,off-5);
        if(ok) decode_errors=0;
        else if(++decode_errors==3) packet('Z',"",0);
    } else if(ok) packet('V',p,off);
    free(p);return ok?DR_OK:DR_NEED_IDR;
}
static int audio_init(int config,const POPUS_MULTISTREAM_CONFIGURATION c,void *ctx,int flags){
    if(!c || c->channelCount!=2 || c->sampleRate!=48000 || c->samplesPerFrame>5760 || c->samplesPerFrame<=0) return -1;
    int err;
    opus=opus_multistream_decoder_create(c->sampleRate,c->channelCount,c->streams,c->coupledStreams,c->mapping,&err);
    nb_samples=c->samplesPerFrame;
    return opus && err==OPUS_OK?0:-1;
}
static void audio_cleanup(void){if(opus)opus_multistream_decoder_destroy(opus);opus=NULL;}
static void audio_play(char *s,int n) {
    if(!opus)return;
    opus_int16 samples[5760*2];
    int count=opus_multistream_decode(opus,(unsigned char*)s,n>0?n:0,samples,nb_samples,0);
    if(count>0) {atomic_fetch_add(&decoded_audio,(unsigned)count);if(!(native&NSOUND) || !sound_submit(samples,(unsigned)count))packet('A',samples,(size_t)count*4);}
}
static void stage(int n){note('T',n);}
static void stage_failed(int n,int e){char b[56];int z=snprintf(b,sizeof(b),"%d/%d",n,e);if(z>0)packet('E',b,(size_t)z);}
static void started(void){packet('L',"",0);}
static void rumble(unsigned short controller,unsigned short low,unsigned short high){
    if(controller>3)return;
    char b[32];int n=snprintf(b,sizeof(b),"%u,%u,%u",controller,low,high);
    if(n>0 && n<(int)sizeof(b))packet('R',b,(size_t)n);
}
// Measurements reported by moonlight-common-c. Count a missing frame number
// separately from loss recovered by FEC or a frame skipped by the renderer.
static void metrics(void){
    RTP_VIDEO_STATS v={0};RTP_AUDIO_STATS a={0};
    uint32_t rtt=0,var=0;
    bool has_rtt=LiGetEstimatedRttInfo(&rtt,&var);
    LiGetRTPVideoStats(&v);LiGetRTPAudioStats(&a);
    char b[360];int n=snprintf(b,sizeof(b),
        "%d,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u",
        has_rtt?(int)rtt:-1,var,atomic_load(&last_host_latency),atomic_load(&submitted_frames),
        atomic_load(&lost_frames),v.byteCountReceived,v.packetCountVideo,v.packetCountFecRecovered,
        v.packetCountFecFailed,v.packetCountInvalid,a.byteCountReceived,a.packetCountAudio,
        atomic_load(&decoded_audio),atomic_load(&requested_idrs),v.packetCountOOS,
        a.packetCountFecRecovered,a.packetCountFecFailed,compat_skipped());
    if(n>0 && n<(int)sizeof(b)) packet('M',b,(size_t)n);
}
// Some virtual X360 buses expose a non-neutral canned report until
// they receive *changed* data after the first USB read is submitted.
// While a new pad is completely idle, nudge it by one raw count, then
// restore zero. Early writes may be lost during device enumeration.
// This bounded sequence never generates buttons, triggers or keystrokes.
static const unsigned prime_ms[]={165,5100,5150,5200,5250,5300,5650,6350};
enum { PRIME_WIDTH_MS=21 };
static struct prime_state { uint64_t at; unsigned step; bool restore; } prime[4];
static int service_idle_pads(uint64_t now){
    int sleep_ms=100;
    for(unsigned i=0;i<4;i++){
        struct prime_state *s=&prime[i];
        if(!s->at || !(controller_mask&(1U<<i))) continue;
        if(now>=s->at){
            LiSendMultiControllerEvent((uint8_t)i,controller_mask,0,0,0,s->restore?0:1,0,0,0);
            if(!s->restore){
                s->restore=true;
                s->at=now+PRIME_WIDTH_MS;
            } else if(++s->step<sizeof(prime_ms)/sizeof(*prime_ms)){
                s->restore=false;
                s->at=now+prime_ms[s->step]-prime_ms[s->step-1]-PRIME_WIDTH_MS;
            } else s->at=0;
        }
        if(s->at>now && s->at-now<(uint64_t)sleep_ms)sleep_ms=(int)(s->at-now);
    }
    return sleep_ms;
}
static void controller(unsigned index,unsigned mask,const uint8_t *p) {
    if(index>=4 || mask>15)return;
    // A single browser poll can add several controllers at once.
    // Announce every new slot once, even if player one moved first.
    unsigned arrivals=mask&~controller_mask;
    for(unsigned i=0;i<4;i++) if(arrivals&(1U<<i)){
        LiSendControllerArrivalEvent((uint8_t)i,(uint16_t)mask,LI_CTYPE_XBOX,0xf7ff,
                    LI_CCAP_ANALOG_TRIGGERS | LI_CCAP_RUMBLE);
    }
    controller_mask=(uint8_t)mask;
    fresh_pads=(uint8_t)((fresh_pads|arrivals)&mask);
    static const uint8_t idle[12]={0};
    for(unsigned i=0;i<4;i++)
        if(!(mask&(1U<<i))) prime[i].at=0;
    if(memcmp(p,idle,sizeof(idle)) || !(mask&(1U<<index))) {
        // Real input always wins, including during delayed enumeration.
        prime[index].at=0;
    } else if(fresh_pads&(1U<<index)){
        prime[index]=(struct prime_state){.at=LiGetMillis()+prime_ms[0]};
    }
    fresh_pads=(uint8_t)(fresh_pads&~(1U<<index));
    LiSendMultiControllerEvent((uint8_t)index,(uint16_t)mask,u16(p),p[2],p[3],
            (short)u16(p+4),(short)u16(p+6),(short)u16(p+8),(short)u16(p+10));
}
static void ended(int e){note('X',e);atomic_store(&done,1);}
static void quality(int n){note('N',n);}
static int16_t i16(const uint8_t *p){return (int16_t)(((unsigned)p[0]<<8)|p[1]);}
// Optional, local-only acknowledgement after controller dispatch. Never
// send the sample id to the PC. Skip it on a busy pipe instead of blocking
// input behind a large video frame. It carries no button or axis data.
static void input_sample(uint32_t id) {
    if (!id || id>0x7fffffff || atomic_load(&done) || pthread_mutex_trylock(&out_lock)) return;
    struct pollfd fd={.fd=outfd,.events=POLLOUT};
    if (poll(&fd,1,0)>0 && (fd.revents&POLLOUT)){
        uint8_t msg[20]={'U'};
        int n=snprintf((char *)msg+5,sizeof(msg)-5,"%u",id);
        if(n>0 && n<=10){
            uint32_t size=htonl((uint32_t)n);memcpy(msg+1,&size,4);
            if(transfer(outfd,msg,5+(size_t)n,1))atomic_store(&done,1);
        }
    }
    pthread_mutex_unlock(&out_lock);
}
static void native_report(void) {
    struct video_stats v;struct sound_stats a;struct pad_stats g;
    video_metrics(&v);sound_metrics(&a);pads_metrics(&g);
    char out[420];
    int n=snprintf(out,sizeof(out),
        "1,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,"
        "%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u",
        v.path,v.reason,v.hardware,v.software_gl,v.received,v.shown,v.skipped,
        v.bytes,v.last_us,v.decode_us,v.mean_us,v.p95_us,
        a.path,a.frames,a.queued,a.gaps,a.dropped,a.quantum,a.callbacks,
        g.devices,g.active,g.sent,g.last_us,g.peak_us,g.samples,g.mean_us);
    if(n>0 && n<(int)sizeof(out))packet('B',out,(size_t)n);
}

static void update_ui(const uint8_t *p,size_t n) {
    unsigned stride=p[0]==15?11:8,slots=0;
    if(n<5 || p[1]>15 || p[2]>2 || p[3]>100 || p[4]>MAX_HOLES || n!=5u+stride*p[4])return;
    struct layout cfg={.flags=p[1],.fit=p[2],.volume=p[3],.count=p[4]};
    for(unsigned i=0;i<cfg.count;i++) {
        const uint8_t *t=p+5+stride*i;
        if(stride==11) {
            unsigned slot=t[8],rev=u16(t+9);
            if(slot==255 && !rev) { /* explicit DOM hole */ }
            else if(slot>=MAX_HOLES || !rev || (slots&(1u<<slot)))return;
            else {
                slots|=1u<<slot;
                cfg.refs[i]=(struct tile_ref){rev,slot};
            }
        }
        struct rect r={u16(t),u16(t+2),u16(t+4),u16(t+6)};
        if(!r.w || !r.h || r.x+r.w>65535 || r.y+r.h>65535)return;
        cfg.holes[i]=r;
    }
    cfg.at=mono_us();
    ui=cfg;video_layout(&ui);
    bool audible=(cfg.flags&UI_AUDIBLE) && (cfg.flags&UI_VISIBLE);
    sound_set(audible,cfg.volume,cfg.at+LEASE_MS*1000u);
    if(audible && (native&NSOUND) && !sound_attempted) {
        sound_attempted=true;
        sound_start();
    }
}
static void input(const uint8_t *p,size_t n){
    if(!n)return;
    if((p[0]==6 || p[0]==10 || p[0]==12) && pads_owned())return;
    switch(p[0]){
    case 1: if(n==5) LiSendMousePositionEvent(i16(p+1),i16(p+3),32767,32767);break;
    case 2: if(n==3 && p[1]>=1 && p[1]<=5) LiSendMouseButtonEvent(p[2]?BUTTON_ACTION_PRESS:BUTTON_ACTION_RELEASE,p[1]);break;
    case 3: if(n==5) LiSendMouseMoveEvent(i16(p+1),i16(p+3));break;
    case 4: if(n==3) LiSendHighResScrollEvent(i16(p+1));break;
    case 5: if(n==4) LiSendKeyboardEvent((short)(0x8000|p[1]),p[2]?KEY_ACTION_DOWN:KEY_ACTION_UP,p[3]);break;
    case 6: if(n==13) controller(0,1,p+1);break;
    case 7: {
        uint64_t now=LiGetMillis();
        if(n==1&&(!last_idr||now-last_idr>=280)){last_idr=now;atomic_fetch_add(&requested_idrs,1);LiRequestIdrFrame();}
        break;
    }
    case 8: if(n>1 && n<=513) LiSendUtf8TextEvent((const char*)p+1,(unsigned)(n-1));break;
    case 9:
        if(n==10 && p[1]>=1 && p[1]<=4 && p[2]<10 && (LiGetHostFeatureFlags()&LI_FF_PEN_TOUCH_EVENTS))
            LiSendTouchEvent(p[1],p[2],u16(p+3)/65535.f,u16(p+5)/65535.f,
                             u16(p+7)/65535.f,p[9]/2550.f,p[9]/2550.f,LI_ROT_UNKNOWN);
        break;
    case 10: if(n==15)controller(p[1],p[2],p+3);break;
    case 12:
        if(n==19 && p[1]<4 && p[2]<=15){
            controller(p[1],p[2],p+3);
            input_sample(word(p+15));
        }
        break;
    case 11: if(n==3) LiSendHighResHScrollEvent(i16(p+1));break;
    case 13: case 15: if(native) update_ui(p,n);break;
    case 14: if((native&(NVIDEO_AUTO|NVIDEO_ON)) && video_active())tiles_receive(p,n);break;
    }
}
static int stream(void) {
    size_t n;uint8_t *s=receive('S',&n,3072);
    if(!s || n<=44)return 2;
    video_format=(int)word(s+40);
    if(video_format!=VIDEO_FORMAT_H264&&video_format!=VIDEO_FORMAT_H265&&video_format!=VIDEO_FORMAT_AV1_MAIN8)return 2;
    char *v[4]; size_t at=44;
    for(int i=0;i<4;i++){
        if(at>=n)return 2;
        v[i]=(char*)s+at;
        size_t k=strnlen(v[i],n-at);
        if(k>=n-at) return 2;
        at+=k+1;
    }
    SERVER_INFORMATION server;LiInitializeServerInformation(&server);
    server.address=v[0];server.serverInfoAppVersion=v[1];server.serverInfoGfeVersion=*v[2]?v[2]:NULL;
    server.rtspSessionUrl=*v[3]?v[3]:NULL;server.serverCodecModeSupport=(int)word(s+16);
    if(!server.serverCodecModeSupport)server.serverCodecModeSupport=SCM_H264;
    STREAM_CONFIGURATION conf;LiInitializeStreamConfiguration(&conf);
    conf.width=(int)word(s);conf.height=(int)word(s+4);conf.fps=(int)word(s+8);conf.bitrate=(int)word(s+12);
    // One hint follows the four terminated fields. Keep tunnel payloads
    // below typical overlay MTUs, including Tailscale over IPv6.
    if((at+1!=n && at+4!=n) || s[at]>1){free(s);return 2;}
    unsigned deadzone=13;
    if(at+4==n){
        native=s[at+2];deadzone=s[at+3];
        if(s[at+1]!=0x25 || (native&~31) || (native&3)==3 ||
           deadzone<3 || deadzone>32){free(s);return 2;}
        // 2.5.2 also ignores the legacy direct output bit at the worker.
        native &= ~NSOUND;
    }
    conf.packetSize=1024;conf.streamingRemotely=s[at]?STREAM_CFG_REMOTE:STREAM_CFG_AUTO;
    conf.audioConfiguration=AUDIO_CONFIGURATION_STEREO;conf.supportedVideoFormats=video_format;
    conf.clientRefreshRateX100=conf.fps*100;conf.colorSpace=COLORSPACE_REC_709;
    if(compatibility) {
        if(video_format==VIDEO_FORMAT_AV1_MAIN8 || conf.width>1920 || conf.height>(planar?1200:1080) || (conf.fps!=30 && (!planar || conf.fps!=60)) || !compat_init(packet,video_format==VIDEO_FORMAT_H265,planar)) {
            packet('Z',"",0);free(s);return 1;
        }
        // Request the same color matrix and range as the local JPEG renderer.
        if(!planar){conf.colorSpace=COLORSPACE_REC_601;conf.colorRange=COLOR_RANGE_FULL;}
    }
    if((native&3) && (video_format==VIDEO_FORMAT_H264 || video_format==VIDEO_FORMAT_H265) &&
       (!compatibility||planar)){
        // At the two lower presets the native software renderer is also
        // viable. On larger streams keep WebCodecs as the automatic
        // fallback unless it already needs our FFmpeg compatibility path.
        bool low_res=conf.width<=1280 && conf.height<=800;
        video_start(video_format==VIDEO_FORMAT_H265, (native&NVIDEO_ON)||compatibility||low_res,
                    conf.width,conf.height);
    }
    conf.encryptionFlags=ENCFLG_ALL;
    memcpy(conf.remoteInputAesKey,s+20,16);memcpy(conf.remoteInputAesIv,s+36,4);
    DECODER_RENDERER_CALLBACKS dr;LiInitializeVideoCallbacks(&dr);
    dr.setup=video_setup;dr.submitDecodeUnit=video_submit;
    AUDIO_RENDERER_CALLBACKS ar;LiInitializeAudioCallbacks(&ar);
    ar.init=audio_init;ar.cleanup=audio_cleanup;ar.decodeAndPlaySample=audio_play;
    CONNECTION_LISTENER_CALLBACKS cl;LiInitializeConnectionCallbacks(&cl);
    cl.stageStarting=stage;cl.stageFailed=stage_failed;cl.connectionStarted=started;cl.connectionTerminated=ended;cl.connectionStatusUpdate=quality;cl.rumble=rumble;
    int ret=LiStartConnection(&server,&conf,&cl,&dr,&ar,NULL,0,NULL,0);
    if(ret){note('F',ret);video_stop();if(compatibility)compat_destroy();free(s);return 1;}
    note('D',(int)LiGetHostFeatureFlags());
    if(native&NPAD)pads_start(deadzone,(native&NSWAP)!=0,controller);
    uint64_t next=LiGetMillis()+900, status_at=0, no_lease_since=mono_us();
    while(!atomic_load(&done)){
        uint64_t now=LiGetMillis();
        if(now>=next){metrics();next=now+1000;}
        uint64_t tick=mono_us();
        bool awake=has_lease(tick);
        if(awake)no_lease_since=tick;
        if(native && tick>no_lease_since+3000000)break;
        unsigned timeout=(unsigned)service_idle_pads(now);
        struct pollfd fd[1+MAX_PADS]={{.fd=0,.events=POLLIN}};
        int count=0;
        if(native){
            if(native&NSOUND)sound_tick();
            if(native&NPAD){
                count=pads_prepare(fd+1,awake && (ui.flags&UI_INPUT));
                // Allow the host to enumerate exactly one controller before
                // a button is pressed. Only actual input claims ownership.
                if(count && !(controller_mask&1)){
                    static const uint8_t idle[12]={0};
                    controller(0,1,idle);
                }
            }
            if(tick>=status_at){native_report();status_at=tick+145000;}
            if(timeout>40)timeout=40;
        }
        int k=poll(fd,1+count,(int)timeout);
        if(k<0 && errno==EINTR)continue;
        if(k<0 || (fd[0].revents&(POLLERR|POLLHUP|POLLNVAL)))break;
        if(fd[0].revents&POLLIN){
            uint8_t *cmd=receive('I',&n,16400);
            if(!cmd || !n){free(cmd);break;}
            input(cmd,n);free(cmd);
        }
        if(k>0 && count && has_lease(mono_us()) && (ui.flags&UI_INPUT))
            pads_process(fd+1,count);
    }
    // Sunshine can keep its Desktop session alive after disconnect.
    // Withdraw even an idle slot before Moonlight drains its input queue.
    // Otherwise a pad unplugged during the quit dialog may stay attached.
    if(native&NPAD)pads_stop();
    if(controller_mask){
        for(unsigned i=0;i<4;i++) if(controller_mask&(1u<<i))
            LiSendMultiControllerEvent((uint8_t)i,0,0,0,0,0,0,0,0);
        controller_mask=0;
    }
    sound_set(false,0,0);
    struct layout off={0};video_layout(&off);
    LiStopConnection();
    video_stop();sound_stop();
    if(compatibility)compat_destroy();
    free(s);return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 2;
    if(!strcmp(argv[1],"--version")){puts("moonlight-core 2.5.2 / b9260364");return 0;}
    planar=!strcmp(argv[1],"--check-planar") || !strcmp(argv[1],"--check-planar-hevc");
    if(planar || !strcmp(argv[1],"--check-compat") || !strcmp(argv[1],"--check-hevc")){
        if(!compat_init(NULL,!strcmp(argv[1],"--check-hevc") || !strcmp(argv[1],"--check-planar-hevc"),planar))return 1;
        compat_destroy();return 0;
    }
    signal(SIGPIPE,SIG_IGN);
    if(prctl(PR_SET_PDEATHSIG,SIGTERM) || getppid()==1)return 2;
    outfd=dup(1);if(outfd<0||dup2(2,1)<0)return 2;
    if(!strcmp(argv[1],"--pair"))return pair();
    planar=!strcmp(argv[1],"--stream-planar");
    if(planar || !strcmp(argv[1],"--stream-compat")){compatibility=true;return stream();}
    if(!strcmp(argv[1],"--stream"))return stream();
    return 2;
}
