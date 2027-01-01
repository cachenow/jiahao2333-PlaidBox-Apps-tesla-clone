// SPDX-License-Identifier: AGPL-3.0-only
const test=require('node:test');
const assert=require('node:assert/strict');
const ML=require('../../../apps/moonlight.stream/http/model.js');

test('2.4 preferences retain their meaning, with single-player and media preferences independent',()=>{
 const p=ML.normalize({language:'en',padSource:'auto',volume:31,decoder:'browser'});
 assert.equal(p.volume,31);
 assert.deepEqual(ML.nativeOptions(p),{nativeVideo:0,nativeAudio:false,nativePad:true,padDeadzone:13,padSwap:false});
 for(const pad of [{padMode:'multi'},{gamepad:false},{nativePad:false},{padSource:'2'}]){
  assert.equal(ML.nativeOptions({...p,...pad}).nativePad,false);
 }
 assert.equal(ML.nativeOptions({...p,nativeAudio:false}).nativeAudio,false);
});
test('legacy audio requests migrate to Web Audio without changing the renderer, pad, mute or volume',()=>{
 assert.equal(ML.defaults.nativeAudio,false);
 for(const old of [true,false,undefined,'true',1]){
  const legacy={nativeAudio:old,decoder:'native',codec:'hevc',lowLatency:false,volume:41,keepAudio:false,audio:false};
  const p=ML.selectMode(legacy,{hevc:true,planar:true},{hevc:true});
  assert.equal(p.nativeAudio,false);
  assert.equal(p.lowLatency,false);assert.equal(p.audio,false);assert.equal(p.keepAudio,false);
  assert.equal(p.volume,41);
  assert.deepEqual(ML.nativeOptions(p),{nativeVideo:2,nativeAudio:false,nativePad:true,padDeadzone:13,padSwap:false});
  assert.equal(ML.nativeOptions(legacy).nativeAudio,false);
 }
});
test('only supported codecs request a native video path and fallback geometry remains usable',()=>{
 const choose=(x,caps={h264:true,hevc:true,av1:true,planar:true})=>ML.selectMode(x,caps,{hevc:true,av1:true});
 const path=(x,caps)=>ML.nativeOptions(choose(x,caps)).nativeVideo;
 assert.equal(path({}),1);
 assert.equal(path({decoder:'native',codec:'hevc'}),2);
 assert.equal(path({decoder:'native',codec:'h264'},{planar:true}),2);
 assert.equal(path({decoder:'native',codec:'h264'},{planar:false}),0);
 assert.equal(choose({decoder:'native',codec:'av1'}).codec,'h264');
 assert.equal(path({decoder:'compat'}),0);
 assert.equal(path({codec:'av1'}),0);
 assert.equal(path({decoder:'browser'}),0);
});
test('layout lease clips client-relative overlays, caps rectangle counts, handles hidden windows',()=>{
 const r={left:-2,top:-3,right:1919,bottom:1201,width:1921,height:1204};
 assert.deepEqual([...ML.layoutPacket(31,'cover',151,1920,1200,[r])],[13,15,1,100,1,0,0,0,0,255,255,255,255]);
 assert.deepEqual([...ML.layoutPacket(1,'fill',20,0,0,[r])],[13,0,2,20,0]);
 assert.deepEqual([...ML.layoutPacket(0,'contain',-1,1920,1200,[r])],[13,0,0,0,0]);
 assert.equal(ML.layoutPacket(1,'contain',55,100,100,Array(50).fill(r)).length,197);
 assert.equal(ML.layoutPacket(1,'cover',35,100,100,[{...r,left:180,right:310}])[4],0);
});
const record=[1,1,0,99,0,100,99,1,120034,1365,820,1635,2039,2,4800,240,2,0,512,81,1,1,13,75,160,10,85];
test('native diagnostics label only actual hardware frames and never add unrelated intervals',()=>{
 const n=ML.nativeMetrics(record.join(','));
 assert.equal(n.shown,99);
 assert.equal(n.evMean,85);
 assert.equal(n.quantum,512);
 assert.equal(n.p95,2039);
 assert.deepEqual(ML.nativeLabels(n),{decodeLabel:'VA-API',outputLabel:'EGL · DMA-BUF'});
 assert.deepEqual(ML.nativeLabels({...n,hwFrames:0,video:7}),{decodeLabel:'FFmpeg CPU',outputLabel:'X11'});
 assert.deepEqual(ML.nativeLabels({...n,video:8}),{decodeLabel:'VA-API',outputLabel:'X11 · XRender'});
 assert.deepEqual(ML.nativeLabels({...n,video:9}),{decodeLabel:'FFmpeg CPU',outputLabel:'X11 · XRender'});
 assert.equal(ML.nativeLabels({...n,video:0}),null);
 for(const [i,x] of [[0,2],[1,10],[2,10],[4,2],[5,67],[7,4294967296],[8,-1],[13,6],[20,5],[21,2]]){
    const copy=record.slice();copy[i]=x;
    assert.equal(ML.nativeMetrics(copy.join(',')),null);
 }
 for(const raw of [record,undefined,'',record.join(',')+',1',record.slice(0,26).join(','),'1,'.repeat(300)+'1'])
   assert.equal(ML.nativeMetrics(raw),null);
});
