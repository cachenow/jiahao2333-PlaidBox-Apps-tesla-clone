// SPDX-License-Identifier: AGPL-3.0-or-later
'use strict';
const test=require('node:test'),assert=require('node:assert/strict');
const fs=require('node:fs'),path=require('node:path'),vm=require('node:vm');
const ML=require('../../../apps/moonlight.stream/http/model.js');
const src=name=>fs.readFileSync(path.join(__dirname,'../../../apps/moonlight.stream/http',name),'utf8');
function setup(overrides={}){
 const window={},requests=[],pads=[],time={now:100};
 const canvas={width:1280,height:720,clientWidth:1920,focus(){},setPointerCapture(){},hasPointerCapture(){return false},
   getBoundingClientRect(){return {left:0,top:0,width:1920,height:1200}}};
 const node={open:false,hidden:true,style:{setProperty(){}}};
 const doc={hidden:false,querySelectorAll:()=>[],querySelector:id=>id==='#screen'?canvas:node};
 const timers=new Map();let serial=0;
 const env=vm.createContext({setTimeout(fn,ms){timers.set(++serial,{fn,ms});return serial},clearTimeout(n){timers.delete(n)},window,ML:{...ML,pads:()=>pads},document:doc,performance:{now:()=>time.now}});
 vm.runInContext(src('controls.js'),env);
 const Controls=window.StreamControls;
 Controls.prototype.events=()=>{};
 const p={live:true,fit:'contain',screen:canvas,settings:{...ML.defaults,...overrides},send:q=>requests.push(Array.from(q)),
  renderTools(){},isRibbon(){return !!this.visible},ribbon(v){this.visible=v},toast(){}};
 const controls=new Controls(p);
 function event(type,x=960,y=600,id=0,mode='touch'){
  controls.pointer({pointerId:id,pointerType:mode,type,clientX:x,clientY:y,button:0,preventDefault(){}});
 }
 return {p,controls,doc,node,event,requests,pads,time,timers};
}
test('screen touch ignores bars, maps absolute coordinates and releases on focus loss',()=>{
 const {controls,event,requests,p}=setup();
 event('pointerdown',700,25);assert.equal(requests.length,0);
 event('pointerdown');event('pointerdown',500,700,2);
 assert.deepEqual(requests,[[1,63,255,63,255],[2,1,1]]);
 event('pointermove',2099,1416);
 assert.deepEqual(requests.at(-1),[1,127,254,127,254]);
 controls.releaseAll();assert.deepEqual(requests.at(-1),[2,1,0]);
 assert.equal(controls.pointers.size,0);
 p.visible=true;event('pointerdown');assert.equal(p.visible,false);
 assert.equal(requests.length,4);
});
test('trackpad short tap, long press, movement, dual finger scroll and cleanup',()=>{
 const {event,time,requests}=setup({mode:'pad'});
 event('pointerdown');event('pointerup');assert.deepEqual(requests.splice(0),[[2,1,1],[2,1,0]]);
 event('pointerdown');time.now+=700;event('pointerup');
 assert.deepEqual(requests.splice(0),[[2,3,1],[2,3,0]]);
 event('pointerdown');event('pointermove',1000,590);event('pointerup');
 assert.deepEqual(requests.splice(0),[[3,0,52,255,243]]);
 event('pointerdown');event('pointerdown',400,200,1);
 event('pointermove',960,631);event('pointerup');event('pointerup',400,200,1);
 assert.deepEqual(requests.splice(0),[[4,255,163]]);
 event('pointerdown');event('pointercancel');assert.equal(requests.length,0);
});
test('host native touch support, two concurrent IDs and cancellations',()=>{
 const {controls,event,requests}=setup({mode:'native'});
 assert.equal(controls.mode,'direct');controls.features(1);assert.equal(controls.mode,'native');
 event('pointerdown',280,181,21);event('pointerdown',430,202,42);
 event('pointermove',640,300,42);event('pointerup',321,192,21);controls.cancelPointers();
 assert.deepEqual(requests.map(p=>p.slice(0,3)),[[9,1,0],[9,1,1],[9,3,1],[9,2,0],[9,4,1]]);
 assert.ok(requests.every(p=>p.length===10));assert.equal(requests.at(-1)[7],0);
});
function pad(index){
 return {index,axes:[0,.02,-1,1],buttons:Array.from({length:17},(_,i)=>({pressed:i===0||i===12,value:i===7?1:0}))};
}
test('four stable controller slots, mapping, stick deadzone, duplicate suppression and held-button release',()=>{
 const {controls,requests,pads,p}=setup({swapAB:true,padMode:'multi'});
 pads.push(pad(0),pad(1),pad(4),pad(5));controls.gamepad();
 assert.equal(requests.length,4);
 assert.deepEqual(requests[1],[10,1,15,32,1,0,255,0,0,0,0,128,1,128,1]);
 controls.gamepad();assert.equal(requests.length,4);
 pads.splice(1,1);controls.gamepad();
 assert.equal(controls.devices[2].index,4);assert.equal(controls.activeMask,13);
 assert.deepEqual(requests.find(el=>el[1]===1&&el[2]===13),[10,1,13,...Array(12).fill(0)]);
 p.visible=true;controls.releaseAll();
 const n=requests.length;controls.gamepad();assert.equal(requests.length,n);
 assert.deepEqual(requests.at(-1).slice(3),Array(12).fill(0));
});
test('screen controller and keyboard share idempotent release semantics',()=>{
 const {controls,requests}=setup({onScreen:true});
 controls.game.set(1,4096);controls.game.set(2,'LT');controls.sticks[0]=1;controls.axes=[32767,-32767,0,0];controls.dispatchPads();
 assert.deepEqual(requests[0],[10,0,1,16,0,255,0,127,255,128,1,0,0,0,0]);
 controls.key(65,true);controls.key(65,true);controls.releaseAll();controls.releaseAll();
 assert.deepEqual(requests.slice(1,3),[[5,65,1,0],[5,65,0,0]]);
 assert.deepEqual(requests.at(-1),[10,0,1,...Array(12).fill(0)]);assert.equal(requests.length,4);
});
function sink(fast=false){
 let Node;
 const ctx=vm.createContext({AudioWorkletProcessor:class{constructor(){this.port={}}},registerProcessor:(name,impl)=>{assert.equal(name,'moon-sink');Node=impl}});
 vm.runInContext(src('audio.js'),ctx);
 const s=new Node({processorOptions:{lowLatency:fast}});
 function feed(n){
  const raw=new Int16Array(n*2);
  for(let i=0;i<n;i++){raw[2*i]=16384;raw[2*i+1]=-16384}
  s.port.onmessage({data:raw.buffer});
 }
 function play(n=128){
  const l=new Float32Array(n),r=new Float32Array(n);
  assert.ok(s.process([],[[l,r]]));return [l,r];
 }
 return {s,feed,play};
}
test('48 kHz stereo priming, channel order, underrun recovery and mute flush',()=>{
 const {s,feed,play}=sink();feed(960);assert.ok(play()[0].every(x=>x===0));assert.equal(s.size,960);
 feed(2880);assert.ok(play()[0].every(v=>v===0));feed(1920);assert.ok(play()[0].every(v=>v===0));feed(1680);play();const [l,r]=play();assert.equal(l[64],.5);assert.equal(r[64],-.5);
 const last=play(7680);assert.equal(s.running,false);assert.equal(last[1].at(-1),0);
 feed(4800);assert.ok(play()[0].every(v=>v===0));feed(2640);assert.ok(play()[0][64]>0);
 s.port.onmessage({data:'clear'});assert.equal(s.size,0);assert.ok(play()[0].every(x=>x===0));
});
test('bounded audio buffer recovers from jitter and drops stale samples',()=>{
 const {s,feed,play}=sink();
 for(let i=0;i<450;i++){feed(240);play();assert.ok(s.size>=0&&s.size<=11040)}
 for(let i=0;i<10;i++){feed(5760);assert.ok(s.size<=11040)}
});

