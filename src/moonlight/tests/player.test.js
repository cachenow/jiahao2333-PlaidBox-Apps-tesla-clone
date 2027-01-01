// SPDX-License-Identifier: AGPL-3.0-or-later
// Run with Node 20+. No network or desktop, only the player's framing logic.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const assert = require('node:assert/strict');
const source = fs.readFileSync(path.join(__dirname,'../../../apps/moonlight.stream/http/stream.js'),'utf8');
function harness(){
 const time = { now: 1000 }, requests=[], frames=[];
 const window={},timers=new Map();let handle=0;
 const ctx=vm.createContext({setInterval:(cb,ms)=>{timers.set(++handle,{cb,ms});return handle},clearInterval:id=>timers.delete(id),window,document:{hidden:false},ML:require('../../../apps/moonlight.stream/http/model.js'),Blob,createImageBitmap:(blob)=>window.bitmap(blob),performance:{now:()=>time.now},EncodedVideoChunk:class{constructor(chunk){Object.assign(this,chunk)}}});
 vm.runInContext(source,ctx);
 const player=Object.create(window.MoonPlayer.prototype);
 const decoder={state:'configured',decodeQueueSize:0,decode:chunk=>frames.push(chunk.type)};
 Object.assign(player,{settings:{fps:60},decoder,bytes:0,rx:0,skips:0,sync:false,codec:'avc1.640028',send:data=>requests.push(data[0])});
 function emit(seq,key=false) {
  const arr=new Uint8Array(14);
  arr[0]=86;arr[1]=Number(key);
  new DataView(arr.buffer).setUint32(2,seq);
  arr.set([0,0,0,1,0x67,0x64,0,0x28],6);
  player.packet(arr.buffer);
 }
 return {player,decoder,time,requests,frames,emit,window,timers};
}
test('recover after two gaps less than 500 ms apart',()=>{
 const {emit,requests,frames,time}=harness();
 emit(1,true);emit(3);emit(4,true);
 time.now+=80;emit(6);emit(7);
 assert.deepEqual(requests,[7]);
 time.now+=435;emit(8);
 assert.deepEqual(requests,[7,7]);
 emit(9,true);emit(10);
 assert.deepEqual(frames,['key','key','key','delta']);
});
test('an overloaded renderer waits for the decoder to drain, then requests one IDR',()=>{
 const {emit,requests,frames,decoder}=harness();
 emit(1,true);decoder.decodeQueueSize=16;emit(2);emit(3);
 assert.deepEqual(requests,[]);
 decoder.decodeQueueSize=0;emit(4);
 assert.deepEqual(requests,[7]);
 emit(5,true);emit(6);
 assert.deepEqual(frames,['key','key','delta']);
});
test('frame counter may wrap at 32 bits',()=>{
 const {emit,requests,frames}=harness();
 emit(0xffffffff,true);emit(0);
 assert.deepEqual(requests,[]);assert.deepEqual(frames,['key','delta']);
});
test('local compatibility frames keep the latest pending image only',()=>{
 const {player}=harness();player.settings.compat=true;player.inflight=2;
 const packet=(n)=>Uint8Array.from([74,0,0,0,n,255,216,255,217]).buffer;
 player.packet(packet(12));const last=packet(11);player.packet(last);
 assert.equal(player.bytes,23);assert.equal(player.skips,1);assert.equal(player.pendingFrame,last);
});
test('JPEG presentation uses a VideoFrame and always releases its decoder',async()=>{
 const {player,window}=harness();
 let closed=0;
 const output={format:'I420'};
 window.ImageDecoder=class{
  constructor(opts){
   assert.deepEqual(Array.from(opts.data),[255,216,255,217]);
   assert.equal(opts.type,'image/jpeg');
  }
  async decode(){return {image:output}}
  close(){closed++}
 };
 player.directJpeg=true;
 const image=await player.compatImage(Uint8Array.from([74,0,0,0,2,255,216,255,217]).buffer);
 assert.equal(image,output);
 assert.equal(closed,1);
 assert.ok(player.directJpeg);
});
test('a failed image decoder switches the same frame and subsequent frames to bitmap',async()=>{
 const {player,window}=harness();
 let closed=0,stopped=0,bitmaps=0;
 window.ImageDecoder=class{
  async decode(){throw Error('unsupported')}
  close(){closed++}
 };
 window.bitmap=async blob=>{
  assert.equal(blob.type,'image/jpeg');assert.equal(blob.size,4);
  bitmaps++;
  return 'bitmap';
 };
 player.presentation={stop:()=>{stopped++}};
 player.composited=5;
 player.directJpeg=true;
 const packet=Uint8Array.from([74,0,0,0,8,255,216,255,217]).buffer;
 for(let i=0;i<2;i++)assert.equal(await player.compatImage(packet),'bitmap');
 assert.equal(closed,1);assert.equal(stopped,1);assert.equal(bitmaps,2);
 assert.equal(player.presentation,null);assert.equal(player.composited,0);
 assert.equal(player.directJpeg,false);
});
test('I420 planes contain only aligned active samples and retain the network byte count',()=>{
 const {player,window}=harness();
 player.planar=true;player.settings.compat=true;
 const samples=[];
 window.VideoFrame=class{constructor(data,init){samples.push([Array.from(data),init])}};
 player.draw=()=>{};
 const packet=new Uint8Array(22);
 packet.set([89,0,0,0,73,0,2,0,2,1,1,0,0,0,0,0,1,2,3,4,5,6]);
 player.packet(packet.buffer);
 assert.equal(player.rx,1);assert.equal(player.bytes,73);
 assert.deepEqual(samples[0][0],[1,2,3,4,5,6]);
 const init=samples[0][1];
 assert.equal(init.colorSpace.matrix,'bt709');assert.equal(init.colorSpace.fullRange,true);
 assert.equal(init.timestamp,1000000);assert.equal(init.format,'I420');
 player.packet(packet.buffer.slice(0,-1));
 packet[6]=1;player.packet(packet.buffer);
 packet[6]=4;player.packet(packet.buffer);
 packet[6]=2;packet[8]=0;player.packet(packet.buffer);
 packet[8]=2;packet[9]=3;player.packet(packet.buffer);
 packet[9]=0;packet[10]=2;player.packet(packet.buffer);
 assert.equal(player.rx,1);assert.equal(samples.length,1);
});

