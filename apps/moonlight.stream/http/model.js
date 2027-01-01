// SPDX-License-Identifier: AGPL-3.0-or-later
// Shared by the player, touch UI and offline tests. No browser flags or fixture paths.
(function(scope) {
'use strict';
const version='2.5.2';
const locale=scope.MoonLocale||(typeof require==='function'&&require('./i18n.js'));
const t=locale.t;
const modes=[
 [960,540,3],[1280,720,6],[1600,900,9],[1920,1080,14],[1280,800,7],[1920,1200,16]
].map(([width,height,rate])=>({width,height,rate,id:width+'x'+height}));
const presets=[
 {get label(){return t('省流')},width:960,height:540,fps:30,kbps:3000},
 {get label(){return t('均衡')},width:1280,height:720,fps:30,kbps:6000},
 {get label(){return t('流畅')},width:1280,height:720,fps:60,kbps:10000},
 {get label(){return t('高清')},width:1920,height:1080,fps:60,kbps:24000}
];
const codecs={h264:'H.264',hevc:'HEVC',av1:'AV1'};
const profiles={h264:'avc1.64002A',hevc:'hev1.1.6.L123.B0',av1:'av01.0.09M.08'};
const defaults=Object.freeze({
 width:1280,height:720,fps:30,kbps:6000,codec:'auto',decoder:'auto',fit:'contain',stats:false,
 audio:true,volume:85,keepAudio:true,mode:'direct',sensitivity:130,mouseSwap:false,gamepad:true,
 padMode:'single',padSource:'auto',nativePad:true,nativeAudio:false,lowLatency:true,onScreen:false,rumble:true,padOpacity:78,deadzone:13,swapAB:false,hideTitles:false,art:true,
 language:'auto',details:true,condensed:false,compositor:true,planar:true
});
const one=(x,options,otherwise)=>options.includes(x)?x:otherwise;
const limit=(n,min,max,fallback)=>Number.isFinite(n)?Math.max(min,Math.min(max,Math.round(n))):fallback;
function normalize(v){
 const p=v&&typeof v==='object'?v:{},out={...defaults};
 for(const k in defaults)if(typeof defaults[k]==='boolean'&&typeof p[k]==='boolean')out[k]=p[k];
 // 2.5.0–2.5.1 saved true by default. Keep other preferences on upgrade.
 out.nativeAudio=false;
 const m=modes.find(m=>m.width===p.width&&m.height===p.height)||modes[1];
 Object.assign(out,{width:m.width,height:m.height,fps:p.fps===60?60:30,
  language:locale.preference(p.language),padMode:one(p.padMode,['single','multi'],'single'),padSource:one(p.padSource,['auto','1','2','3','4'],'auto'),
  kbps:limit(p.kbps,1000,60000,m.rate*1000),codec:one(p.codec,['auto','h264','hevc','av1'],'auto'),
  decoder:one(p.decoder,['auto','native','browser','compat'],p.compat?'compat':'auto'),
  fit:one(p.fit,['contain','fill','cover'],'contain'),volume:limit(p.volume,0,100,defaults.volume),
  mode:one(p.mode,['direct','pad','native'],'direct'),sensitivity:limit(p.sensitivity,50,250,defaults.sensitivity),
  deadzone:limit(p.deadzone,3,32,defaults.deadzone),padOpacity:limit(p.padOpacity,30,100,defaults.padOpacity)});
 if((out.decoder==='compat'||out.decoder==='native')&&out.codec==='av1')out.codec='h264';
 return out;
}
function rate(p){
 const m=modes.find(m=>m.width===p.width&&m.height===p.height)||modes[1];
 return Math.round(m.rate*(p.fps===60?1.7:1))*1000;
}
function summary(p){return p.height+'p · '+p.fps+' FPS · '+(p.kbps/1000)+' Mbps'}
// Parse locally. Resolving a hostname and selecting a route are engine jobs.
function ipv4(host){
 const octets=host.split('.');
 if(octets.length!==4||octets.some(s=>!/^(?:0|[1-9][0-9]{0,2})$/.test(s)||Number(s)>255))return '';
 if(host==='0.0.0.0'||host==='255.255.255.255'||(+octets[0]>=224&&+octets[0]<240))return '';
 return host;
}
function hostName(host){
 if(host.includes(':')){
  if(!/^[0-9a-f:.]+$/.test(host))return '';
  try{
   // URL normalizes IPv6 literals without resolving or contacting the host.
   const ip=new URL('http://['+host+']/').hostname.slice(1,-1);
   if(!ip||ip==='::'||/^ff[0-9a-f]{2}:/.test(ip))return '';
   const mapped=ip.match(/^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/);
   if(mapped){
    const [hi,lo]=mapped.slice(1).map(v=>parseInt(v,16));
    return ipv4([hi>>8,hi&255,lo>>8,lo&255].join('.'));
   }
   return ip;
  }catch{return ''}
 }
 if(/^[\d.]+$/.test(host))return ipv4(host);
 host=host.replace(/\.$/,'');
 if(host.length>253||/^(?:0x[0-9a-f]+|\d+)(?:\.(?:0x[0-9a-f]+|\d+))*$/.test(host))return '';
 return host.split('.').every(s=>/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(s))?host:'';
}
function address(raw){
 if(typeof raw!=='string')return '';
 const text=raw.trim();
 if(text.length>260||!/^[a-zA-Z0-9.\[\]:-]+$/.test(text))return '';
 let host=text.toLowerCase(),port;
 if(host.startsWith('[')){
  const m=host.match(/^\[([^\]]+)\](?::(\d+))?$/);
  if(!m||!m[1].includes(':'))return '';
  host=m[1];port=m[2];
 }else if(host.indexOf(':')>=0&&host.indexOf(':')===host.lastIndexOf(':')){
  [host,port]=host.split(':');
 }
 if(port!==undefined&&(!/^[1-9][0-9]{3,4}$/.test(port)||+port<1029||+port>65514))return '';
 host=hostName(host);
 if(!host||!port||port==='47989')return host;
 return (host.includes(':')?'['+host+']':host)+':'+port;
}
function ipHint(v){
 v=String(v||'').trim();
 if(!v)return t('请输入 Sunshine 电脑的地址。');
 if(/[\/@?#\s]/.test(v))return t('只填电脑 IP 或主机名，不含网址前缀或路径。');
 if((v.includes(']')&&v.includes(']:'))||v.split(':').length===2){
  const i=v.lastIndexOf(':');
  if(address(v.slice(0,i)))return t('基准端口范围 1029–65514，默认 47989 可省略。');
 }
 if(v.includes(':')||v.includes('['))return t('请核对 IPv6 地址，指定端口时使用 [地址]:端口。');
 if(/^[\d.]+$/.test(v))return t('请输入四段有效的单播 IP，每段 0–255，不加前导零。');
 return t('请检查主机名。支持字母、数字、短横线和点。');
}
function networkAdvice(m){
 if(m.ok)return t('主机服务已响应。请继续配对或打开电脑，实际串流后再检查音视频和输入。');
 if(m.stage==='dns')return t('请先填电脑的数字 IP 地址。若能连通，请核对车机的名称解析设置。');
 if(m.stage==='storage')return t('请检查应用数据目录。此时尚未连接电脑。');
 if(m.stage==='tls'||m.stage==='pair')return t('请先核实电脑身份、证书及原有配对记录。');
 if(!m.record&&m.base===47990)return t('47990 通常是管理网页端口。请用 Sunshine 的基准端口，默认 47989 可省略。');
 if(m.tcp)return t('TCP 已经连通。请检查该端口是否为 Sunshine 服务，以及它能否返回主机信息。');
 if(m.reason==='denied')return t('请检查 PlaidBox 网络权限与当前网络的访问策略。');
 if(m.relation==='self')return t('这个地址属于车机本身。请改填运行 Sunshine 的电脑地址。');
 if(m.reason==='refused')return t('端口拒绝了连接。请在目标电脑核对 Sunshine 进程、绑定地址和实际监听端口。');
 if(m.overlay&&!m.tun)return t('未确认系统隧道。使用商店版 Tailscale 时，请核对运行模式。独立用户态连接未必能供其他应用直接使用。');
 if(m.overlay)return t('请在 Tailscale 中核对两端在线状态、目标地址和访问规则。接口可见不保证对端可达。');
 if(m.relation==='same')return t('源地址与电脑在同一网段。请用同一 Wi-Fi 的手机测试该电脑。若手机也失败，优先核对主机监听、入站规则及路由器隔离。');
 if(m.relation==='different')return t('源地址与电脑在不同网段。请核对车机连接的 Wi-Fi、电脑 IP 和跨网段路由。');
 return t('请用同一 Wi-Fi 的手机测试这台电脑。若手机也连不上，请先核对主机端口、入站规则和路由器隔离。');
}
function selectMode(input,caps,host){
 const p=normalize(input);
 const available=k=>!!caps[k]&&(k==='h264'||host[k]===true);
 let kind=p.codec==='auto'?['h264','av1','hevc'].find(available):p.codec;
 if(p.decoder==='compat'||p.decoder==='native')kind=p.codec==='hevc'?'hevc':'h264';
 if(kind&&kind!=='h264'&&!host[kind])return {error:t('主机没有开启 {0} 编码，请在设置中选择自动。',codecs[kind])};
 if(kind==='av1'&&!caps.av1)return {error:t('此浏览器不支持 AV1 解码，请切换为自动或 H.264。')};
 const compat=p.decoder==='compat'||!kind||!caps[kind];
 if(p.decoder==='browser'&&compat)return {error:t('当前浏览器无法解码所选视频，请选择自动或兼容解码。')};
 const planar=compat&&p.planar&&caps.planar===true;
 const needsLimit=compat&&!planar&&(p.fps>30||p.height>1080);
 if(compat&&!planar){
  if(p.height>1080){p.width=1280;p.height=800}
  p.fps=30;
 }
 return {...p,codec:kind||'h264',compat,planar,needsLimit};
}
function supportI420(){
 if(typeof scope.VideoFrame!=='function')return false;
 try{
  const probe=new scope.VideoFrame(new Uint8Array(6),{timestamp:0,codedWidth:2,codedHeight:2,format:'I420'});
  probe.close();return true;
 }catch{return false}
}
async function detect(p){
 const out={h264:false,hevc:false,av1:false,planar:supportI420()};
 if(!scope.VideoDecoder||!scope.EncodedVideoChunk)return out;
 await Promise.all(Object.entries(profiles).map(async([name,codec])=>{
  try{
   const spec={codec,codedWidth:p.width,codedHeight:p.height,optimizeForLatency:true,hardwareAcceleration:'no-preference'};
   out[name]=!!(await scope.VideoDecoder.isConfigSupported(spec)).supported;
  }catch{}
 }));
 return out;
}
function library(items,meta,current,filter,query){
 const score=id=>id===current?-2:meta.stars.includes(id)?-1:0;
 const keyword=query.toLocaleLowerCase().trim(),recent=meta.recent;
 return items.filter(a=>{
  if(a.id!==current&&meta.hidden.includes(a.id)!==(filter==='hidden'))return false;
  if(filter==='hidden'&&a.id===current&&!meta.hidden.includes(a.id))return false;
  if(filter==='fav'&&!meta.stars.includes(a.id))return false;
  if(filter==='recent'&&!recent.includes(a.id))return false;
  if(keyword&&!a.title.toLocaleLowerCase().includes(keyword))return false;
  return true;
 }).sort((a,b)=>filter==='recent'?recent.indexOf(a.id)-recent.indexOf(b.id):
  score(a.id)-score(b.id)||a.title.localeCompare(b.title,'zh-CN',{numeric:true}));
}
function profile(p){
 function ids(v){return Array.isArray(v)?[...new Set(v.filter(i=>Number.isSafeInteger(i)&&i>0&&i<=2147483647))].slice(0,2048):[]}
 return {label:typeof p?.label==='string'?p.label.slice(0,36):'',stars:ids(p?.stars),
  hidden:ids(p?.hidden),recent:ids(p?.recent).slice(0,12),direct:ids([p?.direct])[0]||0};
}
function coords(box,width,height,fit,x,y,allowOutside){
 if(!box.width||!box.height||!width||!height)return null;
 const scale=(fit==='cover'?Math.max:Math.min)(box.width/width,box.height/height);
 const w=fit==='fill'?box.width:width*scale,h=fit==='fill'?box.height:height*scale;
 const u=(x-box.left-(box.width-w)/2)/w,v=(y-box.top-(box.height-h)/2)/h;
 if(!allowOutside&&(u<0||u>1||v<0||v>1))return null;
 return [u,v].map(c=>Math.max(0,Math.min(1,c)));
}
function pads(api=scope.navigator){
 try{return Array.from(api?.getGamepads?.()||[]).filter(g=>g?.connected&&g.mapping==='standard').slice(0,4)}
 catch{return []}
}
// A single physical controller may be reported as multiple standard
// inputs. Gamepad.id names a model, not a physical device. Never use that
// string alone to collapse two real players in multiplayer.
class PadRouter{
 constructor(){this.reset()}
 reset(){this.index=null;this.name='';this.strength=0}
 activity(g,dead){
  for(let i=0;i<Math.min(g.buttons.length,17);i++){
   const b=g.buttons[i];
   if(b?.pressed||((i===6||i===7)&&b?.value>.32))return 2;
  }
  for(let i=0;i<Math.min(g.axes.length,4);i++)if(Math.abs(g.axes[i])>dead)return 1;
  return 0;
 }
 select(inputs,opt){
  if(opt.padMode==='multi'){this.reset();return inputs.slice(0,4)}
  if(!inputs.length){this.reset();return []}
  if(opt.padSource&&opt.padSource!=='auto'){
   this.reset();
   const manual=inputs[Number(opt.padSource)-1];
   return manual?[manual]:[];
  }
  let selected=inputs.find(g=>g.index===this.index&&(g.id||'')===this.name);
  if(!selected){this.reset();selected=inputs[0]}
  // A button outranks axis drift. Once a button is seen, stay on this
  // channel until disconnection, even if the other channel lags a poll.
  if(this.strength<2&&inputs.length>1){
   const dead=Math.max(.24,(opt.deadzone||13)/100);
   let score=Math.max(this.strength,this.activity(selected,dead));
   for(const g of inputs){
    if(g===selected||score===2)continue;
    const next=this.activity(g,dead);
    if(next>score){score=next;selected=g}
   }
   this.strength=score;
  }else if(this.strength<2){
   this.strength=Math.max(this.strength,this.activity(selected,.24));
  }
  this.index=selected.index;this.name=selected.id||'';
  return [selected];
 }
}
function launchPadMask(opt,raw){
 const count=opt.gamepad?new PadRouter().select(raw,opt).length:0;
 return (1<<Math.max(count,opt.onScreen?1:0))-1;
}
function padAction(g){
 if(!g)return '';
 const held=i=>g.buttons[i]?.pressed;
 if(held(1))return 'back';
 if(held(0))return 'pick';
 if(held(2))return 'menu';
 if(held(3))return 'refresh';
 const [x,y]=g.axes;
 if(held(12)||y<-.68)return 'ArrowUp';
 if(held(13)||y>.68)return 'ArrowDown';
 if(held(14)||x<-.68)return 'ArrowLeft';
 if(held(15)||x>.68)return 'ArrowRight';
 return '';
}
function counters(value){
 const a=String(value).split(',').map(Number);
 if((a.length!==17&&a.length!==18)||a.some(x=>!Number.isSafeInteger(x)||x< -1||x>4294967295))return null;
 const [rtt,jitter,host,received,gaps,bytes,packets,recovered,failed,invalid,audioBytes,audioPackets,samples,idr,ooo,audioRecovered,audioFailed,omitted=0]=a;
 if(omitted<0)return null;
 return {rtt,jitter,host:host/10,received,gaps,bytes,packets,recovered,failed,invalid,audioBytes,audioPackets,samples,idr,ooo,audioRecovered,audioFailed,omitted};
}
// The old decoder remains a negotiated fallback. A native request never
// changes the codec after Sunshine has started, or an existing multi-pad map.
function nativeOptions(p){
 const video=(p.codec==='av1'||p.compat&&!p.planar)?0:p.decoder==='native'?2:p.decoder==='auto'?1:0;
 const pad=!!(p.nativePad&&p.gamepad&&p.padMode==='single'&&p.padSource==='auto');
 return {nativeVideo:video,nativeAudio:false,nativePad:pad,padDeadzone:p.deadzone,padSwap:!!p.swapAB};
}
function nativeMetrics(raw){
 if(typeof raw!=='string'||raw.length>420||!/^\d+(,\d+){26}$/.test(raw))return null;
 const a=raw.split(',').map(Number);
 if(a[0]!==1||a.some(x=>!Number.isSafeInteger(x)||x>4294967295)||a[1]>9||a[2]>9||
    a[4]>1||a[6]>a[5]||a[13]>5||a[20]>4||a[21]>1)return null;
 const [,video,reason,hwFrames,softGL,rx,shown,skipped,bytes,last,decode,mean,p95,
   audio,pcm,queued,gaps,dropped,quantum,callbacks,devices,pad,events,evLast,evPeak,evCount,evMean]=a;
 return {video,reason,hwFrames,softGL,rx,shown,skipped,bytes,last,decode,mean,p95,
   audio,pcm,queued,gaps,dropped,quantum,callbacks,devices,pad,events,evLast,evPeak,evCount,evMean};
}
function nativeLabels(n){
 if(!n?.video)return null;
 const decodeLabel=[1,2,4,6,8].includes(n.video)&&n.hwFrames?'VA-API':'FFmpeg CPU';
 const outputLabel=n.video===1?'EGL · DMA-BUF':n.video<4?(n.softGL?'EGL · CPU':'EGL · GLES'):
                   n.video<6?'X11 · MIT-SHM':n.video<8?'X11':'X11 · XRender';
 return {decodeLabel,outputLabel};
}
function nativeReason(n){
 if(!n?.reason)return '';
 return ['',t('未检测到 GPU 渲染设备'),t('VA-API 初始化失败'),t('未找到本机解码库'),
    t('未匹配到应用窗口'),t('原生渲染不可用'),t('本机不支持该格式'),
    t('解码出错，已回退'),t('渲染出错，已回退'),t('渲染初始化超时')][n.reason]||'';
}
function layoutPacket(flags,fit,volume,width,height,boxes){
 const clips=[];
 if(!(width>0&&height>0))flags=0;
 for(const r of boxes||[]){
  if(!flags||clips.length>=24)break;
  if(!(r.width>0&&r.height>0))continue;
  const x=Math.max(0,Math.floor((r.left-1)*65535/width));
  const y=Math.max(0,Math.floor((r.top-1)*65535/height));
  const x2=Math.min(65535,Math.ceil((r.right+1)*65535/width));
  const y2=Math.min(65535,Math.ceil((r.bottom+1)*65535/height));
  if(x2>x&&y2>y)clips.push([x,y,x2-x,y2-y]);
 }
 const a=[13,flags&15,fit==='cover'?1:fit==='fill'?2:0,limit(volume,0,100,0),clips.length];
 for(const r of clips)for(const n of r)a.push(n>>8,n&255);
 return new Uint8Array(a);
}
const model=Object.freeze({nativeOptions,nativeMetrics,nativeLabels,nativeReason,layoutPacket,version,locale,t,modes,presets,codecs,profiles,defaults,normalize,rate,summary,address,ipHint,networkAdvice,selectMode,detect,library,profile,coords,pads,PadRouter,launchPadMask,padAction,counters});
if(typeof module!=='undefined')module.exports=model;
scope.ML=model;
})(globalThis);
