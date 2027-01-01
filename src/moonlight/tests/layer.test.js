// SPDX-License-Identifier: AGPL-3.0-or-later
'use strict';
const test=require('node:test'),assert=require('node:assert/strict');
const fs=require('node:fs'),path=require('node:path');
const script=fs.readFileSync(path.join(__dirname,'../../../apps/moonlight.stream/http/layer.js'),'utf8');
function setup(host={},doc={}){
 new Function('window','document','getComputedStyle',script)(host,doc,()=>({visibility:'visible'}));
 return host.MoonLayer;
}
function decoded(data){
 const bytes=[];
 for(let i=0;i<data.length;){
  const tag=data[i++],length=(tag&127)+1;
  for(let j=0;j<length;j++){
   const k=i+(tag&128?0:j*4);
   bytes.push(...data.subarray(k,k+4));
  }
  i+=tag&128?4:length*4;
 }
 return Buffer.from(bytes);
}
test('RGBA chunks keep boundaries and decode exactly; reject capacity and partial failures',()=>{
 const layer=setup(),w=160,h=120;
 const pixels=new Uint8ClampedArray(w*h*4);
 for(let i=0;i<pixels.length;i++)pixels[i]=i<5160||i%688<40?0:i%241;
 const parts=[];
 assert(layer.upload({data:pixels,width:w,height:h},7,9001,packet=>parts.push(Buffer.from(packet))));
 assert(parts.length>1);
 let next=0,encoded=layer.encode(pixels);
 for(const part of parts){
  assert.equal(part[0],14);assert.equal(part[1],7);assert.equal(part.readUInt16BE(2),9001);
  assert.equal(part.readUInt16BE(4),w);assert.equal(part.readUInt16BE(6),h);
  assert.equal(part.readUInt32BE(8),encoded.length);assert.equal(part.readUInt32BE(12),next);
  assert(part.length<=16400);next+=part.length-16;
 }
 assert.deepEqual(decoded(Buffer.concat(parts.map(p=>p.subarray(16)))),Buffer.from(pixels));
 assert.equal(layer.upload({data:pixels,width:w,height:h},4,1,()=>false),false);
 assert.equal(layer.encode(new Uint8ClampedArray(4*360001)),null);
 assert.equal(layer.encode(new Uint8ClampedArray(0)),null);
 assert.equal(layer.encode(Uint8ClampedArray.from({length:240000},(_,i)=>i%251)),null);
});
test('idle overlay skips blending and unchanged controls retain texture and lease',()=>{
 let idle=false,painted=0;
 const player={classList:{contains:()=>idle}};
 const handle={id:'handle',innerHTML:'<svg>',className:'',getAttribute:()=>0,
   getBoundingClientRect:()=>({left:1,top:1,right:11,bottom:11,width:10,height:10})};
 const host={MoonPaint:{paint:()=>{painted++;return {data:new Uint8ClampedArray(400),height:10,width:10}}}};
 const doc={documentElement:{lang:'en'},querySelector:()=>player,querySelectorAll:s=>s==='#handle'?[handle]:[]};
 const {Tiles}=setup(host,doc),cache=new Tiles(),parts=[];
 const render=(flags=1)=>cache.build([13,flags,0,40],b=>parts.push(b),1000,540);
 const initial=render();assert.equal(initial[0],15);assert.equal(initial[4],1);
 for(let i=0;i<12;i++)assert.deepEqual(render(),initial);
 assert.equal(painted,1);assert.equal(parts.length,1);
 idle=true;assert.equal(render()[4],0);
 idle=false;assert.deepEqual(render(),initial);assert.equal(painted,1);
 assert.equal(render(0)[4],0);assert.equal(render(9)[4],0);
 handle.innerHTML='alternate';assert.notDeepEqual(render(),initial);assert.equal(painted,2);
 host.MoonPaint.paint=()=>null;handle.innerHTML='fail';
 assert.deepEqual([...render().subarray(-3)],[255,0,0]);
});