test('I420 local lossless blocks preserve all samples and transfer their own buffer',()=>{
 const {player,window}=harness();
 player.planar=true;player.settings.compat=true;
 let pixels,info;
 window.VideoFrame=class{constructor(data,init){pixels=data;info=init}};
 player.draw=()=>{};
 // width 8, height 2, three literal bytes, a 16-byte overlapping match, five literals.
 const packet=Uint8Array.from([89,0,0,0,47,0,8,0,2,0,1,1,0,0,0,0,0x3c,9,8,7,3,0,0x50,1,2,3,4,5]);
 player.packet(packet.buffer);
 assert.equal(player.rx,1);assert.equal(player.bytes,47);
 assert.equal(info.transfer[0],pixels.buffer);
 assert.deepEqual(Array.from(pixels),[9,8,7,9,8,7,9,8,7,9,8,7,9,8,7,9,8,7,9,1,2,3,4,5]);
 for(let i=0;i<packet.length;i++)player.packet(packet.buffer.slice(0,i));
 for(const [index,v] of [[11,2],[12,1],[16,0x3d],[16,0x3b],[20,0],[20,7],[21,1],[22,0x40],[22,0x60]]){
  const wrong=packet.slice();wrong[index]=v;player.packet(wrong.buffer);
 }
 assert.equal(player.rx,1);assert.equal(player.bytes,47);
});
test('overlapping LZ4 matches, long lengths and invalid output limits',()=>{
 const ctx=vm.createContext({window:{}});vm.runInContext(source,ctx);
 const unpack=(src,n)=>ctx.unpackPlanes(Uint8Array.from(src),n);
 for(const k of [1,2,4,7,15,70,100,126]){
  const literal=Array.from({length:k},(_,x)=>x);
  const prefix=k<15?[k*16+15]:[255,k-15];
  const frame=[...prefix,...literal,k,0,255,255,15,0x50,1,2,3,4,5];
  const dst=unpack(frame,k+19+510+15+5);
  assert.deepEqual(Array.from(dst),[...Array.from({length:k+544},(_,i)=>i%k),1,2,3,4,5]);
 }
 for(const bad of [[255],[255,255],[31,1,1,0,255],[31,1,1,0],[0,0,0],[0,1,2],[16,1,1],[32,0]]){
  assert.equal(unpack(bad,1024),null);
 }
 for(const n of [-1,0,Infinity,4.5,1920*1200*1.5+1])assert.equal(unpack([0],n),null);
});