test('haptic lease, level updates, loss of focus, removal, and stop',()=>{
 const {controls,pads,timers}=setup();
 const commands=[];
 const g=pad(0);
 g.vibrationActuator={playEffect:(name,data)=>{commands.push([name,data]);return Promise.resolve()},reset:()=>commands.push('stop')};
 pads.push(g);controls.gamepad();
 controls.rumble('0,65535,260');
 assert.equal(commands[0][0],'dual-rumble');assert.equal(commands[0][1].strongMagnitude,1);
 const lease=Array.from(timers.values())[0];
 assert.ok(lease.ms<commands[0][1].duration&&lease.ms>500);
 controls.rumble('0,65535,260');assert.equal(commands.length,1);
 controls.rumble('0,0,60000');assert.equal(commands[1][1].strongMagnitude,0);
 lease.fn();assert.equal(commands.length,2);
 const fresh=[...timers.values()][0];timers.clear();fresh.fn();assert.equal(commands.length,3);
 controls.rumble('0,0,0');assert.equal(timers.size,0);assert.equal(commands.at(-1),'stop');
 controls.rumble('0,65536,0');controls.rumble('4,1,3');assert.equal(commands.length,4);
 controls.rumble('0,8,9');pads.length=0;controls.gamepad();
 assert.equal(commands.at(-1),'stop');assert.equal(controls.motors.size,0);
 pads.push(g);controls.gamepad();controls.rumble('0,47,10');controls.focused=false;controls.releaseAll();
 assert.equal(commands.at(-1),'stop');assert.equal(timers.size,0);
});
test('direct audio port cannot replay stale samples on mute',()=>{
 const {s,play}=sink();let closed=0,credit=0;
 const source={close(){closed++},postMessage(k){credit+=k}};
 s.port.onmessage({data:{source}});
 const pcm=new Int16Array(960*2).fill(8192);
 for(let n=0;n<8;n++)source.onmessage({data:pcm.buffer});
 assert.equal(credit,7680);assert.equal(play()[0][127],.25);
 s.port.onmessage({data:'clear'});assert.equal(closed,1);
 source.onmessage({data:pcm.buffer});assert.equal(s.size,0);
 assert.ok(play()[1].every(v=>v===0));
});

