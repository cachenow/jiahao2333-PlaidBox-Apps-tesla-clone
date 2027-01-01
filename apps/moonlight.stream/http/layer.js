// SPDX-License-Identifier: AGPL-3.0-or-later
// Local control textures only. No video, typed text or screen captures.
(function(scope){
'use strict';
const maxEncoded=196608,chunk=16384;
const groups=['#stats','#gameControls .shoulders>div','#gameControls .mid','#gameControls .dpad','#gameControls .face','#gameControls .stick','#mouseKeys','#quickKeys','#ribbon','#handle','#windowGlyph','#toast'];
function encode(data){
 if(!data.length||data.length%4||data.length>360000*4)return null;
 const p=new Uint32Array(data.buffer,data.byteOffset,data.length/4);
 const out=new Uint8Array(Math.min(maxEncoded,p.length*5));
 let i=0,k=0;
 while(i<p.length){
  const start=i++;
  while(i<p.length&&i-start<128&&p[i]===p[start])i++;
  const run=i-start>1;
  if(!run)while(i<p.length&&i-start<128&&(i+1===p.length||p[i]!==p[i+1]))i++;
  const end=run?start+1:i,bytes=(end-start)*4;
  if(k+1+bytes>out.length)return null;
  out[k++]=(run?128:0)|(i-start-1);
  out.set(data.subarray(start*4,end*4),k);k+=bytes;
 }
 return out.subarray(0,k);
}
function upload(tile,slot,rev,send){
 if(!tile||tile.data.length!==tile.width*tile.height*4)return false;
 const data=encode(tile.data);
 if(!data)return false;
 for(let off=0;off<data.length;off+=chunk){
  const part=data.subarray(off,off+chunk),msg=new Uint8Array(16+part.length);
  const h=new DataView(msg.buffer);msg[0]=14;msg[1]=slot;
  h.setUint16(2,rev);h.setUint16(4,tile.width);h.setUint16(6,tile.height);
  h.setUint32(8,data.length);h.setUint32(12,off);msg.set(part,16);
  if(send(msg)===false)return false;
 }
 return true;
}
function signature(el,r,w,h){
 // Text input is never part of a tile or its cache signature.
 let extra='';
 if(el.id==='quickKeys'){
  const field=document.querySelector('#textInput');
  if(!field||field===document.activeElement||field.value)return null;
  extra=document.querySelector('#keyRow').scrollLeft;
 }else if(el.id==='handle')extra=el.getAttribute('aria-expanded');
 else if(el.id==='windowGlyph')extra=el.parentElement.disabled;
 else if(!el.id||el.id==='axis'||el.id==='axis2')extra=document.querySelector('#player').style.getPropertyValue('--pad');
 return [w,h,r.width,r.height,el.className,document.documentElement.lang,extra,el.innerHTML].join('|');
}
class Tiles{
 constructor(){this.cache=[];this.rev=0}
 build(head,send,w,h){
  const msg=[15,head[1],head[2],head[3],0];
  if(w<=0||h<=0||!(head[1]&1)||(head[1]&8))return new Uint8Array(msg);
  const idle=document.querySelector('#player').classList.contains('tools-idle');
  let index=0;
  for(const selector of groups){
   for(const el of document.querySelectorAll(selector)){
    const slot=index++;
    if(slot>=24||el.hidden||idle&&(el.id==='handle'||el.id==='windowGlyph'))continue;
    const r=el.getBoundingClientRect();
    if(!(r.width>0&&r.height>0)||getComputedStyle(el).visibility!=='visible')continue;
    const x=Math.max(0,Math.round(r.left*65535/w)),y=Math.max(0,Math.round(r.top*65535/h));
    const right=Math.min(65535,Math.round(r.right*65535/w)),bottom=Math.min(65535,Math.round(r.bottom*65535/h));
    if(right<=x||bottom<=y)continue;
    let rev=0;
    try{
     const sig=signature(el,r,w,h);
     if(sig!==null&&r.left>=-.5&&r.top>=-.5&&r.right<=w+.5&&r.bottom<=h+.5){
      const prev=this.cache[slot];
      if(prev&&prev.el===el&&prev.sig===sig)rev=prev.rev;
      else{
       const tile=scope.MoonPaint.paint(el,r);
       const serial=this.rev=this.rev%65535+1;
       if(upload(tile,slot,serial,send))rev=serial;
       this.cache[slot]={el,sig,rev};
      }
     }
    }catch{this.cache[slot]=null}
    // An editable or unsupported control must keep its DOM hit area.
    const pad=rev?0:Math.ceil(65535/Math.min(w,h));
    const l=Math.max(0,x-pad),t=Math.max(0,y-pad);
    for(const v of [l,t,Math.min(65535,right+pad)-l,Math.min(65535,bottom+pad)-t])msg.push(v>>8,v&255);
    msg.push(rev?slot:255,rev>>8,rev&255);msg[4]++;
   }
  }
  return new Uint8Array(msg);
 }
}
function idleTools(p){
 const player=document.querySelector('#player');
 function wake(){
  if(!p.live||p.disposed)return;
  player.classList.remove('tools-idle');
  clearTimeout(p.idleTimer);
  if(p.isRibbon())return;
  p.idleTimer=setTimeout(()=>{
   if(!p.disposed&&!p.isRibbon()&&!player.querySelector('#drop :focus-visible,#windowToggle:focus-visible')){
    player.classList.add('tools-idle');
    p.syncSurface();
   }
  },4200);
 }
 p.wakeTools=wake;
 p.on(player,'pointerdown',wake,true);
 p.on(player,'pointermove',e=>{if(e.pointerType==='mouse'&&!e.buttons)wake()},{passive:true});
 p.on(player,'keydown',wake,true);
 p.on(player,'focusin',wake,true);
 p.on(player,'focusout',wake,true);
 wake();
}
scope.MoonLayer={Tiles,idleTools,encode,upload};
})(typeof window==='undefined'?globalThis:window);