function delayedResume(){
 const {player:p,time}=harness(),pending=[];
 time.now=4030;
 const state={stops:0,alerts:0};
 Object.assign(p,{live:true,muted:false,disposed:false,context:{
  state:'suspended',suspend(){state.stops++;this.state='suspended';return Promise.resolve()},
  resume(){return new Promise((resolve,reject)=>pending.push({resolve,reject}))}
 },settings:{volume:70},frames:100,rx:100,bytes:5000,
 begin:{at:10},lastFrame:4000,samples:[{at:3400,frames:84,rx:84,bytes:4000}],
 snapshot(at){return {at,frames:this.frames,bytes:this.bytes,rx:this.rx}},
 updateStats(){},renderTools(){},toast(){state.alerts++}});
 return {p,state,time,pending};
}
test('a stats tick cannot cancel an audio resume',async()=>{
 const {p,state,pending}=delayedResume();
 p.initAudio();p.tick();
 assert.ok(!p.muted);assert.equal(state.stops,0);
 p.context.state='running';pending[0].resolve();await Promise.resolve();
 assert.equal(p.audioResume,null);assert.equal(state.alerts,0);
});
test('a stale rejection cannot override a new audio request',async()=>{
 const {p,state,pending}=delayedResume();
 p.initAudio();p.muted=true;p.silence();p.muted=false;p.initAudio();
 pending[0].reject(new Error('old intent'));await Promise.resolve();
 assert.ok(!p.muted);assert.equal(state.alerts,0);
 p.context.state='running';pending[1].resolve();await Promise.resolve();
 assert.equal(p.audioResume,null);
});
test('a failed or stalled audio activation leaves a visible retry',async()=>{
 const {p,state,pending,time}=delayedResume();
 p.initAudio();pending[0].reject(new Error('blocked'));await Promise.resolve();
 assert.ok(p.muted);assert.equal(state.alerts,1);
 p.muted=false;p.initAudio();time.now+=2600;p.tick();
 assert.ok(p.muted);assert.equal(state.alerts,2);
 pending[1].resolve();await Promise.resolve();assert.ok(p.muted);
});
test('Web Audio resumes in the user gesture, honors mute during loading and recovers a broken worklet',async()=>{
 const window={},routes=[],started=[];
 let moduleReady,options,resumes=0,clears=0;
 class AudioContext{
  constructor({sampleRate,latencyHint}){
   this.sampleRate=sampleRate;this.latencyHint=latencyHint;this.currentTime=1;
   this.audioWorklet={addModule:()=>new Promise(resolve=>{moduleReady=resolve})};
  }
  createGain(){return {gain:{value:0},connect(){}}}
  resume(){resumes++;this.state='running';return Promise.resolve()}
  suspend(){this.state='suspended';return Promise.resolve()}
  createBuffer(ch,n,rate){return {getChannelData:()=>new Float32Array(n),duration:n/rate}}
  createBufferSource(){return {connect(){},start:t=>started.push(t),stop(){}}}
 }
 class AudioWorkletNode{
  constructor(_,name,opts){
   options=opts;this.name=name;
   this.port={postMessage:data=>{if(data==='clear')clears++},close(){}};
  }
  connect(){} disconnect(){this.disconnected=true}
 }
 class MessageChannel{constructor(){this.port1={};this.port2={}}}
 vm.runInNewContext(source,{window,AudioContext,AudioWorkletNode,MessageChannel,performance:{now:()=>0}});
 const p=Object.assign(Object.create(window.MoonPlayer.prototype),{
  settings:{volume:37,lowLatency:true},muted:false,recvAudio:0,nativeRequest:{nativeAudio:true},
  transport:{route(port,muted){routes.push([!!port,muted]);return true}}
 });
 p.initAudio();
 assert.equal(resumes,1);assert.equal(p.gain.gain.value,.37);assert.equal(p.context.sampleRate,48000);
 assert.deepEqual(routes,[[false,false]]);
 p.muted=true;p.silence();
 moduleReady();await Promise.resolve();
 assert.equal(options.processorOptions.lowLatency,true);
 assert.equal(p.gain.gain.value,0);assert.equal(p.routed,false);
 assert.deepEqual(routes.at(-1),[false,true]);
 p.muted=false;p.initAudio();await Promise.resolve();
 const sink=p.worklet,packet=Uint8Array.of(65,0,1,0,1).buffer;
 assert.equal(p.routed,true);assert.equal(p.gain.gain.value,.37);
 assert.equal(sink.name,'moon-sink');assert.deepEqual(routes.at(-1),[true,false]);
 p.muted=true;p.silence();assert.equal(clears,1);
 p.muted=false;p.initAudio();await Promise.resolve();
 sink.port.onmessage({data:{packets:42,direct:true}});assert.equal(p.recvAudio,42);
 sink.onprocessorerror();assert.equal(p.routed,false);assert.equal(sink.disconnected,true);
 assert.equal(p.worklet,null);assert.deepEqual(routes.at(-1),[false,false]);
 p.packet(packet);assert.deepEqual(started,[1.03]);
 sink.port.onmessage({data:{packets:500,direct:true}});assert.equal(p.recvAudio,43);
 p.muted=true;p.silence();p.packet(packet);assert.deepEqual(started,[1.03]);
});

