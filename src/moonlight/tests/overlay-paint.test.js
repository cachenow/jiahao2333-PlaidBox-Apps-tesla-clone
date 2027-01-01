// SPDX-License-Identifier: AGPL-3.0-or-later
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs'),path=require('node:path'),os=require('node:os');
const {pathToFileURL}=require('node:url');
const src=name=>fs.readFileSync(path.join(__dirname,'../../../apps/moonlight.stream/http',name),'utf8');

test('control textures reject unbounded sizes and never copy IME text',()=>{
 const host={},input={value:'not for the texture'},doc={activeElement:null};
 let requested=0;
 doc.createElement=()=>{requested++;throw Error('no surface')};
 new Function('window','document','getComputedStyle',src('overlay.js'))(host,doc,()=>({visibility:'visible'}));
 const el={id:'stats'},r={left:0,top:0,width:10,height:10};
 for(const delta of [{width:0},{height:NaN},{left:Infinity},{top:NaN},{width:2049},{height:1025},{width:700,height:600}]){
  assert.equal(host.MoonPaint.paint(el,{...r,...delta}),null);
 }
 const keys={id:'quickKeys',querySelector:()=>input};
 assert.equal(host.MoonPaint.paint(keys,r),null);
 input.value='';doc.activeElement=input;
 assert.equal(host.MoonPaint.paint(keys,r),null);
 assert.equal(requested,0);
 assert.equal(host.MoonPaint.paint(el,r),null);
 assert.equal(requested,1);
});

// Optional real Chromium test. Build a local page with the exact shipped
// CSS and icons. There is no session, companion, network or display access.
function browserProbe(){
 const $=id=>document.querySelector(id);
 function assert(ok,name){if(!ok)throw Error(name)}
 const grab=el=>MoonPaint.paint(el,el.getBoundingClientRect());
 const count=(buf,low,high)=>{
  let n=0;for(let i=3;i<buf.length;i+=4)if(buf[i]>=low&&buf[i]<=high)n++;
  return n;
 };
 try{
  const player=$('#player');
  player.hidden=false;player.appendChild($('#windowToggle'));
  for(const selector of ['#drop','#mouseKeys','#quickKeys','#gameControls','#stats','#toast'])$(selector).hidden=false;
  $('#drop').classList.add('open');
  $('#handle').setAttribute('aria-expanded','true');
  $('#windowGlyph').innerHTML=MoonUI.icon('expandWindow');
  $('#stats').textContent='1280 × 720 H.264 · VA-API\n30 FPS · 18 ms';
  $('#toast').textContent='播放音量 80% · Volume';
  $('#keyRow').innerHTML='<button>Esc</button><button>↑</button>';
  const list='#windowGlyph,#handle,#ribbon,#quickKeys,#mouseKeys,#stats,#toast,#gameControls .stick,#gameControls .dpad,#gameControls .face,#gameControls .mid,#gameControls .shoulders>div';
  let checked=0;
  for(const locale of ['zh','en']){
   MoonLocale.select(locale);MoonLocale.staticText(document);
   for(const el of document.querySelectorAll(list)){
    const title=(el.id||el.className||el.parentNode.className)+' '+locale;
    if(getComputedStyle(el).visibility==='hidden'){
     assert(!grab(el),title+' hidden');continue;
    }
    const r=el.getBoundingClientRect(),tile=grab(el);
    assert(tile&&tile.width===Math.ceil(r.width)&&tile.height===Math.ceil(r.height),title+' bounds');
    assert(tile.data instanceof Uint8ClampedArray&&tile.data.length===tile.width*tile.height*4,title+' RGBA');
    assert(count(tile.data,60,200)>50,title+' alpha');
    assert(count(tile.data,190,255)>5,title+' foreground');
    if(el.id!=='handle')assert(count(tile.data,0,0)>8,title+' clear corners');
    checked++;
   }
  }
  const different=(el,action)=>{
   const bytes=grab(el).data;action();
   const next=grab(el).data;
   assert(bytes.some((v,i)=>v!==next[i]),el.id+' changed');
  };
  different($('#handle'),()=>$('#handle').setAttribute('aria-expanded','false'));
  different($('#windowGlyph'),()=>$('#windowGlyph').innerHTML=MoonUI.icon('restoreWindow'));
  different($('#axis'),()=>$('#axis div').style.transform='translate(70%,0)');
  different($('.face'),()=>$('.face button').classList.add('pressed'));
  const opacity=()=>count(grab($('.dpad')).data,120,255);
  assert(opacity()>0,'pad high opacity');
  player.style.setProperty('--pad','.30');
  assert(opacity()===0,'pad low opacity');
  $('#textInput').focus();assert(!grab($('#quickKeys')),'IME kept in Chromium');
  document.body.textContent='TILES_OK '+checked;
 }catch(error){document.body.textContent='TILES_FAIL '+String(error)}
}
const browser=process.env.ML_TEST_CHROMIUM;
test('offscreen tiles retain alpha, control states and localised labels',{skip:!browser},()=>{
 const folder=fs.mkdtempSync(path.join(os.tmpdir(),'moon-overlay-'));
 try{
  const page=path.join(folder,'probe.html');
  const html=src('index.html').replace(/<script[^>]*><\/script>|<link[^>]*>|<img[^>]*>/g,'')
   .replace('</head>',()=>'<style>'+src('app.css')+'</style></head>')
   .replace('</body>',()=>['i18n.js','ui.js','overlay.js'].map(x=>'<script>'+src(x)+'</script>').join('')+
    '<script>('+browserProbe.toString()+')()</script></body>');
  fs.writeFileSync(page,html);
  for(const size of ['1920,1200','1224,820','684,534']){
   const output=require('node:child_process').execFileSync(browser,[
    '--headless=new','--disable-gpu','--disable-extensions','--disable-background-networking',
    '--disable-component-update','--no-first-run','--disable-sync','--no-default-browser-check',
    '--user-data-dir='+path.join(folder,'profile'),'--window-size='+size,'--dump-dom',pathToFileURL(page).href
   ],{encoding:'utf8',windowsHide:true,timeout:25000,stdio:['ignore','pipe','pipe']});
   assert.equal(output.match(/<body[^>]*>([^<]+)/)?.[1]?.trim(),size==='684,534'?'TILES_OK 26':'TILES_OK 28');
  }
 }finally{fs.rmSync(folder,{recursive:true,force:true,maxRetries:3})}
});