for(const [name,drift,tardy] of [['fast source',.0019,0],['slow source',-.0019,0],['periodic worker stalls',0,99]]){
 test('bounded clock recovery with '+name,()=>{
  const {s,play}=sink(),packet=new Int16Array(480);
  for(let i=0;i<480;i+=2){packet[i]=12000;packet[i+1]=-12000}
  let stamp=0,peak=0,least=1,top=1,valid=0;
  for(let base=0;base<48000*45;base+=2688){
   const late=base>48000&&(base%144000)<tardy*48;
   const at=late?base-base%144000:base;
   while(stamp<=at){s.enqueue(packet.buffer);stamp+=240/(1+drift)}
   // The browser can request 56 ms of output before servicing the
   // worklet's next input task. Render in 128-frame quanta.
   for(let k=0;k<21;k++){
    const [l,r]=play();
    if(base>48000){
     assert.ok(l[31]>.35&&l[95]>.35);
     assert.ok(Math.abs(l[31]+r[31])<1e-6);
     valid++;
    }
    least=Math.min(least,s.step);top=Math.max(top,s.step);
    peak=Math.max(peak,s.size);
    assert.ok(s.phase>=0&&s.phase<1);
   }
  }
  assert.ok(valid>15000);assert.equal(s.gaps,0);assert.equal(s.skipped,0);
  assert.ok(least>=.996&&top<=1.004&&peak<=11040);
  if(drift>0)assert.ok(top>1.001);if(drift<0)assert.ok(least<.999);
  s.port.onmessage({data:'clear'});
  assert.equal(s.phase,0);assert.equal(s.step,1);assert.equal(s.size,0);
 });
}
test('silent input is preserved during fractional clock correction',()=>{
 const {s,play}=sink();
 for(let i=0;i<31;i++)s.enqueue(new ArrayBuffer(960));
 s.phase=.55;s.step=.997;
 const [left,right]=play(1024);assert.ok(s.running);
 assert.ok(left.every(v=>v===0)&&right.every(v=>v===0));
});
test('interpolation respects stereo phase across wraps and valid short packets',()=>{
 const {s,play}=sink();
 let frame=0;
 for(let batch=0;batch<460;batch++){
  const packet=new Int16Array(240*2);
  for(let k=0;k<240;k++,frame++){
   packet[k*2]=Math.round(11000*Math.sin(frame*.11));packet[k*2+1]=-packet[k*2];
  }
  s.enqueue(packet.buffer);
  if(batch<31)continue;
  const [l,r]=play(240);
  for(let j=0;j<240;j+=9){
   assert.ok(Number.isFinite(l[j])&&Math.abs(l[j])<.35);
   assert.ok(Math.abs(l[j]+r[j])<=1e-6);
  }
 }
 assert.equal(s.gaps,0);
 assert.equal(s.enqueue(new ArrayBuffer(5)),0);
 assert.equal(s.enqueue(new ArrayBuffer(23044)),0);
});