test('low latency skips only obsolete presentation and releases every frame',()=>{
 const {player,time}=harness();
 let closed=0,drawn=0;
 Object.assign(player,{settings:{lowLatency:true,fps:60},live:true,frames:0,lastFrame:995,newestStamp:990000,
  ctx:{drawImage(){drawn++}},screen:{width:1280,height:720},totalDecodeMs:0,decodeCount:0});
 function draw(ms){player.draw({timestamp:ms*1000,width:1280,height:720,close(){closed++}},ms)}
 draw(960);draw(972);assert.equal(drawn,0);
 draw(990);assert.equal(drawn,1);
 time.now+=50;player.newestStamp=1050000;draw(996);assert.equal(drawn,2);
 player.settings.lowLatency=false;draw(999);assert.equal(drawn,3);
 player.disposed=true;draw(1050);assert.equal(drawn,3);
 assert.equal(closed,6);assert.equal(player.obsolete,2);
});
test('low latency bounds backlog, requests sync without discarding a fresh keyframe',()=>{
 const {player,decoder,emit,requests,frames}=harness();
 player.settings.lowLatency=true;emit(1,true);
 decoder.decodeQueueSize=10;emit(2);assert.equal(player.sync,false);
 player.begin={at:1};player.live=true;
 decoder.decodeQueueSize=7;emit(3);assert.equal(player.sync,false);
 decoder.decodeQueueSize=4;emit(4);assert.equal(player.sync,false);
 decoder.decodeQueueSize=16;emit(5);assert.equal(player.sync,true);
 decoder.decodeQueueSize=1;emit(6);assert.deepEqual(requests,[7]);
 emit(7,true);emit(8);assert.equal(player.sync,false);
 assert.deepEqual(frames,['key','delta','delta','delta','key','delta']);
});
test('pad timing samples the original event once and ignores stale responses',()=>{
 const {player,time}=harness(),sent=[];
 player.live=true;player.settings.lowLatency=true;player.send=q=>sent.push(Array.from(q));
 const raw=[10,0,1,16,1,...Array(10).fill(0)];
 player.sendPad(raw);assert.deepEqual(sent[0],[12,...raw.slice(1),0,0,0,1]);
 time.now+=3;player.stage('U','2');assert.equal(player.padMs,undefined);
 player.stage('U','1');assert.equal(player.padMs,3);
 time.now+=20;player.stage('U','1');player.sendPad(raw);assert.deepEqual(sent[1],raw);
 time.now+=500;player.sendPad(raw);time.now+=8;player.stage('U','2');
 assert.equal(player.padMax,8);assert.equal(sent.length,3);
 time.now+=500;player.sendPad(raw);time.now+=5100;player.stage('U','3');
 assert.equal(player.padMs,8);player.disposed=true;player.sendPad(raw);assert.equal(sent.length,4);
});
test('recent missing frame numbers are independent from cumulative gaps and FEC',()=>{
 const {player}=harness();
 const metric=(r,g)=>player.stage('M',[51,11,18,r,g,0,12,23,0,0,0,0,0,0,0,0,0,0].join(','));
 metric(5555,890);assert.equal(player.lossWindow,null);
 metric(5612,893);assert.equal(player.lossWindow.missed,3);assert.equal(player.lossWindow.percent,5);
 metric(5672,893);assert.equal(player.lossWindow.percent,0);
 metric(0,0);assert.equal(player.lossWindow,null);
});
test('interactive mode tolerates warmup and brief spikes but bounds sustained decode pressure',()=>{
 const {player,decoder,time,emit}=harness();
 player.settings.lowLatency=true;emit(1,true);
 player.live=true;player.begin={at:time.now};
 decoder.decodeQueueSize=12;emit(2);time.now+=300;emit(3);
 assert.equal(player.sync,false);
 time.now+=340;emit(4);time.now+=88;emit(5);assert.equal(player.sync,false);
 time.now+=16;emit(6);assert.equal(player.sync,true);
 emit(7,true);assert.equal(player.sync,false);assert.equal(player.pressureSince,null);
});

