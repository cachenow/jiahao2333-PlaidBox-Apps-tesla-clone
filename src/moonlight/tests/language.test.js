// SPDX-License-Identifier: AGPL-3.0-or-later
'use strict';
const fs=require('node:fs'),path=require('node:path'),vm=require('node:vm');
const test=require('node:test'),assert=require('node:assert/strict');
const dir=path.join(__dirname,'../../../apps/moonlight.stream/http');
const src=name=>fs.readFileSync(path.join(dir,name),'utf8');
const ML=require('../../../apps/moonlight.stream/http/model.js');
const L=ML.locale,han=/[\u3400-\u9fff]/;
function inEnglish(){L.vehicle('zh_CN');L.select('en')}
function ui(){
 const win={},doc={querySelectorAll:()=>[]};
 vm.runInNewContext(src('ui.js'),{window:win,ML,document:doc,innerWidth:1920,innerHeight:1200});
 return win.MoonUI;
}
test('existing settings migrate to Follow vehicle without changing the streaming profile',()=>{
 const p=ML.normalize({fps:60,width:1920,height:1080,kbps:13500,padSource:'2',padMode:'single',lowLatency:false});
 assert.equal(p.language,'auto');assert.equal(p.fps,60);assert.equal(p.padSource,'2');assert.equal(p.lowLatency,false);
 for(const value of [null,'fr','EN',false,'__proto__',{}])assert.equal(ML.normalize({language:value}).language,'auto');
 for(const value of ['zh','en','auto'])assert.equal(ML.normalize({language:value}).language,value);
});
test('manual override precedes QtCar then Chromium and finally English',()=>{
 for(const [explicit,vehicle,browser,expected] of [
  ['en','zh_CN','zh-CN','en'],['zh','en_GB','en','zh'],['auto','en_US','zh-TW','en'],
  ['auto','zh-Hant-HK','en','zh'],['auto','','zh_CN','zh'],['auto','invalid','en-US','en'],
  ['auto','fr','es','en'],['auto',null,'zh-Hans','zh'],['auto',true,null,'en']
 ])assert.equal(L.resolve(explicit,vehicle,{language:browser}),expected);
 assert.equal(L.resolve('auto',null,{languages:['zh-HK','en']}),'zh');
 L.vehicle('zh');L.select('auto');assert.equal(ML.presets[1].label,'均衡');
 L.vehicle('en');assert.equal(ML.presets[1].label,'Balanced');
 L.select('zh');L.vehicle('en');assert.equal(ML.presets[1].label,'均衡');
 L.select('auto');assert.equal(ML.presets[1].label,'Balanced');
});
test('all source messages and static labels have English text with intact placeholders',()=>{
 inEnglish();
 const keys=new Set();
 for(const f of ['app.js','controls.js','model.js','ui.js','stream.js']){
  for(const match of src(f).matchAll(/\bt\('([^'\n]+)'/g))if(han.test(match[1]))keys.add(match[1]);
 }
 const html=src('index.html');
 for(const m of html.matchAll(/data-l10n(?:-aria-label|-placeholder)?="([^"]+)"/g))keys.add(m[1]);
 assert.ok(keys.size>425);
 for(const k of keys){
  const en=L.t(k);assert.ok(en&&!han.test(en),k);
  assert.deepEqual((en.match(/\{\d\}/g)||[]).sort(),(k.match(/\{\d\}/g)||[]).sort(),k);
 }
 assert.equal(L.t('玩家 {0}',1),'Player 1');
 assert.equal(L.t('{0} 的选项','测试 {1} $&'),'Options for 测试 {1} $&');
});
test('six settings pages, gamepad modes, help and library use the active language',()=>{
 const u=ui();inEnglish();
 const p=ML.normalize({language:'en'});
 for(const tab of ['video','audio','input','gamepad','interface','system']){
  for(const mode of ['auto','compat']){
   const s=u.config({...p,decoder:mode,codec:'hevc'},tab,{planar:true,hevc:false,h264:true});
   assert.doesNotMatch(s.replaceAll('简体中文',''),han,tab);
   assert.match(s,/General/);
  }
 }
 assert.doesNotMatch(u.help()+u.computers([],()=>({}),'',false),han);
 assert.doesNotMatch(u.appShell({apps:[],current:0},ML.profile({}),'all',''),han);
 const tile=u.appTile({id:2,title:'设置 & <example>'},0,0,ML.profile({}),p);
 assert.match(tile,/设置 &amp; &lt;example&gt;/);assert.doesNotMatch(tile,/<example>/);
 L.select('zh');assert.match(u.config(p,'gamepad',{}),/测试手柄/);
 assert.match(u.computers([],()=>({}),'',false),/连接你的电脑/);
});
test('audio playback settings and system info only offer Web Audio in both languages',()=>{
 const u=ui(),legacy={...ML.defaults,nativeAudio:true};
 for(const lang of ['zh','en']){
  L.select(lang);
  const audio=u.config(legacy,'audio',{}),system=u.config(legacy,'system',{});
  for(const html of [audio,system]){
   assert.match(html,/Web Audio/);
   assert.doesNotMatch(html,/nativeAudio|PipeWire|原生音频|Native audio|音频首选|Preferred audio/);
  }
  assert.match(audio,lang==='zh'?/保留电脑上的声音/:/Keep audio playing on the PC/);
  assert.match(system,lang==='zh'?/音频输出/:/Audio output/);
 }
});
test('localized diagnostics cover numeric errors, native stages and all Go templates',()=>{
 inEnglish();
 const gd=path.join(__dirname,'../src/companion');
 let count=0;
 for(const f of fs.readdirSync(gd).filter(s=>s.endsWith('.go')&&!s.endsWith('_test.go'))){
  const source=fs.readFileSync(path.join(gd,f),'utf8');
  for(const [,v] of source.matchAll(/"([^"\n]*[\u3400-\u9fff][^"\n]*)"/g)){
   if(v==='失败（'||v==='）。')continue;
   const example=v.replace(/%[ds]/,'-102');
   const message=L.service(example);
   assert.ok(!han.test(message)&&message!==L.t('操作未完成'),v);
   if(example!==v)assert.ok(message.includes('-102'));
   count++;
  }
 }
 assert.ok(count>=60);
 assert.match(L.service('RTSP 协商失败（-1）。请检查 Sunshine 的 RTSP 端口和编码器状态'),/RTSP negotiation failed \(-1\).*encoder/);
 assert.match(L.service('输入连接失败（?）。请检查 Sunshine 所需的 UDP 通信、防火墙和网络访问规则'),/Input connection failed \(\?\).*UDP/);
 assert.match(ML.ipHint('http://x/'),/IP address/);
 assert.match(ML.networkAdvice({stage:'dns'}),/DNS/);
 L.select('zh');assert.equal(L.service('主机返回 HTTP 503，请检查 Sunshine'),'主机返回 HTTP 503，请检查 Sunshine');
});
test('switching existing static controls updates accessible labels and keeps the SVG',()=>{
 const node={nodeType:3,nodeValue:'断开'},svg={nodeType:1};
 const props={'data-l10n':'断开','data-l10n-aria-label':'串流工具','data-l10n-placeholder':'发送文字到电脑'};
 const el={children:[svg],lastChild:node,getAttribute:key=>props[key],setAttribute:(k,v)=>props[k]=v};
 const doc={documentElement:{},querySelectorAll:()=>[el]};
 inEnglish();L.staticText(doc);
 assert.equal(doc.documentElement.lang,'en');assert.equal(node.nodeValue,'Disconnect');assert.equal(el.children[0],svg);
 assert.equal(props['aria-label'],'Stream toolbar');assert.equal(props.placeholder,'Send text to the PC');
 L.select('zh');L.staticText(doc);assert.equal(doc.documentElement.lang,'zh-CN');assert.equal(node.nodeValue,'断开');
});
