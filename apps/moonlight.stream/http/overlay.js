// SPDX-License-Identifier: AGPL-3.0-or-later
// Draw one local control into an alpha tile. The native child handles video,
// Chromium still owns layout, hit testing, focus, translations and the IME.
(() => {
'use strict';
const surfaces=new WeakMap();
const px=s=>parseFloat(s)||0;
function shape(ctx,r,radius,fill,border,edge=1){
 const d=border?edge/2:0,w=r.width-2*d,h=r.height-2*d;
 if(w<=0||h<=0)return;
 const cap=Math.min(w,h)/2;
 ctx.beginPath();
 ctx.roundRect(r.left+d,r.top+d,w,h,Array.isArray(radius)?radius:Math.min(cap,Math.max(0,radius-d)));
 ctx.fillStyle=fill;ctx.fill();
 if(border){
  ctx.strokeStyle=border;ctx.lineWidth=edge;ctx.stroke();
 }
}
function labelStyle(ctx,s){
 ctx.font=s.fontWeight+' '+s.fontSize+' '+s.fontFamily;
 ctx.textBaseline='middle';ctx.textAlign='center';ctx.fillStyle=s.color;
 if('letterSpacing' in ctx)ctx.letterSpacing=s.letterSpacing==='normal'?'0px':s.letterSpacing;
}
function icon(ctx,el,color){
 const svg=el.querySelector('svg.ico'),d=svg?.querySelector('path')?.getAttribute('d');
 if(!d)return;
 const r=svg.getBoundingClientRect();
 ctx.save();
 ctx.translate(r.left+r.width/2,r.top+r.height/2);
 ctx.scale(r.width/24,r.height/24);
 if(el.id==='handle'&&el.getAttribute('aria-expanded')==='true')ctx.rotate(Math.PI);
 ctx.translate(-12,-12);
 ctx.strokeStyle=color;ctx.lineWidth=px(getComputedStyle(svg).strokeWidth)||1.75;
 ctx.lineCap=ctx.lineJoin='round';ctx.stroke(new Path2D(d));
 ctx.restore();
}
// Use the browser's text positions. The ribbon switches from a row to
// stacked icons and wraps into two rows on small or docked windows.
function button(ctx,el,pad){
 const r=el.getBoundingClientRect();
 if(r.width<=0||r.height<=0)return;
 const s=getComputedStyle(el),on=el.classList.contains('on');
 const pressed=el.classList.contains('pressed')||el.matches(':active');
 const rad=s.borderTopLeftRadius.endsWith('%')?r.height/2:px(s.borderTopLeftRadius);
 ctx.save();
 if(pad){
  ctx.globalAlpha=Number(s.opacity);
  shape(ctx,r,rad,pressed?'#326fcbee':'#0d1a30a0','#ffffff98',1.5);
 }else if(el.parentElement.id==='ribbon'){
  if(on||pressed)shape(ctx,r,rad,pressed?'#7fc3ff62':'#67b6ff35');
 }else{
  const primary=el.classList.contains('primary'),mouse=el.hasAttribute('data-mouse');
  shape(ctx,r,rad,pressed?'#3273cde6':primary?'#327fdbe8':mouse?'#101a2e99':'#53668080',mouse?'#ffffff61':'#ffffff2c');
 }
 const color=on?'#a8deff':s.color;
 icon(ctx,el,color);
 const node=el.lastChild;
 if(node?.nodeType===3&&node.data.trim()){
  const range=document.createRange();range.selectNodeContents(node);
  const b=range.getBoundingClientRect();
  labelStyle(ctx,s);ctx.fillStyle=color;
  ctx.fillText(node.data.trim(),b.left+b.width/2,b.top+b.height/2,Math.min(r.width-2,b.width+1));
 }
 ctx.restore();
}
// Stats and notifications are a single text node. Obtain line breaks from
// Chromium, only bisecting a line when it actually wraps. No DOM mutations.
function lines(ctx,el,r,s){
 const node=el.firstChild;
 if(node?.nodeType!==3)return;
 const range=document.createRange(),str=node.data,center=el.id==='toast';
 const x=r.left+px(s.borderLeftWidth)+px(s.paddingLeft);
 const max=r.width-(x-r.left)*2;
 if(max<=0)return;
 labelStyle(ctx,s);
 ctx.textAlign=center?'center':'left';
 let lo=0;
 while(lo<str.length){
  let end=str.indexOf('\n',lo);
  if(end<0)end=str.length;
  if(end===lo){lo++;continue}
  range.setStart(node,lo);range.setEnd(node,end);
  const first=range.getClientRects()[0];
  if(!first){lo=end;continue}
  if(range.getBoundingClientRect().height>first.height+2){
   let a=lo+1,b=end;
   while(a<b){
    const middle=Math.ceil((a+b)/2);
    range.setEnd(node,middle);
    if(range.getBoundingClientRect().bottom>first.bottom+2)b=middle-1;else a=middle;
   }
   end=a;
  }
  const text=str.slice(lo,end).trim().replace(/[ \t]+/g,' ');
  ctx.fillText(text,center?r.left+r.width/2:x,first.top+first.height/2,max);
  lo=end;
 }
}
function control(ctx,el,r,s){
 const radius=px(s.borderTopLeftRadius);
 switch(el.id){
  case 'windowGlyph':
  case 'handle':{
   const open=el.id==='handle'&&el.getAttribute('aria-expanded')==='true';
   const rad=open?px(s.borderBottomLeftRadius):radius;
   shape(ctx,r,open?[0,0,rad,rad]:rad,'#0e182b88','#ffffff47');
   icon(ctx,el,s.color);return;
  }
  case 'stats':
  case 'toast':
   shape(ctx,r,radius,'#07111fad','#ffffff36');
   lines(ctx,el,r,s);return;
  case 'axis':
  case 'axis2':{
   ctx.globalAlpha=Number(s.opacity);
   shape(ctx,r,r.width/2,'#0d1a3096','#ffffff8a',1.5);
   const knob=el.firstElementChild.getBoundingClientRect();
   shape(ctx,knob,knob.width/2,'#bfd5f2c9','#ffffff77');
   return;
  }
  case 'quickKeys':{
   shape(ctx,r,radius,'#0e182ba8','#ffffff42');
   const row=el.querySelector('#keyRow'),clip=row.getBoundingClientRect();
   ctx.save();ctx.beginPath();ctx.rect(clip.left,clip.top,clip.width,clip.height);ctx.clip();
   for(const child of row.querySelectorAll('button'))button(ctx,child,false);
   ctx.restore();
   const field=el.querySelector('#textInput'),box=field.getBoundingClientRect(),style=getComputedStyle(field);
   shape(ctx,box,px(style.borderTopLeftRadius),'#0611238a','#ffffff3a');
   labelStyle(ctx,style);ctx.fillStyle='#b7c6dc';ctx.textAlign='left';
   const padding=px(style.paddingLeft);
   if(box.width>2*padding)ctx.fillText(field.placeholder,box.left+padding,box.top+box.height/2,box.width-2*padding);
   for(const child of el.querySelectorAll('#textForm button'))button(ctx,child,false);
   return;
  }
  case 'ribbon':
   shape(ctx,r,radius,'#0c172aaa','#ffffff42');break;
 }
 const pad=!!el.closest('#gameControls');
 for(const child of el.querySelectorAll('button'))button(ctx,child,pad);
}
function paint(el,rect){
 const width=Math.ceil(rect?.width),height=Math.ceil(rect?.height);
 if(!(width>0&&height>0)||width>2048||height>1024||width*height>360000)return null;
 if(!el||el.hidden||!Number.isFinite(rect.left)||!Number.isFinite(rect.top))return null;
 try{
  const style=getComputedStyle(el);
  if(style.visibility!=='visible'||style.display==='none')return null;
  // Do not rasterize typed text or reimplement the system's selection/IME.
  if(el.id==='quickKeys'){
   const field=el.querySelector('#textInput');
   if(!field||field===document.activeElement||field.value)return null;
  }
  let ctx=surfaces.get(el);
  if(!ctx){
   ctx=document.createElement('canvas').getContext('2d',{alpha:true,willReadFrequently:true});
   if(!ctx)return null;
   surfaces.set(el,ctx);
  }
  const canvas=ctx.canvas;
  if(canvas.width!==width)canvas.width=width;
  if(canvas.height!==height)canvas.height=height;
  ctx.clearRect(0,0,width,height);
  ctx.save();
  ctx.scale(width/rect.width,height/rect.height);
  ctx.translate(-rect.left,-rect.top);
  control(ctx,el,rect,style);
  ctx.restore();
  return {width,height,data:ctx.getImageData(0,0,width,height).data};
 }catch{
  surfaces.delete(el);
  return null;
 }
}
window.MoonPaint=Object.freeze({paint});
})();