function statusPacket(changes={}){
 const fields=[1,0,1,0,0,0,0,0,0,0,0,0,0,1,0,0,0,0,0,0,0,0,0,0,0,0,0];
 for(const [k,v] of Object.entries(changes))fields[Number(k)]=v;
 return fields.join(',');
}
test('legacy native telemetry cannot mute, re-open or falsely count Web Audio playback',async()=>{
 const {p,pending,state}=delayedResume();
 p.recvAudio=0;p.gain={gain:{value:0}};p.nativeRequest={nativeAudio:true};
 p.initAudio();
 assert.equal(p.gain.gain.value,.7);
 p.context.state='running';pending[0].resolve();await Promise.resolve();
 p.nativeStage(statusPacket({13:2,14:512,18:2048}));
 assert.equal(state.stops,0);assert.equal(state.alerts,0);assert.equal(p.recvAudio,0);
 const pcm=[];p.worklet={port:{postMessage:b=>pcm.push(b)}};
 const packet=Uint8Array.of(65,10,11,12,13).buffer;
 p.packet(packet);
 assert.equal(p.recvAudio,1);assert.deepEqual([...new Uint8Array(pcm[0])],[10,11,12,13]);
 p.nativeStage(statusPacket({13:5}));p.nativeStage(statusPacket({13:5}));
 assert.equal(pending.length,1);
 assert.equal(p.gain.gain.value,.7);assert.equal(p.muted,false);
});
test('a muted session distinguishes host audio packets from active audio output',()=>{
 const {player:p}=harness();
 Object.assign(p,{muted:true,recvAudio:0,frames:8,begin:{at:0,frames:0,rx:0,bytes:0},
  lastFrame:1000,screen:{width:1280,height:720},network:{audioPackets:122}});
 assert.equal(p.report().audio,122);
 assert.equal(p.report().audioPath,null);
 p.network.audioPackets=0;
 assert.equal(p.report().audio,0);
});
test('native status counts frames once, respects fallback and waits for an active input owner',()=>{
 const {player:p}=harness();
 let presented=0,web=0,resets=0;
 Object.assign(p,{updateStats(){},rendered(k){presented+=k},controls:{last:{clear(){resets++}},gamepad(){web++}},muted:true});
 p.nativeStage(statusPacket({1:9,5:4,6:3,7:1,8:4200,20:2}));
 assert.equal(resets,0);
 p.nativeStage(statusPacket({1:9,5:4,6:3,7:1,8:4200,20:2,21:1}));
 assert.equal(resets,1);assert.equal(web,0);
 p.nativeStage(statusPacket({1:9,5:7,6:6,7:1,8:5400,20:2,21:1}));
 assert.equal(p.rx,7);assert.equal(p.bytes,5400);assert.equal(p.skips,1);assert.equal(presented,6);
 p.nativeStage(statusPacket({1:0,2:8,5:7,6:6,7:1,8:5400}));
 assert.equal(web,1);assert.equal(resets,2);assert.equal(p.displayLabels().decodeLabel,'WebCodecs');
 p.disposed=true;
 p.nativeStage(statusPacket({1:1,3:12,5:12,6:12,20:1,21:1}));
 assert.equal(presented,6);assert.equal(resets,2);
});

test('the browser sleeps between vibration scans while evdev owns the pad',()=>{
 const {player:p,timers}=harness();
 Object.assign(p,{updateStats(){},controls:{last:new Map(),gamepad(){}},muted:true});
 Object.assign(p.settings,{gamepad:true,rumble:true,lowLatency:true});
 const periods=()=>Array.from(timers.values(),t=>t.ms);
 p.schedulePads();
 assert.deepEqual(periods(),[4]);
 p.nativeStage(statusPacket({20:2,21:1}));
 assert.deepEqual(periods(),[350]);
 p.nativeStage(statusPacket({20:1,21:1}));
 assert.deepEqual(periods(),[350]);
 p.settings.rumble=false;
 p.schedulePads();assert.deepEqual(periods(),[]);
 p.nativeStage(statusPacket({20:1,21:0}));
 assert.deepEqual(periods(),[4]);
 p.settings.lowLatency=false;
 p.schedulePads();assert.deepEqual(periods(),[16]);
});
