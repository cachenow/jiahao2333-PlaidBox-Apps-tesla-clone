// SPDX-License-Identifier: AGPL-3.0-or-later
// Annex B H.264 is passed straight to WebCodecs with no AVCC description.
// Read profile/constraints/level from SPS, not from the user's resolution.
function avcName(p){
 for(let i=0;i<Math.min(p.length-6,4096);i++){
  if(!p[i]&&!p[i+1]&&p[i+2]===1&&(p[i+3]&31)===7){
   return 'avc1.'+Array.from(p.subarray(i+4,i+7),n=>n.toString(16).padStart(2,'0')).join('').toUpperCase();
  }
 }
 return 'avc1.64002A';
}

// Independent LZ4 blocks for the local YUV transport only. No frame
// history. Check the full block and its exact output length before use.
function unpackPlanes(src,count){
 if(!Number.isSafeInteger(count)||count<6||count>1920*1200*3/2||!src.length||src.length>=count)return null;
 const dest=new Uint8Array(count);
 let ip=0,op=0;
 while(ip<src.length){
  const token=src[ip++];
  let literal=token>>>4;
  if(literal===15){
   let n;
   do{
    if(ip===src.length)return null;
    n=src[ip++];literal+=n;
   }while(n===255);
  }
  if(literal>src.length-ip||literal>count-op)return null;
  if(literal>=96){dest.set(src.subarray(ip,ip+literal),op);ip+=literal;op+=literal}
  else for(let i=0;i<literal;i++)dest[op++]=src[ip++];
  if(ip===src.length)return op===count&&literal>=5?dest:null;
  if(ip+2>src.length)return null;
  const offset=src[ip]|(src[ip+1]<<8);
  ip+=2;
  if(!offset||offset>op)return null;
  let length=(token&15)+4;
  if(length===19){
   let n;
   do{
    if(ip===src.length)return null;
    n=src[ip++];length+=n;
   }while(n===255);
  }
  if(length>count-op-5)return null;
  if(length<96){
   const stop=op+length;
   for(;op<stop;op++)dest[op]=dest[op-offset];
  }else if(offset===1){
   dest.fill(dest[op-1],op,op+length);op+=length;
  }else{
   // Match copies may overlap. Only copy material already written.
   const start=op-offset;
   while(length){
    const step=Math.min(length,op-start);
    dest.copyWithin(op,start,start+step);op+=step;length-=step;
   }
  }
 }
 return null;
}