test('count missing render frames only after an underrun, including the rebuffer wait',()=>{
 const {s,feed,play}=sink();
 play(256);assert.equal(s.missing,0);
 feed(3840);feed(3600);
 play(7424);assert.ok(s.running);assert.equal(s.size,16);
 const [l]=play();
 assert.equal(s.gaps,1);assert.equal(s.missing,112);
 assert.equal(s.lastGap,256+7440);
 assert.ok(l.slice(16).every(x=>x===0));
 feed(480);play();assert.equal(s.missing,240);
 feed(4800);feed(2160);play();assert.ok(s.running);assert.equal(s.missing,240);
 s.port.onmessage({data:'clear'});play();assert.equal(s.missing,240);
 assert.equal(s.gaps,1);
});
test('render stats distinguish bounded trims from missing output and explicit mute',()=>{
 const {s,feed,play}=sink();
 let report=null;
 s.port.postMessage=x=>{report=x};
 play(24000);assert.equal(report.gaps,0);assert.equal(report.missing,0);
 assert.equal(report.lastGap,-1);assert.equal(report.lastTrim,-1);
 feed(5520);feed(5520);assert.equal(s.size,11040);assert.equal(s.skipped,0);
 feed(240);assert.equal(s.size,9024);assert.equal(s.skipped,2256);
 assert.equal(s.lastTrim,24000);
 play(1024);s.port.onmessage({data:'clear'});play(24000);
 assert.equal(report.gaps,0);assert.equal(report.missing,0);
 assert.equal(report.skipped,2256);assert.equal(report.lastTrim,24000);
 assert.equal(report.queued,0);assert.equal(report.lastGap,-1);
});
test('20 ms hardware blocks tolerate 130 ms of repeated delivery jitter',()=>{
 const {s,play}=sink();
 const pcm=new Int16Array(480);pcm.fill(3276);
 let count=0;
 for(let base=0;base<48000*16;base+=1024){
  const at=base>48000&&base%144000<130*48?base-base%144000:base;
  while(count<=at){s.enqueue(pcm.buffer);count+=240}
  for(let j=0;j<8;j++){
   const [l,r]=play();
   if(base>48000){assert.ok(l[50]>.09);assert.equal(l[50],r[50])}
  }
 }
 assert.equal(s.gaps,0);assert.equal(s.missing,0);assert.equal(s.skipped,0);
});

