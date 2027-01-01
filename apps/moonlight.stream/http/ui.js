// SPDX-License-Identifier: AGPL-3.0-or-later
(() => {
'use strict';
const $=s=>document.querySelector(s);
const paths={
 expandWindow:'M13.5 3.5h7v7M10.5 20.5h-7v-7',
 restoreWindow:'M20.5 10.5h-7v-7M3.5 13.5h7v7',
 globe:'M21.5 12a9.5 9.5 0 1 1-19 0 9.5 9.5 0 1 1 19 0ZM2.5 12h19M12 2.5c-5.4 5-5.4 14 0 19 5.4-5 5.4-14 0-19Z',
 help:'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0M9 9a3 3 0 1 1 4 2.8q-1 .4-1 1.7M12 17h.01',
 settings:'M3 6h9m5 0h4M3 18h4m5 0h9M17 6a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0M12 18a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0',
 monitor:'M4 3.5h16q2 0 2 2V15q0 2-2 2H4q-2 0-2-2V5.5q0-2 2-2M12 17v4m-4 0h8',
 touch:'M8 12V5a1.8 1.8 0 0 1 3.6 0v6-2a1.7 1.7 0 0 1 3.4 0v2-1a1.7 1.7 0 0 1 3.4 0v2a1.6 1.6 0 0 1 3.2 0v3c0 5-3 7-7 7h-2q-3 0-5-3l-4-5q-1-3 2-2l2.4 2M4 8a6 6 0 0 1 11-5',
 keyboard:'M4 5h16q2 0 2 2v10q0 2-2 2H4q-2 0-2-2V7q0-2 2-2M6 9h.1M10 9h.1M14 9h.1M18 9h.1M6 12h.1M10 12h.1M14 12h.1M18 12h.1M8 15.5h8',
 pad:'M7 5h10q3.5 0 4.2 4l1.3 7q.6 3.4-2 3.4c-1.5 0-3.4-2.6-4.4-3.4H8q-2.9 3.4-4.4 3.4-2.8 0-2-3.4l1.3-7Q3.6 5 7 5M6 10.6h4M8 8.6v4m7-1h.1m2.5-2.5h.1',
 volume:'M3 9h4l5-4v14l-5-4H3zM16 9q2.8 3 0 6m3-9q5.2 6 0 12',
 mute:'M3 9h4l5-4v14l-5-4H3zM16 9l6 6m0-6-6 6',
 chart:'M4 20V10M12 20V4M20 20v-7',
 stop:'M3 3h7v18H3zM8 12h13m-4-4 4 4-4 4',
 down:'m6 9 6 6 6-6', arrow:'M3 12h18m-7-7 7 7-7 7',next:'m9 5 7 7-7 7',back:'M21 12H3m7-7-7 7 7 7',
 plus:'M5 12h14M12 5v14',close:'M5 5l14 14M5 19 19 5',trash:'M3 6h18m-16 0 1 15h12l1-15M9 6V3h6v3M10 10v7m4-7v7',
 low:'M20 3C11 3 4 6 4 13a7 7 0 0 0 7 7c7 0 9-7 9-17M3 22l12-12',
 mid:'M2 12a10 10 0 1 0 20 0 10 10 0 1 0-20 0M12 2a5 5 0 1 1 0 10 5 5 0 1 0 0 10',
 high:'m3 9 4-5h10l4 5-9 12zM3 9h18M12 4 8.5 9 12 21l3.5-12z',
 link:'M9 14l6-6m-2-3 1-1a5 5 0 1 1 7 7l-4 4q-3 3-6 0m0 4-1 1a5 5 0 0 1-7-7l4-4q3-3 6 0',
 wifi:'M2 8q10-9 20 0M5 12q7-6.5 14 0M8 16q4-3.5 8 0M11.8 20h.4',
 play:'M6 3v18l15-9z',refresh:'M4 6a9 9 0 1 1-1 10M4 2v6h6',
 erase:'M9 5H22v14H9l-7-7zM13 9l6 6m-6 0 6-6',
 lock:'M5 10h14v11H5zM8 10V7a4 4 0 0 1 8 0v3m-4 5v2',
 alert:'M12 3 1.5 21h21ZM12 10v4m0 3h.01',
 gear:'M10 2h4l.55 2.26 1.76.8 2.13-1.18 2.82 2.82-1.18 2.13.8 1.76L23 11v3l-2.12.41-.8 1.76 1.18 2.13-2.82 2.82-2.13-1.18-1.76.8L14 23h-4l-.55-2.26-1.76-.8-2.13 1.18-2.82-2.82 1.18-2.13-.8-1.76L1 14v-3l2.12-.41.8-1.76L2.74 6.7l2.82-2.82 2.13 1.18 1.76-.8zM16 12.5a4 4 0 1 1-8 0 4 4 0 0 1 8 0',
 more:'M5 12h.01M12 12h.01M19 12h.01',
 search:'M17.5 10.5a7 7 0 1 1-14 0 7 7 0 0 1 14 0M16 16l5 5',
 star:'m12 2 3 6.5 7 1-5 5 .9 7-5.9-3.4-6 3.4 1-7-5-5 7-1z',
 box:'M3 5h18v14H3zM3 10h18M9 10v9',
 clock:'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M12 6v6l4 2',
 eye:'M2 12q10-16 20 0-10 16-20 0ZM15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0',
 hide:'m3 3 18 18M2 12q1-3 4-5m4-2q7-2 12 7-1 3-4 5m-4 2q-7 2-12-7M10 10a3 3 0 0 0 4 4',
 check:'M4 12l5 5L20 6',
 edit:'M4 16 17 3l4 4-13 13-5 1zM14 6l4 4M12 21h9',
 info:'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M12 11v6M12 7v.22',
 fit:'M3 9V4h6m6 0h6v5M3 15v5h6m6 0h6v-5M8 9h8v6H8z',
 restart:'M6 6a9 9 0 1 1-3 8M6 2v5h5',
 power:'M12 2v10m-6-7a10 10 0 1 0 12 0',
 quit:'M5 5h14v14H5z',
 up:'m6 15 6-6 6 6',left:'m15 6-6 6 6 6',right:'m9 6 6 6-6 6',
 bolt:'m13 2-9 12h7l-1 8 10-13h-7z',
 grid:'M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z',
 cloud:'M7 18H6a4 4 0 0 1 0-8 6 6 0 0 1 11.8-1 4.5 4.5 0 0 1 .4 9H17M12 12v9m-3-3 3 3 3-3',
 video:'M3 4h18v14H3zM9 21h6M12 18v3M10 8l5 3-5 3z',
 signal:'M4 19v-3m5 3v-7m5 7V8m5 11V4',
 mouse:'M5 9a7 7 0 0 1 14 0v6a7 7 0 0 1-14 0zM12 2v9M5 11h14',
 device:'M3 4h18v13H3zM12 17v4m-5 0h10M7 13l3-3 2 2 3-4 2 3'
};
const icon = n=>'<svg class="ico i-'+n+'" viewBox="0 0 24 24" aria-hidden="true"><path d="'+paths[n]+'"/></svg>';
for(const node of document.querySelectorAll('[data-icon]'))node.insertAdjacentHTML('afterbegin',icon(node.dataset.icon));
const safe=val=>String(val??'').replace(/[&<>"']/g,s=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[s]));
const btn=(label,act,cls='',glyph='')=>'<button class="'+cls+'" data-action="'+act+'">'+(glyph?icon(glyph):'')+safe(label)+'</button>';

const tool=(glyph,action,label,extra='')=>`<button class="tool" data-action="${action}" aria-label="${safe(label)}" title="${safe(label)}" ${extra}>${icon(glyph)}</button>`;
const row=(label,value,kind='')=>`<div class="info-row ${kind}"><span>${safe(label)}</span><strong>${safe(value)}</strong></div>`;
const menu=(items,id='')=>`<div class="menu">${items.filter(Boolean).map(([name,action,key,danger])=>`<button class="${danger?'danger-text':''}" data-action="${action}" data-ref="${id}">${icon(key)}<span>${safe(name)}</span>${icon('next')}</button>`).join('')}</div>`;
const screen=(content='',style='')=>`<div class="computer ${style}" aria-hidden="true"><div class="monitor"><div class="wallpaper">${content}</div><i></i></div><div class="neck"></div><div class="base"></div></div>`;
const loading=(name,desc='')=>`<div class="empty" role="status"><i class="spinner"></i><h2>${safe(name)}</h2><p>${safe(desc)}</p></div>`;
const message=(symbol,title,desc,actions='')=>`<div class="empty"><div class="empty-symbol">${icon(symbol)}</div><h2>${safe(title)}</h2><p>${safe(desc)}</p><div class="actions">${actions}</div></div>`;
function header(title,left,right){
 $('#title').textContent=title;
 $('#left').innerHTML=left||`<button id="home" class="flat" data-action="home" aria-label="${ML.t('电脑列表')}"><svg aria-hidden="true" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 160 160" width="160" height="160"><defs><linearGradient id="sky" x1="0" y1="0" x2=".8" y2="1"><stop stop-color="#4289fb"/><stop offset=".52" stop-color="#234fbc"/><stop offset="1" stop-color="#142764"/></linearGradient><linearGradient id="light" x1="0" y1="0" x2=".6" y2="1"><stop stop-color="#fff"/><stop offset="1" stop-color="#cbf4ff"/></linearGradient></defs><rect width="160" height="160" rx="38" fill="url(#sky)"/><path d="M88 25a55 55 0 1 0 48 71A46 46 0 0 1 88 25Z" fill="url(#light)"/><path d="m92 52 35 19q6 3 0 7L92 97q-5 3-5-3V55q0-6 5-3Z" fill="#88edff"/></svg><strong>Moonlight</strong></button>`;
 $('#tools').innerHTML=right;
}
const topBack=(label,act='back')=>`<button class="flat back" data-action="${act}">${icon('back')}<span>${safe(label)}</span></button>`;
const helpTools=()=>tool('help','help',ML.t('使用帮助'))+tool('globe','language',ML.t('界面语言'))+tool('gear','settings',ML.t('设置'));
function badge(pc){
 const status=pc.review?'review':pc.unpaired?'pair':pc.online===true?'online':pc.online===false?'offline':'wait';
 const states={online:pc.current?ML.t('运行中'):ML.t('在线'),offline:ML.t('离线'),wait:ML.t('正在检查'),pair:ML.t('未配对'),review:ML.t('需要确认')};
 return `<span class="badge ${status}"><i></i>${states[status]}</span>`;
}
function hostTile(pc,profile,i){
 const pending=pc.online===undefined;
 const lock=pc.unpaired||pc.review;
 const sym=lock?icon('lock'):pending?'<i class="spinner"></i>':pc.online?'':icon('alert');
 const name=profile?.label||pc.name;
 return `<article class="pc-tile ${!pc.online?'unavailable':''}" data-index="${i}">
  <button class="host-pick" data-action="open-pc" data-ref="${i}" aria-label="${safe(ML.t('连接 {0}',name))}">
   ${screen(sym?'<'+'span>'+sym+'</span>':'')}
   <strong dir="auto">${safe(name)}</strong>
   <div class="pc-status">${badge(pc)}<span>${safe(pc.address)}</span></div>
  </button>
  ${pc.unpaired?'':tool('more','pc-menu',ML.t('{0} 的选项',name),'data-ref="'+i+'"')}
 </article>`;
}
function computers(computers,meta,note,looking){
 const scan=btn(looking?ML.t('正在查找'):ML.t('查找电脑'),'discover','secondary','wifi');
 if(!computers.length)return `<div class="empty first">
  <div class="first-scene"><i class="ring"></i><i class="ring"></i>${screen('','hero-pc')}<span class="signal-badge">${icon('wifi')}</span></div>
  <h2>${ML.t('连接你的电脑')}</h2>
  <p>${ML.t('在电脑上启动 Sunshine，通过局域网或 Tailscale 连接。')}</p>
  <div class="actions">${btn(ML.t('添加电脑'),'add','primary','plus')}${scan}</div>
  <div class="help-line ${note?'attention':''}">${looking?`<i class="spinner"></i> ${ML.t('正在查找同一 Wi-Fi 上的电脑…')}`:note?safe(note):`<button class="text" data-action="help">${ML.t('首次使用？查看配对指南')} `+icon('right')+'</button>'}</div>
 </div>`;
 return `<div class="computers">
  <div class="pc-grid">${computers.map((pc,i)=>hostTile(pc,meta(pc.address),i)).join('')}</div>
  <div class="pc-actions">${btn(ML.t('添加电脑'),'add','flat','plus')}${scan}</div>
  <p id="discovery-note" role="status">${looking?ML.t('正在查找同一 Wi-Fi 上的电脑…'):safe(note)}</p>
 </div>`;
}
function appTile(a,index,current,meta,prefs){
 const run=a.id===current,star=meta.stars.includes(a.id),dim=meta.hidden.includes(a.id);
 const name=safe(a.title),desk=/^(desktop|桌面|windows)$/i.test(a.title);
 const ribbon=run||meta.direct===a.id?`<span class="app-state">${icon(run?'play':'bolt')}${run?ML.t('运行中'):ML.t('直接启动')}</span>`:'';
 return `<article class="application ${run?'running':''} ${dim?'ghost':''}" data-id="${a.id}">
   <button class="app-pick" data-action="play" data-ref="${a.id}" aria-label="${run?ML.t('继续'):ML.t('启动')} ${name}">
    <span class="cover art-${a.id%5}">
     <span class="fallback ${desk?'desktop':''}">${desk?icon('monitor'):icon('pad')}${prefs.hideTitles?'<span dir="auto">'+name+'</span>':''}</span>
     <img alt="" decoding="async" loading="lazy" data-cover="${a.id}" hidden>
     <span class="hover-play">${icon('play')}</span>
     ${star?'<span class="starred">'+icon('star')+'</span>':''}
     ${ribbon}
    </span>
    ${prefs.hideTitles?'':`<span dir="auto" class="app-name">${name}</span>`}
   </button>${tool('more','app-menu',ML.t('{0} 的选项',a.title),'data-ref="'+a.id+'"')}
   ${run?`<div class="resume"><button data-action="play" data-ref="${a.id}" aria-label="${ML.t('继续串流')}">${icon('play')}</button><button data-action="quit" data-ref="${a.id}" aria-label="${ML.t('结束主机应用')}">${icon('quit')}</button></div>`:''}
 </article>`;
}
function appShell(lib,meta,filter,query){
 const tabs=[['all',ML.t('全部应用'),'grid'],['fav',ML.t('收藏'),'star'],['recent',ML.t('最近'),'clock'],['hidden',ML.t('隐藏'),'hide']];
 const running=lib.apps.find(a=>a.id===lib.current);
 return `<div class="library">
 <div class="filters"><div class="tabs">${tabs.filter(([k])=>k!=='hidden'||meta.hidden.length||filter==='hidden').map(([key,label,glyph])=>
 `<button aria-pressed="${key===filter}" data-filter="${key}">${icon(glyph)}${label}</button>`).join('')}</div>
 <div class="search">${icon('search')}<input type="search" id="search" value="${safe(query)}" placeholder="${ML.t('搜索应用')}" aria-label="${ML.t('搜索应用')}" autocomplete="off" maxlength="80" spellcheck="false"></div></div>
 ${running?`<div class="now"><i></i><span>${ML.t('正在运行')}</span><b dir="auto">${safe(running.title)}</b><span class="flex"></span><button data-action="play" data-ref="${running.id}">${icon('play')}${ML.t('继续串流')}</button><button data-action="quit" data-ref="${running.id}">${icon('quit')}${ML.t('结束应用')}</button></div>`:''}
 <div id="grid"></div><div id="moreApps"></div></div>`;
}
const shortDesc=(name,desc)=>`<div class="setting-title"><b>${safe(name)}</b>${desc?'<small>'+safe(desc)+'</small>':''}</div>`;
function select(p,name,label,opts,desc=''){
 return `<div class="setting">${shortDesc(label,desc)}<label class="select"><select data-setting="${name}" aria-label="${safe(label)}">${opts.map(([v,title])=>`<option value="${v}" ${String(p[name])===String(v)?'selected':''}>${safe(title)}</option>`).join('')}</select>${icon('down')}</label></div>`;
}
function segment(p,key,label,opts,desc=''){
 return `<div class="setting${key==='language'?' locale-choice':''}">${shortDesc(label,desc)}<div class="tabs compact" role="group" aria-label="${safe(label)}">${opts.map(([v,title])=>`<button data-choice="${key}" data-value="${v}"${key==='language'&&v!=='auto'?' lang="'+(v==='zh'?'zh-CN':'en')+'"':''} aria-pressed="${p[key]===v}">${safe(title)}</button>`).join('')}</div></div>`;
}
function toggle(p,key,label,desc=''){
 return `<div class="setting">${shortDesc(label,desc)}<button class="switch" data-switch="${key}" role="switch" aria-checked="${!!p[key]}" aria-label="${safe(label)}"><i></i></button></div>`;
}
function slider(p,key,label,unit,lo,hi,step=1,fac=1){
 const value=p[key]/fac;
 return `<div class="setting slider">${shortDesc(label)}<div><input aria-label="${label}" data-setting="${key}" type="range" min="${lo}" max="${hi}" step="${step}" value="${value}" data-factor="${fac}" data-unit="${unit}" style="--percent:${(value-lo)*100/(hi-lo)}%"><output>${value} ${unit}</output></div></div>`;
}

function config(p,tab,caps){
 const tabs=[['video',ML.t('视频'),'video'],['audio',ML.t('音频'),'volume'],['input',ML.t('输入'),'mouse'],['gamepad',ML.t('手柄'),'pad'],['interface',ML.t('通用'),'globe'],['system',ML.t('设备信息'),'info']];
 const [,,key]=tabs.find(([id])=>id===tab);
 let markup;
 if(tab==='video'){
  const mode=p.width+'x'+p.height,modeChoices=ML.modes.map(m=>[m.id,m.width+' × '+m.height+'   ('+(m.height===800||m.height===1200?'16:10':'16:9')+')']);
  markup=`<div class="presets">${ML.presets.map((pm,i)=>`<button data-preset="${i}" aria-pressed="${pm.width===p.width&&pm.height===p.height&&pm.kbps===p.kbps&&pm.fps===p.fps}"><b>${pm.label}</b><small>${pm.height}p · ${pm.fps} FPS</small></button>`).join('')}</div>`+
   toggle(p,'lowLatency',ML.t('低延迟模式'),ML.t('加快手柄采样，缩短音频缓冲。WebCodecs 解码后直接绘制，优先显示新帧。'))+
   select({mode},'mode',ML.t('分辨率'),modeChoices)+segment(p,'fps',ML.t('帧率'),[[30,'30 FPS'],[60,'60 FPS']])+
   slider(p,'kbps',ML.t('视频码率'),'Mbps',1,60,1,1000)+
   select(p,'decoder',ML.t('视频解码器'),[['auto',ML.t('自动选择')],['native',ML.t('优先原生渲染')],['browser',ML.t('浏览器 WebCodecs')],['compat',ML.t('兼容解码')]],p.decoder==='compat'?ML.t('H.264 或 HEVC 软件解码。高帧率需要原始画面传输，卡顿时可降至 30 FPS。'):p.decoder==='native'?ML.t('使用 H.264 或 HEVC。优先 VA-API 硬解，支持原生软件解码。无法渲染时回退到浏览器。'):p.decoder==='browser'?ML.t('仅使用浏览器提供的视频解码。'):ML.t('优先尝试 VA-API 硬解。1280 × 800 及以下也尝试原生软解。实际路径见性能统计。'))+
   select(p,'codec',ML.t('视频编码'),[['auto',ML.t('自动选择')],['h264','H.264'],['hevc','HEVC (H.265)'],...(p.decoder==='compat'||p.decoder==='native'?[]:[['av1','AV1']])],p.codec==='hevc'&&!caps.hevc&&p.decoder==='auto'?ML.t('此浏览器未报告支持，将在串流前检查本机 HEVC 解码库。'):'')+
   segment(p,'fit',ML.t('画面比例'),[['contain',ML.t('适应')],['cover',ML.t('铺满')],['fill',ML.t('拉伸')]])+
   toggle(p,'stats',ML.t('显示性能统计'),ML.t('串流时也可以在工具栏中切换。'));
 }else if(tab==='audio'){
  markup=toggle(p,'audio',ML.t('在车机上播放声音'),'Web Audio · '+ML.t('立体声 · 48 kHz · Opus'))+
   slider(p,'volume',ML.t('播放音量'),'%',0,100)+toggle(p,'keepAudio',ML.t('保留电脑上的声音'),ML.t('关闭后，Sunshine 可能将电脑声音切换到串流设备。'))+
   `<p class="tip">${ML.t('播放音量只影响 Moonlight。电脑上的音量由主机管理。')}</p>`;
 }else if(tab==='input'){
  markup=select(p,'mode',ML.t('触摸模式'),[['direct',ML.t('触屏鼠标')],['pad',ML.t('触控板')],['native',ML.t('原生多点触控')]],ML.t('主机未提供原生触控时使用触屏鼠标。'))+
   slider(p,'sensitivity',ML.t('触控板速度'),'%',50,250,5)+toggle(p,'mouseSwap',ML.t('交换鼠标左右键'))+
   `<p class="tip">${ML.t('触控板支持双指滚动和长按右键。串流中从上方箭头打开工具栏，可切换模式、发送组合键或输入文字。')}</p>`+
   row(ML.t('断开确认'),'Ctrl + Alt + Shift + Q')+row(ML.t('性能统计'),'Ctrl + Alt + Shift + S')+row(ML.t('切换串流工具'),'Ctrl + Alt + Shift + M');
 }else if(tab==='gamepad'){
  markup=toggle(p,'gamepad',ML.t('启用外接手柄'),ML.t('在菜单中使用浏览器识别的标准手柄。'))+
   toggle(p,'nativePad',ML.t('原生手柄输入'),ML.t('单人自动选源时直接读取蓝牙或 USB 手柄。多人、触屏手柄和指定来源使用浏览器。'))+
   segment(p,'padMode',ML.t('手柄模式'),[['single',ML.t('单人')],['multi',ML.t('多人')]],p.padMode==='multi'?ML.t('每路标准输入分配一位玩家，最多四位。'):ML.t('即使同一手柄被识别多次，也只发送玩家 1。'))+
   (p.padMode==='single'?select(p,'padSource',ML.t('输入来源'),[['auto',ML.t('自动选择')],['1',ML.t('输入 1')],['2',ML.t('输入 2')],['3',ML.t('输入 3')],['4',ML.t('输入 4')]],ML.t('默认优先选择有按键动作的输入。可在“测试手柄”核对。')):'')+
   toggle(p,'onScreen',ML.t('启动时显示触屏手柄'),ML.t('触屏手柄和第一只外接手柄共用玩家一。'))+
   slider(p,'padOpacity',ML.t('触屏手柄不透明度'),'%',30,100)+
   slider(p,'deadzone',ML.t('摇杆死区'),'%',3,32)+toggle(p,'swapAB',ML.t('交换 A/B 和 X/Y'))+
   toggle(p,'rumble',ML.t('手柄振动'),ML.t('需浏览器和设备同时支持。'))+
   row(ML.t('浏览电脑与应用'),ML.t('方向键 / 左摇杆'))+row(ML.t('打开 / 返回 / 更多 / 刷新'),'A / B / X / Y')+btn(ML.t('测试手柄'),'pads','secondary','pad');
 }else if(tab==='interface'){
  markup=segment(p,'language',ML.t('界面语言'),[['auto',ML.t('跟随车机')],['zh','简体中文'],['en','English']],ML.t('只改变 Moonlight 的界面。点保存后记住选择。'))+
   toggle(p,'art',ML.t('显示主机封面'),ML.t('只从已配对的电脑读取封面。'))+toggle(p,'condensed',ML.t('使用紧凑网格'))+
   toggle(p,'hideTitles',ML.t('隐藏封面下的名称'))+toggle(p,'details',ML.t('底部显示画质参数'))+
   `<p class="tip">${ML.t('长按应用封面可以收藏、隐藏或设为直接启动。长按电脑图标可以查看详情或重命名。')}</p>`;
 }else{
  const support=v=>v===true?ML.t('浏览器报告支持'):v===false?ML.t('浏览器未报告支持'):ML.t('正在检测');
  markup=row(ML.t('客户端版本'),ML.version)+row(ML.t('显示区域'),innerWidth+' × '+innerHeight)+
   row('H.264',support(caps.h264))+row('HEVC',support(caps.hevc))+row('AV1',support(caps.av1))+
   row(ML.t('兼容解码'),window.createImageBitmap||caps.planar?ML.t('启动时检查系统解码库'):ML.t('不可用'))+
   row(ML.t('原生视频'),ML.t('串流时检测 VA-API 和显示能力'))+
   row(ML.t('音频输出'),window.AudioWorkletNode?'Web Audio · AudioWorklet':'Web Audio')+
   (caps.planar?toggle(p,'planar',ML.t('原始画面传输'),ML.t('兼容解码时直接显示原始色彩数据，减少一次压缩。关闭后改用 JPEG，最高 1080p 30 FPS。')):row(ML.t('原始画面传输'),caps.planar===false?ML.t('不可用'):ML.t('检测中')))+
   (window.MediaStreamTrackGenerator&&window.HTMLVideoElement?.prototype?.requestVideoFrameCallback?
    toggle(p,'compositor',ML.t('优先使用视频合成'),ML.t('兼容解码或关闭低延迟模式时生效。关闭此项改用画布。')):
    row(ML.t('浏览器显示方式'),ML.t('画布')))+
   `<p class="tip">${ML.t('浏览器报告的支持情况不能说明已开启硬件加速。实际编码、帧率和网络信息以串流统计为准。')}</p>`+
   btn(ML.t('关于 Moonlight'),'about','secondary','info');
 }
 return `<div class="preferences"><aside><nav aria-label="${ML.t('设置分类')}">${tabs.map(([id,title,g])=>`<button data-tab="${id}" aria-pressed="${tab===id}">${icon(g)}${title}</button>`).join('')}</nav>${btn(ML.t('恢复默认值'),'defaults','flat','restart')}</aside>
 <div id="settings-body"><h2>${icon(key)}${tabs.find(([k])=>k===tab)[1]}</h2>${markup}</div></div>`;
}
function help(){
 return `<div class="instructions">
  <h3><span>1</span>${ML.t('启动 Sunshine')}</h3><p>${ML.t('在电脑上打开 Sunshine，将桌面或希望串流的程序加入主机应用列表。')}</p>
  <h3><span>2</span>${ML.t('添加电脑')}</h3><p>${ML.t('同一 Wi-Fi 可用“查找电脑”。经 Tailscale 连接时，点“添加电脑”填电脑的 100.x 地址，或系统能解析的主机名。可点“诊断”查看结果。')}</p><p>${ML.t('默认端口 47989 可省略。自定义端口写成 主机名:端口 或 [IPv6]:端口。车机需要通往电脑的系统路由。')}</p>
  <h3><span>3</span>${ML.t('核对并配对')}</h3><p>${ML.t('核对电脑名称和地址，将这里显示的四位数填入该电脑 Sunshine 的 PIN 页面。')}</p>
  <h3><span>4</span>${ML.t('开始串流')}</h3><p>${ML.t('点封面启动，长按打开应用选项。轻触画面上方的箭头可以切换输入、查看统计或断开。断开后主机应用会保留。')}</p>
  <p class="tip">${ML.t('仅在 P 挡、应用位于前台时串流。离开应用会断开连接，不会自动恢复操控。')}</p>
 </div><div class="actions">${btn(ML.t('知道了'),'close','primary')}</div>`;
}
window.MoonUI=Object.freeze({icon,safe,btn,tool,row,menu,loading,message,header,topBack,helpTools,badge,hostTile,computers,appTile,appShell,config,help});
})();