// Optional Chromium compositor path. A failure switches the *same* stream
// to the normal canvas, without relaunching the remote application.
class VideoPresentation{
 constructor(player){
  this.p=player;this.video=document.querySelector('#videoSurface');
 }
 start(){
  try{
   if(!window.MediaStreamTrackGenerator||!this.video.requestVideoFrameCallback)return false;
   this.track=new MediaStreamTrackGenerator({kind:'video'});
   this.writer=this.track.writable.getWriter();
   this.video.style.objectFit=this.p.fit;
   this.video.muted=true;
   this.video.hidden=false;
   this.video.srcObject=new MediaStream([this.track]);
   this.video.play().catch(()=>this.fallback());
   const watch=(now,meta)=>{
    if(this.stopped)return;
    const delta=Math.max(1,meta.presentedFrames-(this.p.composited||0));
    this.p.composited=meta.presentedFrames;
    this.last=performance.now();
    this.p.screen.classList.add('composited');
    this.p.rendered(delta);
    this.callback=this.video.requestVideoFrameCallback(watch);
   };
   this.callback=this.video.requestVideoFrameCallback(watch);
   return true;
  }catch{this.stop();return false}
 }
 send(frame,start){
  if(!this.first)this.first=performance.now();
  if(performance.now()-(this.last||this.first)>1500){this.fallback();return false}
  if(this.busy){this.p.skips++;frame.close();return true}
  this.busy=true;
  try{
   this.writer.write(frame).then(()=>{
    if(!this.stopped)this.p.processed(start);
   }).catch(()=>this.fallback()).finally(()=>{
    frame.close();this.busy=false;
   });
   return true;
  }catch{this.fallback();return false}
 }
 fallback(){
  if(this.stopped)return;
  this.p.presentation=null;this.p.composited=0;
  this.stop();
  if(!this.p.disposed)this.p.toast(ML.t('已切换到画布显示'));
 }
 stop(){
  if(this.stopped)return;
  this.stopped=true;
  try{if(this.callback)this.video.cancelVideoFrameCallback(this.callback)}catch{}
  try{this.writer?.abort().catch(()=>{})}catch{}
  this.track?.stop();
  this.video.pause();this.video.srcObject=null;
  this.video.hidden=true;
  this.p.screen.classList.remove('composited');
 }
}
window.MoonPlayer=class {
 constructor({transport,send,stop,failure,settings,confirmQuit,icon,title,first}){
  Object.assign(this,{transport,send,stop,failure,settings,confirmQuit,icon,title,first});
  this.disposed=false;this.live=false;this.frames=0;this.rx=0;this.bytes=0;this.recvAudio=0;this.skips=0;this.sync=true;this.failures=0;this.muted=!settings.audio;
  this.abort=new AbortController();
  this.screen=document.querySelector('#screen');
  this.ctx=this.screen.getContext('2d',{alpha:false,desynchronized:true});
  this.controls=new StreamControls(this);
  this.nextAudio=0;
 }
 on(target,name,fn,opts={}){target.addEventListener(name,fn,{...opts,signal:this.abort.signal})}

 prepare(){
  if(!this.ctx)throw new Error(ML.t('车机浏览器无法显示视频画布。'));
  if(this.settings.compat){
   if(!this.settings.planar&&!window.createImageBitmap)throw new Error(ML.t('浏览器无法显示兼容模式画面。'));
  }else if(!window.VideoDecoder||!window.EncodedVideoChunk)throw new Error(ML.t('请在串流设置中选择兼容解码。'));
  const $=s=>document.querySelector(s);
  this.screen.width=this.settings.width;this.screen.height=this.settings.height;
  this.fit=this.settings.fit;this.screen.style.objectFit=this.fit;
  // A browser may expose ImageDecoder for JPEG even without HEVC in
  // VideoDecoder. The decoded VideoFrame can go straight to the video
  // compositor. Older implementations keep the bounded canvas path.
  this.planar=this.settings.compat&&this.settings.planar;
  this.directJpeg=!this.planar&&this.settings.compat&&this.settings.compositor&&typeof window.ImageDecoder==='function';
  // The interactive WebCodecs path draws as soon as a decoded picture
  // is ready. Keep the video layer option on the compatibility path.
  const direct=this.settings.lowLatency&&!this.settings.compat;
  if(!direct&&(!this.settings.compat||this.planar||this.directJpeg)&&this.settings.compositor){
   const presentation=new VideoPresentation(this);
   if(presentation.start())this.presentation=presentation;
  }
  this.ctx.fillStyle='black';this.ctx.fillRect(0,0,this.screen.width,this.screen.height);
  $('#stage').textContent=ML.t('正在启动串流');
  $('#nowPlaying').textContent=this.title+'  ·  '+ML.summary(this.settings);
  $('#waiting').hidden=false;$('#stats').hidden=true;$('#drop').hidden=true;$('#toast').hidden=true;
  $('#textInput').value='';this.ribbon(false);
  if(!this.muted)this.initAudio();else this.silence();
  this.renderTools();
  const click=(sel,fn)=>this.on($(sel),'click',fn);
  click('#cancelStream',this.stop);
  click('#handle',()=>this.ribbon(!this.isRibbon()));
  click('#toolExit',this.confirmQuit);
  click('#toolStats',()=>this.stats());
  click('#toolTouch',()=>{
   this.controls.modeStep();$('#quickKeys').hidden=true;
   this.renderTools();this.ribbon(false);
   this.toast({direct:ML.t('轻触画面点击鼠标，按住移动可拖拽'),pad:ML.t('滑动移动指针，双指滚动，长按右键'),native:ML.t('使用主机原生多点触控')}[this.controls.mode]);
  });
  click('#toolAudio',()=>{
   this.muted=!this.muted;this.syncSurface();
   if(!this.muted)this.initAudio();
   else this.silence();
   this.renderTools();
   this.toast(this.muted?ML.t('已静音'):this.settings.volume===0?ML.t('播放音量为零，请在设置中调整'):ML.t('播放音量 ')+this.settings.volume+'%');
  });
  click('#toolPad',()=>{
   this.controls.releaseAll();this.controls.pad=!this.controls.pad;
   $('#quickKeys').hidden=true;
   this.renderTools();this.ribbon(false);this.syncSurface();this.controls.dispatchPads();
  });
  click('#toolFit',()=>{
   this.controls.cancelPointers();
   const modes=['contain','cover','fill'];
   this.fit=modes[(modes.indexOf(this.fit)+1)%3];
   this.screen.style.objectFit=this.fit;this.syncSurface();
   if(this.presentation)this.presentation.video.style.objectFit=this.fit;
   this.toast({contain:ML.t('适应屏幕，保留完整画面'),cover:ML.t('铺满屏幕，裁切边缘'),fill:ML.t('拉伸至屏幕大小')}[this.fit]);
   this.renderTools();
  });
  const toggle=()=>{
   this.controls.releaseAll();this.controls.pad=false;this.controls.dispatchPads();
   $('#quickKeys').hidden=!$('#quickKeys').hidden;this.renderTools();this.ribbon(false);
   if(!$('#quickKeys').hidden)$('#textInput').focus();else this.screen.focus({preventScroll:true});
  };
  click('#toolKeys',toggle);click('#hideKeys',toggle);
  this.statsOn=this.settings.stats;
  this.samples=[];this.begin=null;this.totalDecodeMs=0;this.decodeCount=0;
  this.rateTimer=setInterval(()=>this.tick(),1000);
  this.watchdog=setTimeout(()=>{if(!this.live)this.failure(ML.t('串流未能显示首帧，请检查主机编码、网络和视频解码设置。'))},44000);
  this.schedulePads();
 }
 schedulePads(){
  if(!this.settings.gamepad||this.disposed)return;
  if(this.padTimer!=null){clearInterval(this.padTimer);this.padTimer=null}
  // Once evdev has delivered real input, stop the 250 Hz JS timer.
  // Only vibration discovery requires occasional browser refreshes.
  if(this.native?.pad&&!this.controls.pad){
   if(this.settings.rumble)this.padTimer=setInterval(()=>this.controls.gamepad(),350);
  }else this.padTimer=setInterval(()=>this.controls.gamepad(),this.settings.lowLatency?4:16);
 }
 snapshot(at){
  return {at,rx:this.rx,frames:this.frames,bytes:this.bytes};
 }
 beginNative(){
  const prefs=this.nativeRequest;
  if(this.nativeTimer||!prefs||!(prefs.nativeVideo||prefs.nativePad))return;
  this.nativeReady=true;
  // This starts after L, when the session accepts local UI updates.
  if(prefs.nativeVideo&&window.MoonLayer&&window.MoonPaint)this.tileCache=new window.MoonLayer.Tiles();
  this.syncSurface();
  this.nativeTimer=setInterval(()=>this.syncSurface(),350);
  const sync=()=>this.syncSurface();
  this.on(window,'resize',sync);this.on(window,'focus',sync);this.on(window,'blur',sync);
  this.on(document,'visibilitychange',sync);
  if(window.MutationObserver){
   const schedule=()=>{
    if(this.paintFrame||this.disposed)return;
    this.paintFrame=requestAnimationFrame(()=>{this.paintFrame=null;sync()});
   };
   const observer=this.layoutObserver=new MutationObserver(schedule);
   const root=document.querySelector('#player');
   observer.observe(root,{attributes:true,subtree:true,childList:true,attributeFilter:['class','hidden','style','aria-expanded','disabled']});
   for(const type of ['input','scroll','focusin','focusout'])this.on(root,type,schedule,true);
   observer.observe(document.querySelector('#sheet'),{attributes:true,attributeFilter:['open']});
   observer.observe(document.querySelector('#toast'),{attributes:true,attributeFilter:['hidden']});
  }
 }
 syncSurface(){
  if(!this.nativeReady||this.disposed)return;
  const find=sel=>document.querySelector(sel);
  const visible=!document.hidden&&!find('#player').hidden;
  const modal=find('#sheet').open;
  if(this.surfaceCovered&&!modal&&visible)this.lastSurfaceWake=performance.now();
  this.surfaceCovered=modal||!visible;
  const keys=!find('#quickKeys').hidden;
  const game=visible&&this.live&&this.controls.focused&&!keys&&!modal&&!this.controls.pad&&!this.isRibbon();
  const flags=visible?1+(game?2:0)+(!this.muted?4:0)+(modal?8:0):0;
  const boxes=[];
  const useGL=this.tileCache&&this.native?.video>=1&&this.native.video<=3;
  if(!useGL&&visible&&!modal&&this.nativeRequest.nativeVideo){
   for(const el of document.querySelectorAll('#windowGlyph,#handle,#ribbon,#quickKeys,#mouseKeys,#stats,#toast,#gameControls .stick,#gameControls .dpad,#gameControls .face,#gameControls .mid,#gameControls .shoulders>div')){
    if(el.hidden)continue;
    if((el.id==='windowGlyph'||el.id==='handle')&&find('#player').classList.contains('tools-idle'))continue;
    const r=el.getBoundingClientRect();
    if(r.width>0&&r.height>0&&getComputedStyle(el).visibility!=='hidden')boxes.push(r);
   }
  }
  let packet=ML.layoutPacket(flags,this.fit,this.settings.volume,innerWidth,innerHeight,boxes);
  if(useGL)packet=this.tileCache.build(packet,this.send,innerWidth,innerHeight);
  const sig=packet.join(','),time=performance.now();
  if(this.lastLayout===sig&&time-this.sentLayout<235)return;
  this.lastLayout=sig;this.sentLayout=time;this.send(packet);
 }
 nativeStage(raw){
  const n=ML.nativeMetrics(raw);
  if(!n||this.disposed)return;
  const old=this.native;
  this.native=n;
  if(n.shown>(old?.shown||0)){
   const delta=n.shown-(old?.shown||0);
   this.rx+=Math.max(0,n.rx-(old?.rx||0))+(!old?.shown?old?.rx||0:0);
   this.bytes+=!old?.shown?n.bytes:(n.bytes-old.bytes)>>>0;
   this.skips+=Math.max(0,n.skipped-(old?.skipped||0))+(!old?.shown?old?.skipped||0:0);
   this.rendered(delta);
  }
  if(!!old?.pad!==!!n.pad){
   this.controls.last.clear();this.controls.activeMask=0;this.schedulePads();
   if(!n.pad)this.controls.gamepad();
   this.padMs=this.padMean=this.padMax=null;
  }
  if(n.video!==old?.video||n.devices!==old?.devices||n.pad!==old?.pad)this.updateStats();
 }
 displayLabels(){
  const native=ML.nativeLabels(this.native);
  if(native)return native;
  const outputLabel=this.presentation?'视频':this.settings.lowLatency&&!this.settings.compat?'低延迟画布':'画布';
  const decodeLabel=this.planar?'兼容解码 I420':this.settings.compat?'兼容解码':'WebCodecs';
  return {outputLabel,decodeLabel};
 }
 displayPath(){
  const {decodeLabel,outputLabel}=this.displayLabels();
  return ML.t(decodeLabel)+' · '+ML.t(outputLabel);
 }
 report(){
  if(!this.begin||this.frames<2||this.lastFrame<=this.begin.at)return null;
  const duration=(this.lastFrame-this.begin.at)/1000;
  return {duration,width:this.screen.width,height:this.screen.height,format:ML.codecs[this.settings.codec],
   native:this.native,path:this.displayPath(),...this.displayLabels(),target:this.settings.fps,network:this.network,
   padMs:this.padMean,padMax:this.padMax,queueMs:this.queueMs,obsolete:this.obsolete||0,
   rate:(this.frames-this.begin.frames)/duration,recv:(this.rx-this.begin.rx)/duration,frames:this.frames,skips:this.skips+(this.network?.omitted||0),
   mbps:(this.bytes-this.begin.bytes)*8e-6/duration,gaps:this.network?.gaps,restored:this.network?.recovered,
   processing:this.decodeCount?this.totalDecodeMs/this.decodeCount:null,
   // A muted browser discards PCM, but the host may still be sending packets.
   audio:this.recvAudio||this.network?.audioPackets||0,audioStatus:this.audioStatus,
   audioPath:this.context?(this.worklet?'Web Audio · AudioWorklet':'Web Audio'):null};
 }
 tick(){
  if(this.disposed||!this.live||!this.begin)return;
  const now=performance.now();
  this.samples.push(this.snapshot(now));
  // Average across several ticks. A delayed compositor callback can
  // otherwise show an implausible one-second peak after a short stall.
  while(this.samples.length>2&&this.samples[1].at<=now-2700)this.samples.shift();
  const prev=this.samples[0],dt=(now-prev.at)/1000;
  if(dt<.48)return;
  const speed=(this.bytes-prev.bytes)*8/dt/1e6,rate=(this.frames-prev.frames)/dt,recv=(this.rx-prev.rx)/dt;
  if(this.live&&now-Math.max(this.lastFrame,this.lastSurfaceWake||0)>8100&&!(this.native?.video&&document.querySelector('#sheet').open)){this.failure(ML.t('超过 8 秒没有收到可用画面，请检查主机和网络。'));return}
  if(this.live&&!this.muted&&this.context?.state==='suspended'&&!this.notified&&
     (!this.audioResume||now>=this.audioResume.until)){
   this.notified=true;this.muted=true;this.silence();this.renderTools();this.toast(ML.t('音频尚未启用，轻触声音按钮重试'));
  }
  this.latest={speed,rate,recv};
  this.updateStats();
 }
 updateStats(){
  const out=document.querySelector('#stats');
  if(!this.live||!this.statsOn){out.hidden=true;return}
  const m=this.network,{rate,speed,recv}=this.latest||{};
  const format=x=>Number.isFinite(x)?x.toFixed(1):'–';
  const video=ML.codecs[this.settings.codec];
  const path=this.displayPath();
  const rtt=m&&m.rtt>=0?m.rtt+' ms  ± '+m.jitter+' ms':'–';
  const host=m&&m.host>0?format(m.host)+' ms':'–';
  let audio=this.muted?ML.t('静音'):this.context?.state!=='running'?ML.t('等待音频输出'):!this.recvAudio?ML.t('等待主机音频'):ML.t('立体声 · 48 kHz');
  if(!this.muted&&this.audioStatus&&this.recvAudio){
   const q=this.audioStatus;
   audio+=' · '+(q.direct?ML.t('独立'):ML.t('标准'))+ML.t(' 队列 ')+Math.round(q.queued/48)+ML.t(' ms · 欠载 ')+q.gaps;
  }
  const n=this.native;
  if(!this.muted)audio='Web Audio · '+audio;
  const state=this.audioStatus;
  let outage='';
  if(state&&!this.muted&&state.gaps>0&&state.lastGap>=0&&state.frames>=state.lastGap){
   const age=Math.round((state.frames-state.lastGap)/48000);
   outage=ML.t('音频缺口累计 {0} ms · 最近 {1} 秒前',Math.round(state.missing/48),age);
  }
  const compact=this.controls.pad||!document.querySelector('#quickKeys').hidden;
  out.classList.toggle('compact',compact);
  out.textContent=compact?format(rate)+' FPS  ·  '+(m?.rtt>=0?m.rtt+' ms':'–')+'\n'+format(speed)+ML.t(' Mbps  ·  跳帧 ')+(this.skips+(m?.omitted||0)):[
   this.screen.width+' × '+this.screen.height+'   '+video+' · '+path,
   ML.t('接收 ')+format(recv)+ML.t('   绘制 ')+format(rate)+' FPS',
   ML.t('视频 ')+format(speed)+ML.t(' Mbps   本地跳帧 ')+(this.skips+(m?.omitted||0)),
   ML.t('网络往返 ')+rtt,
   this.padMs!=null?ML.t('手柄本机往返 ')+format(this.padMs)+ML.t(' ms  ·  峰值 ')+format(this.padMax)+' ms':'',
   this.queueMs!=null?ML.t('界面排队 ')+format(this.queueMs)+ML.t(' ms  ·  已略过旧帧 ')+(this.obsolete||0):'',
   n?.video?ML.t('主机处理 ')+host+'   '+ML.t('本机提交 {0} ms · P95 {1} ms',format(n.mean/1000),format(n.p95/1000)):
    ML.t('主机处理 ')+host+ML.t('   浏览器处理 ')+(this.decodeAvg==null?'–':format(this.decodeAvg)+' ms'),
   n?.reason?ML.nativeReason(n):'',
   n?.devices?(n.pad&&n.evCount?ML.t('手柄 evdev · 平均 {0} ms · 峰值 {1} ms',(n.evMean/1000).toFixed(2),(n.evPeak/1000).toFixed(2)):ML.t('手柄 evdev · 等待输入')):'',
   !n?.devices&&this.nativeRequest?.nativePad?ML.t('手柄 · 浏览器'):'',
   this.lossWindow?ML.t('最近缺帧 ')+this.lossWindow.missed+'  ·  '+format(this.lossWindow.percent)+'%':'',
   ML.t('累计缺帧 ')+(m?.gaps??'–')+ML.t('   FEC 恢复包 ')+(m?.recovered??'–'),
   ML.t('音频 ')+audio,
   this.audioStatus&&!this.muted?ML.t('丢弃 {0} 采样帧 · 浏览器缓冲 {1} ms',this.audioStatus.skipped,Math.round(1000*(this.context?.baseLatency||0))):'',
   this.audioStatus&&!this.muted&&Number.isFinite(this.audioStatus.ppm)?ML.t('音频速率校正 ')+(this.audioStatus.ppm/10000).toFixed(2)+'%':'',outage
  ].filter(Boolean).join('\n');
  out.hidden=false;
 }
 stats(){
  this.statsOn=!this.statsOn;this.updateStats();this.renderTools();this.ribbon(false);
 }
 renderTools(){
  const $=s=>document.querySelector(s);
  $('#toolAudio').innerHTML=this.icon(this.muted?'mute':'volume')+(this.muted?ML.t('静音'):ML.t('声音'));
  const m=this.controls.mode;
  $('#toolTouch').innerHTML=this.icon(m==='direct'?'mouse':'touch')+{direct:ML.t('触屏鼠标'),pad:ML.t('触控板'),native:ML.t('多点触控')}[m];
  $('#toolFit').innerHTML=this.icon('fit')+{contain:ML.t('适应'),cover:ML.t('铺满'),fill:ML.t('拉伸')}[this.fit];
  $('#toolPad').classList.toggle('on',this.controls.pad);
  $('#toolKeys').classList.toggle('on',!$('#quickKeys').hidden);
  $('#toolStats').classList.toggle('on',!!this.statsOn);
  $('#mouseKeys').hidden=m!=='pad'||this.controls.pad||!$('#quickKeys').hidden;
  $('#gameControls').hidden=!this.controls.pad||!this.live;
  this.updateStats();
 }
 isRibbon(){return document.querySelector('#drop').classList.contains('open')}
 ribbon(open){
  if(open)this.controls.releaseAll();
  const el=document.querySelector('#drop');
  el.classList.toggle('open',open);
  document.querySelector('#handle').setAttribute('aria-expanded',String(open));
  clearTimeout(this.fade);
  if(open)this.fade=setTimeout(()=>this.ribbon(false),6000);
  this.wakeTools?.();
  this.syncSurface();
 }
 toast(text){
  if(this.disposed)return;
  const box=document.querySelector('#toast');box.textContent=text;box.hidden=false;
  clearTimeout(this.hideToast);this.hideToast=setTimeout(()=>{box.hidden=true},2700);
 }
 silence(){
  this.audioResume=null;
  if(this.gain)this.gain.gain.value=0;
  this.transport?.route?.(null,true);
  this.worklet?.port.postMessage('clear');this.routed=false;
  if(this.context)this.context.suspend().catch(()=>{});
  this.nextAudio=0;
  if(this.fallbackSources){
   for(const src of this.fallbackSources){try{src.stop()}catch{}}
   this.fallbackSources.clear();
  }
 }
 routeAudio(){
  if(this.routed||!this.worklet||this.disposed||this.muted||!this.transport?.route||typeof MessageChannel!=='function')return;
  const pair=new MessageChannel();
  try{
   this.worklet.port.postMessage({source:pair.port1},[pair.port1]);
   if(this.transport.route(pair.port2,false)){this.routed=true;return}
  }catch{}
  pair.port1.close();pair.port2.close();
  this.worklet.port.postMessage('clear');
 }
 initAudio(){
  // Resume directly inside the launch or unmute gesture. Opus decoding
  // remains in the core, while only Web Audio owns the playback queue.
  try{
   if(!this.context){
    const ctx=this.context=new AudioContext({sampleRate:48000,latencyHint:this.settings.lowLatency ? .010 : .016});
    this.gain=ctx.createGain();this.gain.connect(ctx.destination);
    if(ctx.audioWorklet&&ctx.sampleRate===48000){
     ctx.audioWorklet.addModule('./audio.js').then(()=>{
      if(this.disposed)return;
      const sink=new AudioWorkletNode(ctx,'moon-sink',{numberOfInputs:0,numberOfOutputs:1,outputChannelCount:[2],processorOptions:{lowLatency:!!this.settings.lowLatency}});
      sink.port.onmessage=({data})=>{
        if(this.disposed||this.muted||this.worklet!==sink)return;
        this.audioStatus=data;
        this.recvAudio=Math.max(this.recvAudio,data.packets);
       };
      // A processor error permanently silences its node. Resume normal
      // Web Audio scheduling without touching the stream or device volume.
      sink.onprocessorerror=()=>{
       if(this.disposed||this.worklet!==sink)return;
       this.transport?.route?.(null,this.muted);
       sink.port.close();sink.disconnect();
       this.worklet=null;this.routed=false;this.nextAudio=0;this.audioStatus=null;
      };
      sink.connect(this.gain);
      this.worklet=sink;
      this.routeAudio();
     }).catch(()=>{ /* use bounded WebAudio scheduling */ });
    }
   }
   if(this.gain)this.gain.gain.value=this.settings.volume/100;
   if(!this.routed)this.transport?.route?.(null,false);
   this.routeAudio();
   // A resume is asynchronous. A concurrent statistics tick must not
   // mistake the previous suspended state for a rejected user action.
   const pending=this.audioResume={until:performance.now()+2500};
   this.notified=false;
   this.context.resume().then(()=>{
    if(this.audioResume===pending&&this.context.state==='running')this.audioResume=null;
   },()=>{
    if(this.audioResume!==pending||this.disposed||this.muted)return;
    this.muted=true;this.silence();this.syncSurface();this.renderTools();this.toast(ML.t('点击声音按钮以启用音频'));
   });
  }catch{
   this.muted=true;this.silence();this.syncSurface();this.toast(ML.t('本机音频不可用，已切换到静音'));
  }
 }
 audio(ab){
  this.recvAudio++;
  if(this.muted||this.routed||!this.context||this.context.state!=='running'||ab.byteLength%4!==1)return;
  const samples=ab.slice(1);
  if(this.worklet){this.worklet.port.postMessage(samples,[samples]);return}
  const ctx=this.context,now=ctx.currentTime;
  if(this.nextAudio>now+(this.settings.lowLatency ? .095 : .15))return;
  const p=new Int16Array(samples),n=p.length/2;
  if(!n)return;
  const buf=ctx.createBuffer(2,n,48000);
  for(let ch=0;ch<2;ch++){
   const lane=buf.getChannelData(ch);
   for(let i=0;i<n;i++)lane[i]=p[i*2+ch]/32768;
  }
  const src=ctx.createBufferSource();src.buffer=buf;src.connect(this.gain);
  this.fallbackSources??=new Set();this.fallbackSources.add(src);
  src.onended=()=>{this.fallbackSources.delete(src);src.disconnect()};
  if(this.nextAudio<now)this.nextAudio=now+(this.settings.lowLatency ? .030 : .075);
  src.start(this.nextAudio);this.nextAudio+=buf.duration;
 }
 // Sample an actual changed pad event. The local worker echoes just the
 // counter after dispatch. Never synthesize an input to measure latency.
 sendPad(bytes){
  if(!this.live||this.disposed)return;
  const now=performance.now();
  if(this.settings.lowLatency||this.statsOn){
   if(this.lastProbe==null||now-this.lastProbe>=400){
    const id=this.sampleId=((this.sampleId||0)%0x7fffffff)+1;
    const b=new Uint8Array(19);b.set(bytes);b[0]=12;
    new DataView(b.buffer).setUint32(15,id);
    this.lastProbe=now;this.sampleSent=now;
    this.send(b);return;
   }
  }
  this.send(new Uint8Array(bytes));
 }
 sampleInput(value){
  if(this.disposed||this.sampleSent==null||String(this.sampleId)!==value)return;
  const age=performance.now()-this.sampleSent;
  this.sampleSent=null;
  if(!(age>=0&&age<=5000))return;
  this.padMs=age;
  this.padMax=Math.max(this.padMax||0,age);
  this.padMean=this.padMean==null?age:this.padMean*.75+age*.25;
 }
 stage(tag,value){
  if(tag==='L')this.beginNative();
  if(tag==='B'){this.nativeStage(value);return}
  if(tag==='U'){this.sampleInput(value);return}
  if(tag==='M'){
   const next=ML.counters(value),prev=this.network;
   if(!next)return;
   this.lossWindow=null;
   if(prev){
    const missed=next.gaps-prev.gaps,received=next.received-prev.received;
    if(missed>=0&&received>=0&&missed+received>0){
     this.lossWindow={missed,percent:100*missed/(missed+received)};
    }
   }
   this.network=next;return;
  }
  if(tag==='D'){this.controls.features(Number(value));return}
  if(tag==='R'){this.controls.rumble(value);return}
  if(tag==='N'&&value==='1')this.toast(ML.t('网络不稳定，可在下次串流时降低码率'));
  if(this.live)return;
  let s='';
  if(tag==='L')s=ML.t('等待第一帧');
  else if(tag==='H')s=ML.t('正在准备 ')+ML.codecs[this.settings.codec]+ML.t(' 视频');
  else if(tag==='T')s=+value<=4?ML.t('正在与主机协商'):+value<=8?ML.t('正在初始化视频和音频'):ML.t('正在建立控制连接');
  if(s)document.querySelector('#stage').textContent=s;
 }
 packet(ab,receivedAt){
  if(this.disposed)return;
  const data=new Uint8Array(ab);
  if(data[0]===65){this.audio(ab);return}
  if(this.settings.compat){
   if(data[0]===89&&this.planar){this.rawImage(ab);return}
   if(data[0]!==74||data.length<9)return;
   this.bytes+=new DataView(ab).getUint32(1);this.rx++;
   if((this.inflight||0)>=2){
    if(this.pendingFrame)this.skips++;
    this.pendingFrame=ab;
   }else this.compatFrame(ab);
   return;
  }
  if(data[0]!==86||data.length<10)return;
  this.bytes+=data.length-6;this.rx++;
  const key=data[1]===1,seq=new DataView(ab).getUint32(2);
  const now=performance.now();
  if(Number.isFinite(receivedAt)&&Number.isFinite(performance.timeOrigin)){
   const waited=Math.max(0,Math.min(5000,(performance.timeOrigin+now)-receivedAt));
   this.queueMs=this.queueMs==null?waited:this.queueMs*.84+waited*.16;
  }
  if(this.lastSeq!==undefined&&seq!==((this.lastSeq+1)>>>0)&&!key)this.sync=true;
  this.lastSeq=seq;
  // Recover after a burst or gap. A second gap within the IDR throttle
  // window must not leave the player permanently waiting for a key frame.
  // Keep predictive dependencies intact. Prefer skipping presentation
  // after decode over discarding a delta and waiting for another IDR.
  const queued=this.decoder?.decodeQueueSize||0;
  // Codec initialization (especially HEVC) can briefly queue >100 ms.
  // Losing an inter-frame there costs an entire GOP. Allow startup and
  // short bursts, but bound sustained backlog while already playing.
  const warm=this.settings.lowLatency&&this.live&&now-this.begin?.at>=600;
  const pressure=warm&&!key&&queued>Math.max(4,Math.ceil(this.settings.fps*.1));
  this.pressureSince=pressure?(this.pressureSince??now):null;
  const cap=Math.ceil(this.settings.fps*(this.settings.lowLatency&&!warm ? .4 : .24));
  if(!key&&(queued>cap||(pressure&&now-this.pressureSince>=100)))this.sync=true;
  if(this.sync&&!key){
   this.skips++;
   if((this.decoder?.decodeQueueSize||0)<4)this.askIDR();
   return;
  }
  const bytes=data.subarray(6);
  try{
   if(key){
    const codec=(!this.settings.codec||this.settings.codec==='h264')?avcName(bytes):ML.profiles[this.settings.codec];
    if(!this.decoder||this.decoder.state==='closed'||codec!==this.codec){
     if(this.decoder&&this.decoder.state!=='closed')this.decoder.close();
     this.codec=codec;
     this.decoder=new VideoDecoder({output:f=>this.draw(f,f.timestamp/1000),error:()=>this.decoderError()});
     this.decoder.configure({codec,optimizeForLatency:true,hardwareAcceleration:'no-preference',codedWidth:this.settings.width,codedHeight:this.settings.height});
    }
    this.sync=false;
   }
   const stamp=Math.max((this.newestStamp||0)+1,Math.round(now*1000));
   this.newestStamp=stamp;
   this.decoder.decode(new EncodedVideoChunk({type:key?'key':'delta',timestamp:stamp,data:bytes}));
  }catch{this.decoderError()}
 }
 rawImage(ab){
  if(ab.byteLength<17)return;
  const begin=performance.now(),view=new DataView(ab);
  const w=view.getUint16(5),h=view.getUint16(7);
  if(!w||!h||w>1920||h>1200||((w|h)&1))return;
  const packed=view.getUint8(11),size=w*h*3/2;
  if(view.getUint8(9)>1||view.getUint8(10)>1||packed>1||view.getUint32(12)!==0)return;
  const source=new Uint8Array(ab,16);
  const bytes=packed?unpackPlanes(source,size):source;
  if(!bytes||bytes.byteLength!==size)return;
  this.bytes+=view.getUint32(1);this.rx++;
  const std=view.getUint8(10)?'bt709':'smpte170m';
  const colorSpace={primaries:std,transfer:'bt709',matrix:std,fullRange:!!view.getUint8(9)};
  const options={timestamp:Math.round(begin*1000),format:'I420',codedWidth:w,codedHeight:h,colorSpace};
  try{
   const frame=new window.VideoFrame(bytes,{...options,transfer:[bytes.buffer]});
   this.draw(frame,begin);
  }catch{
   if(!this.disposed&&++this.failures>2)this.failure(ML.t('无法显示原始画面，可在设置的设备信息中关闭原始画面传输后重试。'));
  }
 }
 async compatImage(ab){
  const bytes=new Uint8Array(ab,5);
  if(this.directJpeg){
   let decoder;
   try{
    decoder=new window.ImageDecoder({data:bytes,type:'image/jpeg',preferAnimation:false});
    const out=await decoder.decode({frameIndex:0});
    if(out?.image)return out.image;
   }catch{
    // Per-frame failures also take this route. Keep this session on the
    // interoperable path once a decoder has failed.
   }finally{decoder?.close()}
   this.directJpeg=false;
   if(this.presentation){this.presentation.stop();this.presentation=null;this.composited=0}
  }
  return createImageBitmap(new Blob([bytes],{type:'image/jpeg'}));
 }
 async compatFrame(ab){
  this.inflight=(this.inflight||0)+1;
  const token=this.imageCounter=(this.imageCounter||0)+1;
  const begin=performance.now();
  try{
   // Keep only the newest waiting image when the local renderer is slow.
   const image=await this.compatImage(ab);
   if(token>(this.presentedImage||0)){
    this.presentedImage=token;
    this.draw(image,begin);
   }else{image.close();this.skips++}
  }catch{
   if(!this.disposed&&++this.failures>2)this.failure(ML.t('无法显示兼容模式画面，请检查浏览器的 JPEG 支持。'));
  }finally{
   this.inflight--;
   const pending=this.pendingFrame;this.pendingFrame=null;
   if(!this.disposed&&pending)this.compatFrame(pending);
  }
 }
 askIDR(){
  const now=performance.now();if(this.idr&&now-this.idr<500)return;
  this.idr=now;this.send(new Uint8Array([7]));
 }
 decoderError(){
  if(this.disposed)return;
  if(++this.failures>2){this.failure(ML.t('浏览器解码失败，请在串流设置中选择兼容解码，重试 720p、30 FPS。'));return}
  this.sync=true;
  if(this.decoder&&this.decoder.state!=='closed')this.decoder.close();
  this.decoder=null;this.askIDR();
 }
 draw(frame,begin){
  let transferred=false;
  try{
   if(this.disposed||document.hidden)return;
   // In a decoder burst never repaint every superseded frame. Always
   // show the newest output, and bound the gap if the decoder stays busy.
   if(this.settings.lowLatency&&!this.settings.compat&&this.live&&Number.isFinite(frame.timestamp)){
    const period=1000/this.settings.fps,now=performance.now();
    if(this.newestStamp>frame.timestamp&&now-begin>period*.85&&now-this.lastFrame<Math.max(40,period*1.6)){
     this.obsolete=(this.obsolete||0)+1;this.skips++;return;
    }
   }
   const w=frame.displayWidth??frame.width,h=frame.displayHeight??frame.height;
   if(w<1||h<1||w>4096||h>2400){this.failure(ML.t('主机发来了不支持的画面尺寸。'));return}
   if(this.screen.width!==w||this.screen.height!==h){this.screen.width=w;this.screen.height=h}
   if(this.presentation&&(transferred=this.presentation.send(frame,begin)))return;
   this.ctx.drawImage(frame,0,0,w,h);
   this.processed(begin);
   this.rendered(1);
  }finally{if(!transferred)frame.close()}
 }
 processed(begin){
   const now=performance.now();
   if(Number.isFinite(begin)&&begin>0&&now>=begin){
    const elapsed=Math.min(5000,now-begin);
    this.totalDecodeMs+=elapsed;this.decodeCount++;
    this.decodeAvg=this.decodeAvg==null?elapsed:this.decodeAvg*.86+elapsed*.14;
   }
 }
 rendered(delta){
   if(this.disposed||document.hidden)return;
   this.lastFrame=performance.now();this.frames+=delta;this.failures=0;
   if(!this.live){
    this.live=true;clearTimeout(this.watchdog);
    this.begin=this.snapshot(this.lastFrame);this.samples=[this.begin];
    if(!this.native?.video&&this.settings.compat)this.toast(ML.t('正在使用车机兼容解码'));
    document.querySelector('#waiting').hidden=true;
    document.querySelector('#drop').hidden=false;
    this.screen.focus({preventScroll:true});this.renderTools();
    this.updateStats();this.first?.();
    if(window.MoonLayer)window.MoonLayer.idleTools(this);
    this.ribbon(false);this.syncSurface();
   }
 }
 dispose(){
  if(this.disposed)return;
  this.controls.releaseAll();this.live=false;this.disposed=true;
  clearInterval(this.nativeTimer);this.layoutObserver?.disconnect();this.nativeReady=false;
  this.tileCache=null;clearTimeout(this.idleTimer);
  if(this.paintFrame)cancelAnimationFrame(this.paintFrame);
  if(this.wakeTools)document.querySelector('#player').classList.remove('tools-idle');
  this.abort.abort();this.pendingFrame=null;
  this.presentation?.stop();this.presentation=null;
  clearTimeout(this.fade);clearTimeout(this.hideToast);clearTimeout(this.watchdog);clearInterval(this.rateTimer);clearInterval(this.padTimer);
  if(this.decoder&&this.decoder.state!=='closed')this.decoder.close();
  this.silence();
  this.worklet?.port.close();
  this.worklet?.disconnect();this.gain?.disconnect();this.context?.close().catch(()=>{});
  for(const id of ['#stats','#quickKeys','#gameControls','#mouseKeys','#drop','#toast'])document.querySelector(id).hidden=true;
  document.querySelector('#textInput').value='';
  this.screen.width=1;this.screen.height=1;
 }
};