function neutral(index,id='Wireless Controller'){
 return {index,id,connected:true,mapping:'standard',axes:[0,0,0,0],
  buttons:Array.from({length:17},()=>({pressed:false,value:0}))};
}
test('2.2.x preferences retain bitrate and default to one logical player at launch',()=>{
 const p=ML.normalize({fps:60,width:1920,height:1080,kbps:15000});
 assert.equal(p.kbps,15000);assert.equal(p.fps,60);
 assert.equal(p.lowLatency,true);assert.equal(p.padMode,'single');assert.equal(p.padSource,'auto');
 const a=neutral(0),b=neutral(3);
 assert.equal(ML.launchPadMask(p,[a,b]),1);
 assert.equal(ML.launchPadMask({...p,onScreen:true},[a,b]),1);
 assert.equal(ML.launchPadMask({...p,padMode:'multi'},[a,b]),3);
 assert.equal(ML.launchPadMask({...p,padSource:'2'},[a]),0);
 assert.equal(ML.launchPadMask({...p,gamepad:false},[b]),0);
 assert.equal(ML.launchPadMask({...p,gamepad:false,onScreen:true},[]),1);
 assert.equal(ML.launchPadMask(p,[]),0);
});
test('idle first source and active second source with delayed mirror produce exactly 1000 key pairs',()=>{
 const {controls,pads,requests}=setup();
 const a=neutral(0),b=neutral(2,'Standard Gamepad');
 pads.push(a,b);controls.gamepad();
 a.axes[0]=.07;
 for(let i=0;i<1000;i++){
  b.buttons[12].pressed=true;controls.gamepad();controls.gamepad();
  a.buttons[12].pressed=true;controls.gamepad();
  b.buttons[12].pressed=false;controls.gamepad();controls.gamepad();
  a.buttons[12].pressed=false;controls.gamepad();
 }
 assert.equal(controls.devices[0].index,b.index);
 assert.equal(requests.length,2001);
 requests.forEach((q,i)=>assert.deepEqual(q,[10,0,1,0,i%2,...Array(10).fill(0)]));
});
test('one slot across identical mirrors, source disconnect while held, replug and full release',()=>{
 const {controls,pads,requests}=setup();
 const a=neutral(1),b=neutral(4);pads.push(a,b);
 a.buttons[0].pressed=true;controls.gamepad();
 b.buttons[0].pressed=true;controls.gamepad();
 assert.equal(requests.length,1);
 a.buttons[0].pressed=false;controls.gamepad();assert.equal(requests.length,2);
 b.buttons[0].pressed=false;controls.gamepad();assert.equal(requests.length,2);
 a.buttons[0].pressed=true;controls.gamepad();
 pads.shift();controls.gamepad();assert.equal(controls.devices[0].index,b.index);
 assert.deepEqual(requests.at(-1),[10,0,1,...Array(12).fill(0)]);
 b.buttons[1].pressed=true;controls.gamepad();
 pads.pop();controls.gamepad();assert.deepEqual(requests.at(-1),[10,0,...Array(13).fill(0)]);
 pads.push(a);controls.gamepad();assert.equal(requests.at(-1)[3],16);
 controls.releaseAll();assert.equal(requests.at(-1)[3],0);
 assert.ok(requests.every(q=>q[1]===0&&q[2]<=1));
});
test('manual source and on-screen controls share one player, hidden and ribbon do not replay inputs',()=>{
 const {controls,pads,requests,doc,p}=setup({padSource:'2',onScreen:true});
 const a=neutral(0),b=neutral(1);pads.push(a,b);
 a.buttons[0].pressed=true;b.buttons[1].pressed=true;
 controls.game.set(7,1);controls.gamepad();
 assert.equal(controls.devices[0].index,1);
 assert.deepEqual(requests[0].slice(0,5),[10,0,1,32,1]);
 controls.releaseAll();const n=requests.length;
 doc.hidden=true;controls.gamepad();doc.hidden=false;p.visible=true;controls.gamepad();
 assert.equal(requests.length,n);p.visible=false;
 pads.pop();controls.gamepad();assert.equal(controls.activeMask,1);
 assert.ok(requests.every(q=>q[1]===0&&q[2]===1));
});
test('adaptive low-latency stereo playback starts at 48 ms, recovers, decays and resets',()=>{
 const {s,feed,play}=sink(true);
 assert.equal(s.target,2304);feed(2303);assert.equal(play()[0][127],0);
 feed(1);const [l,r]=play();assert.equal(l[127],.5);assert.equal(r[127],-.5);
 play(2304);assert.equal(s.gaps,1);assert.equal(s.target,3456);
 for(let i=0;i<5;i++){
  feed(4000);feed(s.target-4000>0?s.target-4000:1);play(7500);
 }
 assert.equal(s.gaps,6);assert.equal(s.target,6912);
 feed(4000);feed(2912);play();
 for(let i=0;i<4800;i++){feed(128);play()}
 assert.equal(s.target,6144);assert.equal(s.gaps,6);
 s.port.onmessage({data:'clear'});assert.equal(s.size,0);assert.equal(s.target,2304);
 for(let i=0;i<10;i++){feed(5760);assert.ok(s.size>=0&&s.size<=5760)}
 assert.ok(s.skipped>0);assert.equal(play()[1][127],-.5);
});
test('48 kHz short buffer tolerates 5 ms packets grouped into 20 ms bursts for a simulated minute',()=>{
 const {s,feed,play}=sink(true);
 for(let i=0;i<22500;i++){
  if(i%15===0||i%15===8)for(let k=0;k<4;k++)feed(240);
  play();
 }
 assert.equal(s.starts,1);assert.equal(s.gaps,0);assert.equal(s.skipped,0);
 assert.equal(s.target,2304);assert.ok(s.size<=s.target+960);
});
test('Web Audio low latency handles 40 ms delivery pauses every half second, adapting after larger stalls',()=>{
 // The same 5 ms packets arrive in order, in bursts. No network or device.
 for(const [stall,expected] of [[40,0],[50,1]]){
  const {s,play}=sink(true);
  const packet=new Int16Array(480).fill(8000);
  let next=0;
  for(let t=0;t<12*48000;t+=128){
   while(next<=t){
    const phase=next%24000;
    if(next>=48000&&phase<stall*48&&next-phase+stall*48>t)break;
    s.enqueue(packet.buffer);next+=240;
   }
   play();
  }
  assert.equal(s.gaps,expected);
  assert.equal(s.skipped,0);
  assert.equal(s.target,expected?3456:2304);
 }
});
