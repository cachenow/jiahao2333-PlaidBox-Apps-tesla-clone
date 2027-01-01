// SPDX-License-Identifier: AGPL-3.0-or-later
// PlaidBox launches the Dock bootstrap. The companion serves a private origin
// so the WebSocket never accepts another app sharing the Dock's HTTP port.
(() => {
'use strict';
const $=s=>document.querySelector(s);
const ui=MoonUI,{icon,safe,btn,tool,row,menu,badge}=ui;
const shell=$('#shell'),main=$('#main'),sheet=$('#sheet'),content=$('#content');
const root='127.0.0.1:49542';
function localize(language){
 const next=ML.locale.select(language);
 if(document.documentElement.lang!==(next==='zh'?'zh-CN':'en'))ML.locale.staticText(document);
 paintSize();
}
if(location.host!==root){
 const deadline=performance.now()+10000;
 const retry=()=>{
  if(performance.now()<deadline){setTimeout(probe,480);return}
  main.innerHTML=ui.message('link',ML.t('本机服务尚未启动'),ML.t('请检查 PlaidBox 的伴生服务权限。'),btn(ML.t('重新连接'),'retry','primary','refresh'));
  main.querySelector('button').onclick=()=>location.reload();
 };
 function probe(){
  const ping=new Image();
  let done=false;
  const finish=success=>{
   if(done)return;done=true;clearTimeout(timeout);
   if(success)location.replace('http://'+root+'/?v='+ML.version);else retry();
  };
  const timeout=setTimeout(()=>finish(false),1400);
  ping.onload=()=>finish(true);ping.onerror=()=>finish(false);
  ping.src='http://'+root+'/logo.svg?boot='+Date.now();
 }
 probe();return;
}
const read=(key,fallback)=>{try{return JSON.parse(localStorage.getItem(key))??fallback}catch{return fallback}};
function write(key,value){
 try{localStorage.setItem(key,JSON.stringify(value));return true}
 catch{notice(ML.t('无法保存偏好，本次退出后设置将丢失。'));return false}
}
const prefsKey='moonlight.settings.2',lastKey='moonlight.last.1',profileKey=a=>'moonlight.library.2.'+a;
let prefs=ML.normalize(read(prefsKey,read('moonlight.settings.1',null))),draft,configTab='video',caps={},capId=0;
let ws,nativeAvailable=false,ready=false,bootTimer,reconnectTimer,active,busyCount=0,player,toaster,dialogTimer;
let page='boot',returnPage='hosts',hosts=[],seen=[],catalog=0,lib=null,profile=null,selected=null,entry='',target='',directId=0;
let filter='all',query='',shown=40,discoveryNote='',scanning=false,pendingApp=null;
let imageObserver=null,queueTimer,queued=new Set(),requested=new Set();
let recovery=0,afterWake=false,lastReport=null;
const urls=new Map();

// This same button moves from the existing header to the player overlay.
// Window messages are local to the companion. They never replace "play".
const sizeButton=$('#windowToggle');
let maximized=true,changingSize=false,sizeDeadline,sizeRefresh,lastTap=-Infinity;
function paintSize(){
 const label=maximized?ML.t('缩小窗口'):ML.t('放大窗口');
 const action=maximized?'restoreWindow':'expandWindow';
 sizeButton.title=label;sizeButton.setAttribute('aria-label',label);
 sizeButton.disabled=!ready||changingSize;
 const face=$('#windowGlyph');
 if(face.dataset.shape!==action){face.dataset.shape=action;face.innerHTML=icon(action)}
}
function sizeProblem(){
 const text=ML.t('暂时无法切换窗口大小，请稍后重试。');
 if(player)player.toast(text);else notice(text);
}
function clearSizeRequest(){
 clearTimeout(sizeDeadline);clearTimeout(sizeRefresh);changingSize=false;
}
function readSize(){
 if(ready&&!changingSize&&!document.hidden)send({op:'window-state'});
}
function sizeReply(r){
 if(!r.toggle&&changingSize)return;
 if(r.toggle){
  if(!changingSize)return;
  clearSizeRequest();
  if(!r.ok){sizeProblem();sizeRefresh=setTimeout(readSize,320)}
 }
 if(r.ok&&typeof r.maximized==='boolean')maximized=r.maximized;
 paintSize();
}
// QtCar may resize while a touch is being released. Use the action the
// user pressed, even if the system finishes before Chromium emits click.
let sizePress=null;
sizeButton.addEventListener('pointerdown',e=>{
 if(e.isPrimary&&e.button===0)sizePress={expand:!maximized,time:performance.now()};
});
sizeButton.addEventListener('pointercancel',()=>{sizePress=null});
sizeButton.addEventListener('click',e=>{
 e.preventDefault();e.stopPropagation();
 const now=performance.now(),press=sizePress;
 sizePress=null;
 if(document.hidden||sheet.open||!ready||changingSize||now-lastTap<420)return;
 const expand=e.detail>0&&press&&now-press.time<2000?press.expand:!maximized;
 lastTap=now;clearTimeout(sizeRefresh);
 if(player?.live){
  player.controls.cancelPointers();
  if($('#quickKeys').hidden)$('#screen').focus({preventScroll:true});
 }
 changingSize=true;paintSize();
 if(!send({op:expand?'window-maximize':'window-restore'})){sizeReply({toggle:true,ok:false});return}
 sizeDeadline=setTimeout(()=>{sizeReply({toggle:true,ok:false});readSize()},2600);
});
window.addEventListener('resize',()=>{
 clearTimeout(sizeRefresh);
 sizeRefresh=setTimeout(readSize,320);
});

localize(prefs.language);
const metadata=addr=>ML.profile(read(profileKey(addr),null));
const allPCs=()=>hosts.concat(seen.filter(x=>!hosts.some(y=>x.address===y.address)));
const pcName=pc=>metadata(pc.address).label||pc.name;
const appById=id=>lib?.apps.find(a=>a.id===+id);
const saveProfile=()=>write(profileKey(lib.address),profile);
function notice(t){
 const el=$('#notice');
 el.textContent=t;el.hidden=!t;clearTimeout(toaster);
 if(t)toaster=setTimeout(()=>el.hidden=true,3200);
}
function dialog(title,markup,kind='',allow=true){
 notice('');clearInterval(dialogTimer);
 sheet.className=kind;
 content.innerHTML=`<div class="sheet-title"><h2 id="heading" dir="auto">${safe(title)}</h2>${allow?tool('close','close',ML.t('关闭')):''}</div>${markup}`;
 if(!sheet.open)sheet.showModal();
 sheet.scrollTop=0;
}
function hide(){
 clearInterval(dialogTimer);
 if(sheet.open)sheet.close();content.replaceChildren();
 if(player?.live)$('#screen').focus({preventScroll:true});
}
function summary(){
 $('#summary').innerHTML=prefs.details?icon('monitor')+ML.summary(prefs)+'<i></i>'+(prefs.decoder==='native'?ML.t('优先原生渲染'):prefs.decoder==='compat'?ML.t('兼容解码'):prefs.codec==='auto'?ML.t('自动编码'):ML.codecs[prefs.codec]):'';
 $('#summary').disabled=!prefs.details;
 document.documentElement.classList.toggle('compact-grid',prefs.condensed);
}
function updateCaps(p){
 const id=++capId;
 ML.detect(p).then(c=>{if(id!==capId)return;caps=c;if(page==='settings'&&configTab==='system')renderSettings()});
}
function view(name,markup,reset=true){
 page=name;shell.hidden=false;shell.dataset.page=name;main.innerHTML=markup;
 if(reset)main.scrollTop=0;
}
function clearImages(){
 imageObserver?.disconnect();imageObserver=null;
 clearTimeout(queueTimer);queued.clear();requested.clear();
 urls.forEach(u=>URL.revokeObjectURL(u));urls.clear();
}
function renderHosts(reset=true){
 const pcs=allPCs();
 ui.header(ML.t('电脑'),'',tool('refresh','refresh',ML.t('刷新电脑'))+tool('plus','add',ML.t('添加电脑'))+ui.helpTools());
 view('hosts',ui.computers(pcs,metadata,discoveryNote?discoveryNote():'',scanning),reset);
}
function available(m){
 if(m.catalog!==catalog)return;
 const index=hosts.findIndex(pc=>pc.address===m.address);
 if(index<0)return;
 const pc=hosts[index];
 Object.assign(pc,m);
 if(page!=='hosts')return;
 const node=main.querySelector('[data-index="'+index+'"]');
 if(node){
  const focus=node.contains(document.activeElement);
  node.outerHTML=ui.hostTile(pc,metadata(pc.address),index);
  if(focus)main.querySelector('[data-index="'+index+'"] .host-pick')?.focus({preventScroll:true});
 }
}
function requestImages(){
 if(!lib||page!=='library'||!prefs.art||!ready)return;
 if(active){if(active.op==='details'||active.op==='diagnose')queueTimer=setTimeout(requestImages,360);return}
 const list=Array.from(queued).slice(0,10);
 if(!list.length)return;
 for(const id of list){queued.delete(id);requested.add(id)}
 send({op:'images',catalog:lib.catalog,images:list});
 if(queued.size)queueTimer=setTimeout(requestImages,450);
}
function showCover(el,url){
 el.onload=()=>{el.hidden=false};
 el.onerror=()=>{el.hidden=true};
 el.loading='eager';el.src=url;
}
function receiveCover(ab){
 if(!lib||!prefs.art||ab.byteLength<18||ab.byteLength>1048585)return;
 const data=new DataView(ab);
 if(data.getUint32(1)!==lib.catalog)return;
 const id=data.getUint32(5);
 if(!requested.has(id)||urls.has(id))return;
 const type=data.getUint8(9)===137?'image/png':'image/jpeg';
 const url=URL.createObjectURL(new Blob([new Uint8Array(ab,9)],{type}));
 if(urls.size>=64){
  const oldest=urls.keys().next().value;
  URL.revokeObjectURL(urls.get(oldest));urls.delete(oldest);requested.delete(oldest);
 }
 urls.set(id,url);
 const img=$('[data-cover="'+id+'"]');
 if(img&&img.dataset.near)showCover(img,url);
}
function paintGrid(){
 if(page!=='library')return;
 const result=ML.library(lib.apps,profile,lib.current,filter,query);
 const grid=$('#grid');
 imageObserver?.disconnect();clearTimeout(queueTimer);queued.clear();
 if(result.length){
  grid.className='app-grid';
  grid.innerHTML=result.slice(0,shown).map((a,i)=>ui.appTile(a,i,lib.current,profile,prefs)).join('');
 }else{
  grid.className='none';
  const reason=query?ML.t('没有匹配的应用'):{fav:ML.t('还没有收藏'),recent:ML.t('暂无最近使用的应用'),hidden:ML.t('没有隐藏的应用'),all:ML.t('暂无可用应用')}[filter];
  const tip=query?ML.t('试试其他名称。'):filter==='fav'?ML.t('长按封面即可收藏。'):filter==='recent'?ML.t('启动过的应用会显示在这里。'):ML.t('请在电脑的 Sunshine 中添加应用，或检查隐藏列表。');
  grid.innerHTML=ui.message(query?'search':'grid',reason,tip,btn(ML.t('查看全部'),'reset-filter','flat'));
 }
 $('#moreApps').innerHTML=result.length>shown?btn(ML.t('显示更多应用'),'more','secondary','down'):'';
 if(!prefs.art)return;
 function need(el){
  const id=+el.dataset.cover;
  el.dataset.near='1';
  if(urls.has(id)){
   const url=urls.get(id);urls.delete(id);urls.set(id,url);
   showCover(el,url);return;
  }
  if(requested.has(id))return;
  queued.add(id);clearTimeout(queueTimer);queueTimer=setTimeout(requestImages,60);
 }
 if(window.IntersectionObserver){
  imageObserver=new IntersectionObserver(entries=>{
   for(const info of entries){
    if(!info.target.isConnected)continue;
    const img=info.target.querySelector('[data-cover]');
    if(!img)continue;
    if(info.isIntersecting)need(img);
    else{
     delete img.dataset.near;img.hidden=true;img.onload=img.onerror=null;
     img.removeAttribute('src');queued.delete(+img.dataset.cover);
    }
   }
  },{root:main,rootMargin:'220px'});
 }
 for(const img of grid.querySelectorAll('[data-cover]'))imageObserver?imageObserver.observe(img.parentElement):need(img);
}
function renderLibrary(reset=true){
 const label=profile.label||lib.name;
 ui.header(label,ui.topBack(ML.t('电脑')),(lastReport?.address===lib.address?tool('chart','report',ML.t('上次串流统计')):'')+tool('refresh','refresh',ML.t('刷新应用'))+tool('info','details',ML.t('电脑详情'))+ui.helpTools());
 view('library',ui.appShell(lib,profile,filter,query),reset);
 $('#search').addEventListener('input',e=>{query=e.target.value;shown=40;paintGrid()});
 paintGrid();
}
function renderSettings(reset=false){
 localize(draft.language);summary();
 const scroll=$('#settings-body')?.scrollTop||0;
 ui.header(ML.t('设置'),ui.topBack(returnPage==='library'?ML.t('应用列表'):ML.t('电脑')),btn(ML.t('取消'),'back','flat small')+btn(ML.t('保存'),'save','primary small','check'));
 view('settings',ui.config(draft,configTab,caps),reset);
 if(!reset)$('#settings-body').scrollTop=scroll;
}
function settings(tab='video'){
 if(!ready||active||player)return;
 hide();returnPage=page==='library'?'library':'hosts';
 draft={...prefs};configTab=tab;renderSettings(true);updateCaps(draft);
}
function back(){
 if(sheet.open){dismiss();return}
 if(player){confirmQuit();return}
 if(page==='settings'){
  localize(prefs.language);summary();updateCaps(prefs);
  if(returnPage==='library'&&lib)renderLibrary();else renderHosts();
 }else if(page==='library')home();
}
function home(){
 if(ready&&!player&&!active){hide();clearImages();request({op:'hosts'},true)}
}
function pcMenu(pc){
 if(!pc)return;selected=pc;
 dialog(pcName(pc),`<div class="subtitle">${badge(pc)}<span>${safe(pc.address)}</span></div>`+
 menu([[ML.t('查看所有应用'),'all-apps','grid'],[ML.t('连接诊断'),'test','signal'],[ML.t('电脑详情'),'details','info'],
       [ML.t('重命名电脑'),'rename','edit'],[ML.t('移除电脑'),'forget-prompt','trash',true]]));
}
function showDetails(m){
 dialog(pcName(m),`<div class="subtitle">${badge({...m,online:true})} ${ML.t('已配对')}</div>
  ${row(ML.t('电脑名称'),m.name)}${row(ML.t('连接地址'),m.address)}${row(ML.t('主机服务'),m.sunshine?'Sunshine':'GameStream')}
  ${row(ML.t('协议版本'),m.protocol)}${row(ML.t('安全请求耗时'),m.elapsed+' ms')}
  ${row(ML.t('主机视频编码'),['H.264',m.hevc&&'HEVC',m.av1&&'AV1'].filter(Boolean).join(' · '))}
  ${row(ML.t('主机会话'),m.current?appById(m.current)?.title||ML.t('正在运行'):ML.t('空闲'))}
  <p class="tip">${ML.t('已通过配对证书验证。请求耗时包含安全握手，串流中的网络往返时间可在性能统计中查看。')}</p>
  <div class="actions">${btn(ML.t('连接诊断'),'test','secondary','signal')+btn(ML.t('完成'),'close','primary')}</div>`);
}
function rename(){
 const name=pcName(selected);
 dialog(ML.t('重命名电脑'),`<form id="rename-form"><p>${ML.t('新名称只在这台车机上显示。')}</p>
  <input id="alias" aria-label="${ML.t('电脑名称')}" maxlength="36" autocomplete="off" spellcheck="false" value="${safe(name)}">
  <div class="actions"><button type="button" data-action="close">${ML.t('取消')}</button><button type="submit" class="primary">${ML.t('保存名称')}</button></div></form>`,'edit-sheet');
 $('#rename-form').onsubmit=e=>{
  e.preventDefault();
  const value=$('#alias').value.trim().replace(/[\u0000-\u001f\u007f\u202a-\u202e\u2066-\u2069]/g,'');
  const a=selected.address;
  if(write(profileKey(a),{...metadata(a),label:value})){hide();renderHosts(false)}
 };
 const field=$('#alias');field.focus();field.select();
}
let addressDrafts=['',''],addressMode=0;
const keypadAddress=value=>/^[0-9.]{0,15}(?::\d{0,5})?$/.test(value);
function addPC(initial=''){
 const mode=keypadAddress(initial)?0:1;
 addressDrafts=['',''];addressDrafts[mode]=initial;
 addressEditor(mode);
}
function addressEditor(mode){
 addressMode=mode;entry=addressDrafts[mode];
 // For IPv4 we keep the car's system keyboard out of the way. The text
 // editor also accepts an IP, pasted hostnames, and bracketed IPv6 ports.
 const field=mode?`<input id="host-entry" type="text" maxlength="260" inputmode="url" autocapitalize="none" spellcheck="false" autocomplete="off"
    aria-label="${ML.t('主机名或 IP 地址')}" placeholder="gaming-pc.example.ts.net" value="${safe(entry)}">
    <p class="address-note">${ML.t('使用系统能解析的主机名，或直接输入 IP。IPv6 指定端口时请写成 [地址]:端口。')}</p>`:
  `<output aria-live="polite" aria-label="${ML.t('电脑地址')}" id="entry"></output>
   <div id="digits">${['1','2','3','4','5','6','7','8','9','.','0','del'].map(k=>
    `<button data-digit="${k}" aria-label="${k==='del'?ML.t('退格'):k}">${k==='del'?icon('erase'):k}</button>`).join('')}</div>`;
 dialog(ML.t('添加电脑'),`<div class="address-modes" role="group" aria-label="${ML.t('输入方式')}">
    <button data-action="ipv4" aria-pressed="${!mode}">IPv4 · Tailscale</button>
    <button data-action="hostname" aria-pressed="${!!mode}">${ML.t('主机名 · IPv6')}</button>
   </div>
   <p class="address-lead">${mode?ML.t('输入电脑的主机名或 IPv6 地址。'):ML.t('输入电脑的 Wi-Fi 地址或 Tailscale IP。')}</p>
   ${field}<div id="ipError" role="alert"></div>
   <div class="actions address-buttons">${mode?'':`<button data-digit=":" aria-label="${ML.t('端口分隔符')}">${ML.t('端口　:')}</button>`}${btn(ML.t('诊断'),'diagnose','secondary','signal')}${btn(ML.t('下一步'),'probe','primary','arrow')}</div>`,mode?'address-form':'keypad');
 if(!mode){paintEntry();return}
 const box=$('#host-entry');
 box.addEventListener('input',()=>{entry=box.value;addressDrafts[1]=entry;$('#ipError').textContent=''});
 box.addEventListener('keydown',e=>{if(e.key==='Enter'&&!e.isComposing){e.preventDefault();probe()}});
 box.focus({preventScroll:true});box.setSelectionRange(entry.length,entry.length);
}
function paintEntry(){
 const line=$('#entry');line.textContent=entry;line.classList.toggle('placeholder',!entry);
 addressDrafts[0]=entry;$('#ipError').textContent='';
}
function digit(k){
 if(!sheet.open||!$('#entry'))return;
 if(k==='del')entry=entry.slice(0,-1);
 else if(k==='clear')entry='';
 else if(/^[0-9.:]$/.test(k)&&entry.length<21){
  if(k===':'&&entry.includes(':'))return;
  if(k==='.'&&(entry.includes(':')||entry.split('.').length>3))return;
  entry+=k;
 }
 paintEntry();
}
function probe(test=false){
 const address=ML.address(entry);
 if(!address){$('#ipError').textContent=ML.ipHint(entry);return}
 if(test)diagnose(address);else openAddress(address);
}
function diagnose(address){
 if(!address||active||!ready)return;
 entry=address;
 request({op:'diagnose',address});
}
function networkPanel(m){
 entry=m.address;
 const stage={dns:ML.t('名称解析'),storage:ML.t('配对记录'),tcp:ML.t('TCP 连接'),tls:ML.t('加密握手'),pair:ML.t('配对验证'),serverinfo:ML.t('Sunshine 响应')}[m.stage];
 const tun=m.tun?ML.t('可见'):m.known?ML.t('未检测到'):ML.t('无法读取');
 const note=ML.networkAdvice(m);
 const network={same:ML.t('与目标同网段'),different:ML.t('与目标不同网段'),self:ML.t('目标是本机')}[m.relation];
 const details=m.ambiguous?ML.t('多个接口共用'):m.source||(m.local?ML.t('未匹配'):ML.t('尚未取得'));
 const previous=lastReport?.address===m.address?lastReport:null;
 const action=page==='library'&&lib?.address===m.address?btn(ML.t('完成'),'close','primary'):
    m.ok?btn(m.paired?ML.t('打开电脑'):ML.t('继续配对'),'network-open','primary','arrow'):btn(ML.t('再试一次'),'retest','primary','refresh');
 dialog(ML.t('连接诊断'),`<div class="network-outcome ${m.ok?'pass':'fail'}">${icon(m.ok?'check':'alert')}<div>
   <h3>${safe(m.ok?ML.t('主机服务可用'):ML.t('{0}未完成',stage))}</h3><p>${safe(m.message)}</p></div></div>`+
  row(ML.t('连接地址'),m.address)+(m.peer&&m.peer!==m.address?row(m.tcp?ML.t('实际连接 IP'):ML.t('目标 IP'),m.peer):'')+
  row(ML.t('服务端口'),m.protocol+' · '+m.port+(m.tcp?ML.t(' · 已连接'):m.stage==='dns'||m.stage==='storage'?ML.t(' · 未测试'):ML.t(' · 未连通')))+
  (m.local?row(ML.t('本次 TCP 源地址'),m.local):'')+
  row(ML.t('源地址所属接口'),details)+(network?row(ML.t('网段对照'),network):'')+
  (m.overlay||m.tun?row(ML.t('Tailscale 接口'),m.tun?ML.t('tailscale0 · 可见'):tun):'')+
  (m.ok?row(ML.t('电脑名称'),m.name)+row(ML.t('配对状态'),m.paired?ML.t('已验证'):ML.t('等待配对')):'')+
  row(ML.t('本次请求耗时'),m.elapsed+' ms')+
  (previous?row(ML.t('上次串流'),ML.t('{0} 帧',previous.frames)+' · '+(previous.audio?ML.t('已收到音频'):ML.t('未收到音频'))):'')+
  `<p class="tip">${safe(note)}</p><div class="actions">${btn(ML.t('修改地址'),'edit')}${action}</div>`,'diagnostics');
}
function openAddress(address,skip=false){
 if(active||!ready)return;
 entry=address;directId=skip?0:metadata(address).direct;
 target=address;request({op:'open',address});
}
function pairPrompt(m){
 selected=m;
 dialog(ML.t('确认配对电脑'),`<p>${ML.t('请核对电脑名称和地址。下一步会生成一次性配对码。')}</p>
  <div class="pair-pc">${icon('monitor')}<div><h3 dir="auto">${safe(m.name)}</h3><p>${safe(m.address)}</p></div></div>
  <div class="actions">${btn(ML.t('修改地址'),'edit')+btn(ML.t('开始配对'),'pair','primary','link')}</div>`);
}
function showPin(m){
 if(!active||active.op!=='pair'||m.address!==active.address||!/^[0-9]{4}$/.test(m.pin))return;
 dialog(ML.t('在电脑上输入配对码'),`<p>${safe(ML.t('打开 {0} 上的 Sunshine，进入 PIN 页面，输入下面的四位数并确认。',m.name))}</p>
 <div class="pin">${m.pin.split('').map(c=>'<span>'+c+'</span>').join('')}</div>
 <p class="inline"><i class="spinner"></i>${ML.t('等待主机确认…')}</p>
 <div class="actions">${btn(ML.t('取消配对'),'cancel')}</div>`,'pair',false);
}

function appMenu(a){
 if(!a)return;
 const running=lib.current===a.id,star=profile.stars.includes(a.id),hidden=profile.hidden.includes(a.id),direct=profile.direct===a.id;
 dialog(a.title,menu([
  [running?ML.t('继续串流'):ML.t('启动应用'),'play','play'],
  running&&[ML.t('结束主机应用'),'quit','quit',true],
  [star?ML.t('取消收藏'):ML.t('加入收藏'),'star','star'],
  !hidden&&[direct?ML.t('取消直接启动'):ML.t('设为直接启动'),'direct','bolt'],
  !running&&[hidden?ML.t('取消隐藏'):ML.t('隐藏应用'),'hide-app',hidden?'eye':'hide']
 ],a.id));
}
function changeApp(a,key){
 if(!a)return;
 let noticeText='';
 if(key==='direct'){
  if(profile.direct!==a.id){
   dialog(ML.t('直接启动'),`<p>${safe(ML.t('下次选择这台电脑时将直接串流“{0}”。长按电脑并选择“查看所有应用”可以返回应用列表。',a.title))}</p><div class="actions">${btn(ML.t('取消'),'close')}<button data-ref="${a.id}" data-action="set-direct" class="primary">${ML.t('确认设置')}</button></div>`);return;
  }
  profile.direct=0;
 }else if(key==='set-direct'){
  profile.direct=a.id;noticeText=ML.t('已设为直接启动');
 }else{
  const list=key==='star'?'stars':'hidden';
  const values=profile[list],i=values.indexOf(a.id);
  if(i>=0)values.splice(i,1);else values.push(a.id);
  if(list==='hidden'&&profile.hidden.includes(a.id)&&profile.direct===a.id)profile.direct=0;
  if(filter==='hidden'&&!profile.hidden.length)filter='all';
 }
 saveProfile();hide();renderLibrary(false);if(noticeText)notice(noticeText);
}
function quitPrompt(a){
 if(!a||!lib||a.id!==lib.current||player)return;
 dialog(ML.t('结束主机应用？'),`<p>${safe(ML.t('Sunshine 会结束 {0} 上的“{1}”会话。所有连接都会断开，未保存的进度可能丢失。',pcName(lib),a.title))}</p>
 <div class="actions">${btn(ML.t('取消'),'close')}<button class="danger" data-action="quit-yes" data-ref="${a.id}">${ML.t('确认结束')}</button></div>`);
}
function pads(){
 const opt=page==='settings'?draft:prefs,router=new ML.PadRouter();
 let lastView='';
 function render(){
  const box=$('#pad-status');if(!box)return;
  const raw=ML.pads(),devices=router.select(raw,opt);
  const single=opt.padMode!=='multi';
  const label=single?ML.t('单人 · 只发送玩家 1'):ML.t('多人 · 最多四位玩家');
  const source=devices.length?ML.t('输入 {0} / {1}',raw.indexOf(devices[0])+1,raw.length):ML.t('等待输入');
  const status=row(ML.t('手柄模式'),label)+(single?row(ML.t('当前来源'),source):'');
  const show=devices.map((g,i)=>{
   const pressed=g.buttons.map((b,k)=>b.pressed?['A','B','X','Y','LB','RB','LT','RT',ML.t('选择'),ML.t('开始'),'L3','R3','↑','↓','←','→','Home'][k]||k:'').filter(Boolean);
   return row(ML.t('玩家 {0}',i+1),pressed.join('  ')||ML.t('已连接'))+row(ML.t('摇杆'),g.axes.slice(0,4).map(x=>x.toFixed(2)).join('  '));
  }).join('')||'<p class="tip">'+(raw.length?ML.t('所选输入当前不可用，建议将输入来源改回自动。'):ML.t('未检测到标准手柄，请连接后按键唤醒。'))+'</p>';
  const next=status+show+(single&&raw.length>1?`<p class="tip">${ML.t('浏览器报告了多路输入。单人模式只使用其中一路，按方向键即可验证。若无反应，请在手柄设置中切换输入来源。')}</p>`:'');
  if(lastView!==next){lastView=next;box.innerHTML=next}
 }
 dialog(ML.t('测试手柄'),`<p>${ML.t('按方向键或移动摇杆，检查实际发送给电脑的玩家映射。')}</p><div id="pad-status"></div><div class="actions">`+btn(ML.t('完成'),'close','primary')+'</div>');
 render();dialogTimer=setInterval(render,25);
}
function errorPanel(message,retry='',address=''){
 if(address)entry=address;
 dialog(ML.t('操作未完成'),`<p class="problem">${safe(message)}</p><div class="actions">${btn(ML.t('关闭'),'close')}${address?btn(ML.t('连接诊断'),'retest'):''}${retry?btn(retry==='edit'?ML.t('修改地址'):ML.t('重新连接'),retry,'primary'):''}</div>`);
}
function waiting(name,address){
 dialog(name,`<div class="inline progress"><i class="spinner"></i><span>${safe(address||ML.t('正在处理…'))}</span></div><div class="actions">${btn(ML.t('取消'),'cancel')}</div>`,'',false);
}
function send(obj){
 if(!ws||ws.readyState!==WebSocket.OPEN||!ready)return false;
 try{ws.send(obj instanceof Uint8Array?obj:JSON.stringify(obj));return true}catch{return false}
}
function request(q,quiet=false){
 if(!ready||active||document.hidden)return false;
 if(!send(q)){interrupt(ML.t('本机服务连接已中断。'));return false}
 active=q;
 if(q.op==='play')return true;
 const timeout=q.op==='pair'?124000:q.op==='discover'?5300:18000;
 clearTimeout(bootTimer);
 bootTimer=setTimeout(()=>interrupt(q.op==='pair'?ML.t('配对超时，请重新添加电脑。'):ML.t('请求超时，请重试。')),timeout);
 if(!quiet){
  const name={pair:ML.t('正在生成配对码'),open:ML.t('正在连接电脑'),quit:ML.t('正在结束应用'),forget:ML.t('正在移除配对'),details:ML.t('正在验证连接'),diagnose:ML.t('正在诊断连接')}[q.op]||ML.t('正在处理');
  waiting(name,q.address);
 }
 return true;
}
function sessionReport(){
 const r=lastReport,n=r?.native;
 if(!r)return;
 const f=x=>Number.isFinite(x)?x.toFixed(1):'–';
 dialog(ML.t('上次串流统计'),`<div class="pair-pc">${icon('chart')}<div><h3>${r.width} × ${r.height} · ${safe(r.format)}</h3>
   <p>${safe(ML.t(r.decodeLabel)+' · '+ML.t(r.outputLabel))} · ${safe(ML.t('目标 {0} FPS · {1} 秒',r.target,f(r.duration)))}</p></div></div>`+
  '<div class="report-grid">'+
   row(ML.t('平均接收'),f(r.recv)+' FPS')+row(ML.t('平均绘制'),f(r.rate)+' FPS')+
   row(ML.t('平均视频码率'),f(r.mbps)+' Mbps')+(n?.video?row(ML.t('原生提交均值'),f(n.mean/1000)+' ms'):row(ML.t('浏览器处理'),f(r.processing)+' ms'))+'</div>'+
  (n?.video?row(ML.t('本机提交 P95'),f(n.p95/1000)+' ms')+row(ML.t('VA-API 硬解帧数'),n.hwFrames):'')+
  (n?.reason?row(ML.t('视频路径说明'),ML.nativeReason(n)):'')+
  (n?.evCount?row(ML.t('手柄 evdev 均值 / 峰值'),(n.evMean/1000).toFixed(2)+' / '+(n.evPeak/1000).toFixed(2)+' ms'):'')+
  (r.network?.rtt>=0?row(ML.t('最近网络往返'),r.network.rtt+' ms ± '+r.network.jitter+' ms'):'')+
  (r.padMs!=null?row(ML.t('手柄本机往返 / 峰值'),f(r.padMs)+' / '+f(r.padMax)+' ms'):'')+
  (r.queueMs!=null?row(ML.t('界面排队 / 略过旧帧'),f(r.queueMs)+' ms / '+ML.t('{0} 帧',r.obsolete)):'')+
  (r.network?row(ML.t('视频包 / 音频包'),r.network.packets+' / '+r.network.audioPackets):'')+
  row(ML.t('绘制总数 / 本地跳帧'),ML.t('{0} 帧 / {1} 帧',r.frames,r.skips))+
  row(ML.t('缺帧 / FEC 恢复包'),(r.gaps??'–')+' / '+(r.restored??'–'))+
  row(ML.t('主机音频'),r.audio?ML.t('收到立体声音频'):ML.t('未收到音频'))+
  (r.audioPath?row(ML.t('音频输出'),r.audioPath):'')+
  (r.audioStatus?row(ML.t('音频接收 / 缓冲欠载'),(r.audioStatus.direct?ML.t('独立线程'):ML.t('标准模式'))+' / '+ML.t('{0} 次',r.audioStatus.gaps)):'')+
  (r.audioStatus?row(ML.t('音频缺口 / 略过采样帧'),f(r.audioStatus.missing/48)+' ms / '+r.audioStatus.skipped):'')+
  (n?.video||n?.evCount?'<p class="tip">'+ML.t('原生提交从收到压缩帧计至提交画面。P95 统计最近 120 帧。evdev 从内核事件计至提交输入，均非端到端延迟。')+'</p>':'')+
  `<p class="tip">${ML.t('从首帧统计至最后一帧。缺帧按解码入口的序号计算。本机往返从浏览器采集手柄到本机核心提交后回执，不含蓝牙、电脑处理或屏幕响应。音频队列单独计时。')}</p>`+
  '<div class="actions">'+btn(ML.t('完成'),'close','primary')+'</div>','report');
}
function cleanup(){
 if(player){
  const old=player;player=null;
  const report=old.report();
  if(report&&lib)lastReport={...report,address:lib.address};
  old.dispose();
 }
 hide();shell.hidden=false;$('#player').hidden=true;
 if(sizeButton.parentElement!==$('#windowSide'))$('#windowSide').prepend(sizeButton);
 document.body.classList.remove('playing');
}
function terminate(){
 clearTimeout(bootTimer);clearTimeout(reconnectTimer);
 active=null;scanning=false;
 cleanup();clearImages();
 if(ws){
  const old=ws;ws=null;
  old.onclose=old.onopen=old.onmessage=old.onerror=null;
  try{if(old.readyState===WebSocket.OPEN)old.send('{"op":"stop"}');old.close()}catch{}
 }
 ready=false;clearSizeRequest();paintSize();
}
function interrupt(why,mode='error'){
 terminate();localize(prefs.language);summary();
 ui.header('Moonlight','','');
 const title=mode==='inactive'?ML.t('已离开串流界面'):ML.t('连接已中断');
 const actions=btn(ML.t('重新连接'),'retry','primary','refresh')+btn(ML.t('使用帮助'),'help','flat','help');
 view('paused',ui.message('link',title,why,actions));
}
function reconnect(address='',delay=350){
 terminate();target=address;directId=0;
 ui.header(ML.t('电脑'),'','');
 view('boot',ui.loading(ML.t('正在连接'),address||ML.t('等待本机服务就绪')));
 reconnectTimer=setTimeout(connect,delay);
}
function confirmQuit(){
 if(!player)return;
 player.controls.releaseAll();player.ribbon(false);
 dialog(ML.t('断开串流？'),`<p>${ML.t('电脑上的应用会继续运行，下次可以从应用列表继续串流。')}</p><div class="actions">`+btn(ML.t('继续观看'),'close')+btn(ML.t('断开串流'),'disconnect','danger')+'</div>');
}
function stop(){reconnect(lib?.address||'',450)}
function firstFrame(id){
 if(!profile||!lib)return;
 profile.recent=[id,...profile.recent.filter(n=>n!==id)].slice(0,12);saveProfile();
 lib.current=id;
}
function launch(a,accept=false){
 if(!a||active||player||!ready||document.hidden)return;
 hide();
 if(lib.current&&lib.current!==a.id){
  errorPanel(ML.t('电脑上已有其他会话。请先继续当前会话，或在应用列表中确认结束它。'));return;
 }
 const opt=ML.selectMode(prefs,caps,lib);
 if(opt.error){errorPanel(opt.error);return}
 if(opt.needsLimit&&!accept){
  pendingApp=a;
  dialog(ML.t('使用兼容解码？'),`<p>${safe(ML.t('本次可按 {0}  {1} × {2}、{3} FPS 串流。已保存的画质设置保持不变。',ML.codecs[opt.codec],opt.width,opt.height,opt.fps))}</p><div class="actions">${btn(ML.t('取消'),'close')+btn(ML.t('继续串流'),'compatible','primary')}</div>`);return;
 }
 pendingApp=null;
 const gamepads=ML.launchPadMask(opt,opt.gamepad?ML.pads():[]);
 const {width,height,fps,kbps,compat,codec,keepAudio}=opt;
 const q={op:'play',address:lib.address,app:a.id,resume:lib.current===a.id,width,height,fps,kbps,compat,codec,keepAudio,
          gamepads,singlePad:opt.padMode!=='multi'};
 try{
  player=new MoonPlayer({transport:ws,send,stop,failure:interrupt,settings:opt,title:a.title,first:()=>firstFrame(a.id),confirmQuit,icon});
  if(nativeAvailable){
   const pref=ML.nativeOptions(opt);
   Object.assign(q,pref);player.nativeRequest=pref;
  }
  player.prepare();
  if(opt.compat&&player.planar)q.planar=true;
 }catch(e){
  cleanup();errorPanel(e.message||ML.t('浏览器无法初始化播放。'));return;
 }
 notice('');clearImages();
 shell.hidden=true;$('#player').hidden=false;document.body.classList.add('playing');
 $('#player').append(sizeButton);
 if(!request(q))cleanup();
}
function consume(m){
 if(m.type==='window'){sizeReply(m);return}
 if((m.type==='diagnostic'||m.type==='error')&&m.message)m.message=ML.locale.service(m.message);
 if(m.type==='wake'){
  // Never replay a media or input request across a power transition.
  afterWake=true;recovery=0;reconnect('',850);return;
 }
 if(m.type==='locked'||(m.version&&m.version!==ML.version)){
  interrupt(ML.t('服务版本与页面不一致，请关闭后重新打开 Moonlight。'));return;
 }
 if(m.type==='view-unknown'){interrupt(ML.t('暂时无法确认 Moonlight 在前台，已停止音视频和输入。请在驻车时重新连接。'),'unknown');return}
 if(m.type==='inactive'){interrupt(ML.t('Moonlight 已离开前台。请在驻车时重新连接。'),'inactive');return}
 if(m.type==='busy'){
  if(busyCount++<4)reconnect(target,560);
  else interrupt(ML.t('另一个窗口正在使用 Moonlight，请先关闭它。'));
  return;
 }
 if(m.type==='ready'){
  if(document.hidden){leave();return}
  if(ready)return;
  if(m.version!==ML.version){interrupt(ML.t('服务版本与页面不一致，请重新打开应用。'));return}
  clearTimeout(bootTimer);
  nativeAvailable=m.native===1;
  ML.locale.vehicle(m.locale);
  localize(prefs.language);summary();
  ready=true;busyCount=0;recovery=0;paintSize();readSize();
  view('boot',ui.loading(ML.t('正在打开电脑列表')));
  if(target)request({op:'open',address:target});else request({op:'hosts'},true);
  return;
 }
 if(m.type==='stage'){player?.stage(m.tag,m.value);return}
 if(m.type==='availability'){available(m);return}
 if(m.type==='pin'){showPin(m);return}
 const done=active;
 if(!done)return;
 clearTimeout(bootTimer);active=null;hide();
 switch(m.type){
 case 'hosts':
  hosts=m.hosts;catalog=m.catalog;target='';selected=null;lib=null;profile=null;
  if(done.op==='forget'){
   if(lastReport?.address===done.address)lastReport=null;
   try{localStorage.removeItem(profileKey(done.address));if(read(lastKey,'')===done.address)localStorage.removeItem(lastKey)}catch{}
   seen=seen.filter(pc=>pc.address!==done.address);
   notice(ML.t('已移除本机配对'));
  }
  renderHosts();
  if(afterWake){afterWake=false;notice(ML.t('已恢复连接。请重新选择电脑和应用。'))}
  break;
 case 'discovery':
  scanning=false;
  seen=m.devices.map(h=>({...h,unpaired:true,online:true}));
  discoveryNote=()=>!m.wifi?ML.t('未找到可用的 Wi-Fi 接口，请手动输入地址。'):seen.length?ML.t('已发现 {0} 台电脑。',seen.length):ML.t('未发现本地广播。Tailscale 请用“添加电脑”手动输入 IP。');
  renderHosts();break;
 case 'unpaired':
  if(page==='boot'){renderHosts();target=''}
  pairPrompt(m);break;
 case 'diagnostic':networkPanel(m);break;
 case 'details':
  selected=m;
  showDetails(m);
  break;
 case 'apps':{
  const same=lib?.address===m.address;
  if(!same){filter='all';query='';shown=40}
  clearImages();lib=m;selected=m;target=m.address;profile=metadata(m.address);write(lastKey,target);
  renderLibrary();
  if(done.op==='quit')notice(ML.t('主机会话已结束'));
  const auto=directId;directId=0;
  if(done.op==='open'&&auto&&(!m.current||m.current===auto)&&appById(auto)&&!profile.hidden.includes(auto))launch(appById(auto));
  break;
 }
 case 'stopped':stop();break;
 case 'error':
  scanning=false;directId=0;
  if(done.op==='play'){interrupt(m.message);break}
  if(page==='boot'){target='';renderHosts()}
  if(done.op==='discover')renderHosts();
  if(done.op==='hosts'){interrupt(m.message);break}
  errorPanel(m.message,done.op==='open'||done.op==='pair'?'edit':'',['open','pair','details'].includes(done.op)?done.address:'');break;
 default:interrupt(ML.t('收到无法识别的服务响应。'));
 }
}
// Preserve the one authorized WebSocket and its origin check. Fall back
// before opening a socket on browsers without a dedicated worker.
function localSession(){
 const plain=()=>new WebSocket('ws://'+root+'/session');
 if(typeof Worker!=='function'||typeof MessageChannel!=='function')return plain();
 let worker,legacy=null,started=false,timer,exitTimer;
 try{worker=new Worker('./link.js',{name:'Moonlight media'})}catch{return plain()}
 function finish(){
  clearTimeout(timer);clearTimeout(exitTimer);
  worker?.terminate();worker=null;
  if(link.readyState===WebSocket.CLOSED)return;
  link.readyState=WebSocket.CLOSED;
  link.onclose?.();
 }
 function fallback(){
  if(started||link.readyState!==WebSocket.CONNECTING||legacy)return;
  clearTimeout(timer);
  if(worker){worker.onerror=worker.onmessage=null;worker.terminate();worker=null}
  try{legacy=plain()}catch{finish();return}
  legacy.binaryType='arraybuffer';
  legacy.onopen=()=>{link.readyState=WebSocket.OPEN;link.onopen?.()};
  legacy.onmessage=e=>link.onmessage?.(e);
  legacy.onclose=finish;
 }
 const link={
  readyState:WebSocket.CONNECTING,
  send(payload){
   if(this.readyState!==WebSocket.OPEN)throw new Error('Closed');
   if(legacy){legacy.send(payload);return}
   worker.postMessage({kind:'send',payload});
  },
  route(port,muted){
   if(!worker||!started||this.readyState!==WebSocket.OPEN)return false;
   worker.postMessage({kind:'route',port,muted},port?[port]:[]);
   return true;
  },
  close(){
   clearTimeout(timer);
   if(this.readyState>=WebSocket.CLOSING)return;
   this.readyState=WebSocket.CLOSING;
   if(legacy){legacy.close();return}
   if(!worker||!started){finish();return}
   worker.postMessage({kind:'close'});
   exitTimer=setTimeout(finish,850);
  }
 };
 worker.onmessage=e=>{
  const v=e.data;
  if(v.kind==='close'){finish();return}
  if(!worker||link.readyState>=WebSocket.CLOSING)return;
  if(v.kind==='ready'&&!started){
   clearTimeout(timer);started=true;
   worker.postMessage({kind:'start'});
  }else if(v.kind==='open'){link.readyState=WebSocket.OPEN;link.onopen?.()}
  else if(v.kind==='message')link.onmessage?.({data:v.data,receivedAt:v.receivedAt});
 };
 worker.onerror=e=>{e.preventDefault();if(started)finish();else fallback()};
 worker.onmessageerror=finish;
 timer=setTimeout(fallback,2200);
 return link;
}
function connect(){
 if(ws||document.hidden)return;
 clearTimeout(bootTimer);
 let socket;
 try{ws=socket=localSession()}catch{interrupt(ML.t('请检查本机伴生服务。'));return}
 socket.binaryType='arraybuffer';
 bootTimer=setTimeout(()=>interrupt(ML.t('未收到本机服务响应，请检查伴生服务。')),11000);
 socket.onmessage=e=>{
  if(socket!==ws)return;
  if(typeof e.data==='string'){
   try{consume(JSON.parse(e.data))}catch{interrupt(ML.t('无法处理本机服务的响应。请重新连接。'))}
  }else if(!document.hidden&&e.data.byteLength){
   if(new Uint8Array(e.data,0,1)[0]===66)receiveCover(e.data);
   else if(player)player.packet(e.data,e.receivedAt);
  }
 };
 socket.onclose=()=>{
  if(ws!==socket||document.hidden)return;
  if(!active&&!player&&recovery<4){
   recovery++;reconnect('',Math.min(4500,550*2**(recovery-1)));return;
  }
  interrupt(ML.t('本机服务连接已关闭，请重新连接。'));
 };
}

function dismiss(){
 if(active){if(active.op!=='play')reconnect(lib?.address||'');else hide();return}
 hide();
}
function dispatch(action,ref){
 if(!action)return;
 if(action==='close'){dismiss();return}
 if(action==='cancel'){reconnect(lib?.address||'');return}
 if(action==='disconnect'){stop();return}
 if(action==='retry'){busyCount=recovery=0;reconnect('',0);return}
 if(action==='help'){dialog(ML.t('配对指南'),ui.help(),'guide');return}
 if(action==='about'){
  dialog(ML.t('关于 Moonlight'),`<div class="pair-pc"><img src="./logo.svg" alt=""><div><h3>Moonlight</h3><p>${ML.version} · PlaidBox WebApp</p></div></div>
  <p>${ML.t('面向驻车场景的独立游戏串流客户端。采用 Moonlight Common C，界面与交互参考 Moonlight-Qt。')}</p>
  ${row(ML.t('协议核心'),'moonlight-common-c · b9260364')}${row(ML.t('应用许可'),'AGPL-3.0')}<p>${ML.t('源码和开源许可随发行包一同提供。配对记录保存在本机应用数据目录。')}</p>
  <div class="actions">${btn(ML.t('完成'),'close','primary')}</div>`);return;
 }
 if(action==='back'){back();return}
 if(!ready||active||player)return;
 const a=appById(ref);
 switch(action){
 case 'home':home();break;
 case 'refresh':
  if(page==='library')request({op:'open',address:lib.address});else home();
  break;
 case 'add':addPC();break;
 case 'edit':addPC(entry);break;
 case 'ipv4':case 'hostname':{
  const mode=action==='ipv4'?0:1;
  if(mode!==addressMode)addressEditor(mode);
  break;
 }
 case 'probe':probe();break;
 case 'diagnose':probe(true);break;
 case 'retest':diagnose(entry);break;
 case 'network-open':openAddress(entry,true);break;
 case 'pair':request({op:'pair',address:selected.address});break;
 case 'discover':
  scanning=true;discoveryNote='';renderHosts();
  request({op:'discover'},true);break;
 case 'open-pc':{
  const pc=allPCs()[ref];if(pc)openAddress(pc.address);break;
 }
 case 'pc-menu':pcMenu(allPCs()[ref]);break;
 case 'rename':rename();break;
 case 'forget-prompt':
  dialog(ML.t('移除电脑？'),`<p>${safe(ML.t('将删除本机与“{0}”的配对和应用偏好。若要同时撤销主机上的授权，请在 Sunshine 中移除该客户端。',pcName(selected)))}</p>
  <div class="actions">${btn(ML.t('取消'),'close')+btn(ML.t('移除电脑'),'forget','danger')}</div>`);break;
 case 'forget':request({op:'forget',address:selected.address});break;
 case 'all-apps':openAddress(selected.address,true);break;
 case 'test':diagnose(page==='library'?lib.address:selected.address);break;
 case 'details':request({op:'details',address:page==='library'?lib.address:selected.address});break;
 case 'reset-filter':filter='all';query='';shown=40;renderLibrary();break;
 case 'more':shown+=40;paintGrid();break;
 case 'play':launch(a);break;
 case 'compatible':launch(pendingApp,true);break;
 case 'app-menu':appMenu(a);break;
 case 'star':case 'direct':case 'set-direct':case 'hide-app':changeApp(a,action);break;
 case 'quit':quitPrompt(a);break;
 case 'quit-yes':if(a&&a.id===lib.current)request({op:'quit',app:a.id,confirm:a.id,address:lib.address});break;
 case 'settings':settings();break;
 case 'language':settings('interface');break;
 case 'report':sessionReport();break;
 case 'pads':pads();break;
 case 'save':
  if(!draft)break;
  prefs=ML.normalize(draft);menuPads.reset();
  if(!prefs.art)clearImages();
  if(write(prefsKey,prefs))notice(ML.t('已保存，下次串流生效'));
  back();break;
 case 'defaults':
  dialog(ML.t('恢复默认设置？'),`<p>${ML.t('所有设置将恢复为默认值。电脑配对和应用收藏会保留，点保存后生效。')}</p><div class="actions">`+btn(ML.t('取消'),'close')+btn(ML.t('恢复默认值'),'reset','primary')+'</div>');break;
 case 'reset':
  draft={...ML.defaults};hide();renderSettings(true);updateCaps(draft);break;
 }
}
let holdTimer,origin,blockClickUntil=0;
function finishHold(){clearTimeout(holdTimer);origin=null}
function contextMenu(el){
 if(sheet.open||active||!ready||player)return;
 if(el.dataset.action==='open-pc')dispatch('pc-menu',el.dataset.ref);
 else dispatch('app-menu',el.dataset.ref);
}
main.addEventListener('pointerdown',e=>{
 if(e.button!==0)return;
 const el=e.target.closest('.host-pick,.app-pick');
 if(!el)return;
 finishHold();origin={x:e.clientX,y:e.clientY,id:e.pointerId};
 holdTimer=setTimeout(()=>{
  if(!origin)return;
  blockClickUntil=performance.now()+650;contextMenu(el);finishHold();
 },590);
});
main.addEventListener('pointermove',e=>{
 if(origin&&origin.id===e.pointerId&&Math.hypot(e.clientX-origin.x,e.clientY-origin.y)>15)finishHold();
});
for(const type of ['pointerup','pointercancel','scroll'])window.addEventListener(type,finishHold,true);
main.addEventListener('contextmenu',e=>{
 const el=e.target.closest('.host-pick,.app-pick');
 if(el){e.preventDefault();finishHold();contextMenu(el)}
});
document.addEventListener('click',e=>{
 const button=e.target.closest('button');
 if(!button||button.disabled)return;
 const d=button.dataset;
 if(performance.now()<blockClickUntil&&!sheet.contains(button))return;
 if(d.action){e.preventDefault();dispatch(d.action,d.ref);return}
 if(d.digit){digit(d.digit);return}
 if(d.filter){filter=d.filter;query='';shown=40;renderLibrary();return}
 if(page!=='settings')return;
 if(d.tab){configTab=d.tab;renderSettings(true);return}
 if(d.switch){draft[d.switch]=!draft[d.switch];button.setAttribute('aria-checked',String(draft[d.switch]));return}
 if(d.preset!=null){
  const pm=ML.presets[Number(d.preset)];
  draft={...draft,width:pm.width,height:pm.height,fps:pm.fps,kbps:pm.kbps};
  renderSettings();updateCaps(draft);return;
 }
 if(d.choice){
  draft[d.choice]=d.choice==='fps'?Number(d.value):d.value;
  if(d.choice==='fps')draft.kbps=ML.rate(draft);
  renderSettings();
 }
});
main.addEventListener('input',e=>{
 const el=e.target,d=el.dataset;
 if(page!=='settings'||!d.setting||el.type!=='range')return;
 draft[d.setting]=Math.round(Number(el.value)*Number(d.factor));
 el.nextElementSibling.textContent=el.value+' '+d.unit;
 el.style.setProperty('--percent',((el.value-el.min)*100/(el.max-el.min))+'%');
 if(d.setting==='kbps'){
  document.querySelectorAll('[data-preset]').forEach(b=>b.setAttribute('aria-pressed','false'));
 }
});
main.addEventListener('change',e=>{
 const el=e.target,key=el.dataset.setting;
 if(page!=='settings'||!key||el.tagName!=='SELECT')return;
 if(key==='mode'&&el.value.includes('x')){
  const m=ML.modes.find(m=>m.id===el.value);
  draft.width=m.width;draft.height=m.height;draft.kbps=ML.rate(draft);
 }else draft[key]=el.value;
 draft=ML.normalize(draft);
 renderSettings();updateCaps(draft);
});
sheet.addEventListener('cancel',e=>{e.preventDefault();dismiss()});
sheet.addEventListener('click',e=>{
 if(e.target!==sheet)return;
 const r=sheet.getBoundingClientRect();
 if(e.clientX<r.left||e.clientX>r.right||e.clientY<r.top||e.clientY>r.bottom)dismiss();
});
function navigate(e){
 const keys=['ArrowRight','ArrowLeft','ArrowUp','ArrowDown'];
 if(!keys.includes(e.key))return;
 const group=sheet.open?sheet:page==='library'?$('#grid'):main;
 const targets=Array.from(group.querySelectorAll(sheet.open?'button':'button.host-pick,button.app-pick')).filter(n=>n.offsetWidth&&n.offsetHeight&&!n.disabled);
 if(!targets.length)return;
 const i=targets.indexOf(document.activeElement);
 e.preventDefault();
 if(i<0){targets[0].focus();return}
 const horizontal=keys.indexOf(e.key)<2,sign=keys.indexOf(e.key)%2?-1:1;
 const point=n=>{const r=n.getBoundingClientRect();return [r.x+r.width/2,r.y+r.height/2]};
 const [x,y]=point(targets[i]);
 let best=Infinity,next;
 for(const n of targets){
  const [a,b]=point(n),along=sign*(horizontal?a-x:b-y),across=Math.abs(horizontal?b-y:a-x);
  const d=along+4*across;
  if(along>4&&d<best){best=d;next=n}
 }
 next?.focus();
}
// Physical gamepads can navigate the same grid as touch/keyboard. Never
// repeat a launch or a confirmation when a view changes under a held button.
const menuPads=new ML.PadRouter();
let padHeld=null,repeatAt=0;
function padMenu(){
 if(document.hidden||player||!ready||active||!prefs.gamepad||!document.hasFocus()||$('#pad-status')||
    document.activeElement?.matches('input,textarea,select')){
  padHeld=null;return;
 }
 const pads=menuPads.select(ML.pads(),prefs);
 if(!pads.length){padHeld=null;return}
 const action=ML.padAction(pads[0]),now=performance.now();
 if(!action){padHeld='';return}
 if(padHeld===null)return;
 const repeating=padHeld===action;
 if(repeating&&(!action.startsWith('Arrow')||now<repeatAt))return;
 padHeld=action;repeatAt=now+(repeating?155:410);
 document.body.classList.add('pad-focus');
 if(action==='back'){back();return}
 if(page==='settings'&&!sheet.open)return;
 if(action.startsWith('Arrow')){
  navigate({key:action,preventDefault(){}});return;
 }
 if(action==='refresh'&&!sheet.open){dispatch('refresh');return}
 const focus=document.activeElement;
 if(sheet.open){
  if(action==='pick'&&sheet.contains(focus)&&focus.matches('button'))focus.click();
  return;
 }
 if(!main.contains(focus)||!focus.matches('.app-pick,.host-pick')){
  (main.querySelector('.host-pick,.app-pick')||main.querySelector('button'))?.focus();
  return;
 }
 if(action==='menu')contextMenu(focus);
 if(action==='pick')focus.click();
}
window.addEventListener('pointerdown',()=>document.body.classList.remove('pad-focus'),true);
setInterval(padMenu,24);
window.addEventListener('paste',e=>{
 if(player||!sheet.open||!$('#entry'))return;
 const value=e.clipboardData?.getData('text/plain')?.trim();
 if(!value||value.length>260)return;
 e.preventDefault();
 if(keypadAddress(value)){entry=value;paintEntry()}else{addressDrafts[1]=value;addressEditor(1)}
});
window.addEventListener('keydown',e=>{
 if(player||e.isComposing)return;
 if(sheet.open&&$('#entry')){
  if(e.ctrlKey||e.altKey||e.metaKey)return;
  if(/^[a-zA-Z\[-]$/.test(e.key)){e.preventDefault();addressDrafts[1]=entry+e.key;addressEditor(1);return}
  if(/^[0-9.:]$/.test(e.key)){e.preventDefault();digit(e.key)}
  else if(e.key==='Backspace'||e.key==='Delete'){e.preventDefault();digit(e.key==='Delete'?'clear':'del')}
  else if(e.key==='Enter'){e.preventDefault();probe()}
  return;
 }
 if(e.target.matches('input,textarea,select'))return;
 if(e.key==='Escape'&&!sheet.open){e.preventDefault();back();return}
 if(!sheet.open&&ready&&!active){
  if(e.ctrlKey&&e.key.toLowerCase()==='n'){e.preventDefault();addPC();return}
  if(e.ctrlKey&&e.key===','){e.preventDefault();settings();return}
  if(e.key==='F1'){e.preventDefault();dispatch('help');return}
 }
 navigate(e);
});
function leave(){
 if(page==='sleep')return;
 localize(prefs.language);
 finishHold();clearTimeout(toaster);notice('');
 target=page==='library'&&lib?lib.address:'';directId=0;
 terminate();ui.header(ML.t('电脑'),'','');view('sleep',ui.loading(ML.t('正在恢复连接')));
}
document.addEventListener('visibilitychange',()=>{if(document.hidden)leave();else if(page==='sleep'||!ws)connect()});
window.addEventListener('pagehide',leave);
window.addEventListener('pageshow',e=>{if(e.persisted&&!document.hidden&&!ws)connect()});
window.addEventListener('languagechange',()=>{
 // Do not replace open forms or disturb a running stream.
 if(!ready||active||player||sheet.open)return;
 const choice=page==='settings'?draft.language:prefs.language;
 if(choice!=='auto')return;
 const before=ML.locale.language();
 if(ML.locale.select(choice)===before)return;
 ML.locale.staticText(document);
 paintSize();summary();
 if(page==='settings')renderSettings();
 else if(page==='hosts')renderHosts(false);
 else if(page==='library')renderLibrary(false);
});
summary();updateCaps(prefs);connect();
})();
