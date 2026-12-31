import {launch,until,delay,work} from "./lab.mjs";import path from "node:path";import {serve,install,stop,fix} from "./fixture.mjs";import {execFileSync} from "node:child_process";
await serve(9581);const app=await launch({data:"play2-"+Date.now(),port:9577});const m=app.main;const t0=Date.now();
const note=(...a)=>console.log(((Date.now()-t0)/1000).toFixed(1),...a);let bad=0;const check=(name,ok,x="")=>{if(!ok)bad++;note(ok?"PASS":"FAIL",name,x)};
const snap=()=>m.invoke("player_get_snapshot");const page=()=>m.eval(`(()=>{const p=document.querySelector('[data-glass][data-video]');return p?{video:p.dataset.video,text:p.innerText.slice(0,200)}:null})()`);
const press=(k,c)=>m.key(k,c??k,{Escape:27," ":32,f:70,n:78,m:77,ArrowRight:39}[k]);
const playing=(t=15000)=>until(async()=>{const s=await snap();return s.phase==="playing"&&s.positionSecs>.1&&s},"playing",t,50);
try{
await install(m);await until(()=>m.eval(`document.querySelectorAll('[data-card]').length>8`),"cards");await until(()=>m.eval(`document.querySelector('[data-intro]').dataset.intro==='done'`),"intro");
await m.eval(`document.querySelector('nav button[aria-label="TV Shows"]').click()`);
await until(()=>m.eval(`!!document.querySelector('[data-tile-index][aria-label^="Fixture Show"]')`),"grid");
await m.eval(`document.querySelector('[data-tile-index][aria-label^="Fixture Show"]').click()`);
await until(()=>m.eval(`document.querySelectorAll('[role=dialog] li').length>0`),"episodes");await delay(500);
await m.eval(`document.querySelector('[role=dialog] ol').scrollIntoView({block:'start'})`);await delay(200);const y=await m.eval(`document.querySelector('[role=dialog]').scrollTop`);
let t=Date.now();await m.eval(`document.querySelectorAll('[role=dialog] li button')[2].click()`);
let s=await playing();check("episode 2 from the list",s.season===1&&s.episode===2,`${Date.now()-t} ms`);
await delay(900);check("one window, video uncovered",(await page())?.video==="true");
s=await snap();const sel=k=>s.tracks.find(t=>t.kind===k&&t.selected)?.language;check("original audio (French) and English subtitles, not the file's own defaults",sel("audio")==="fr"&&sel("subtitle")==="en",sel("audio")+"/"+sel("subtitle"));
await press("f","KeyF");await delay(900);check("fullscreen",await m.eval("innerWidth===screen.width&&innerHeight===screen.height"));
await press("f","KeyF");await delay(900);check("back to window",await m.eval("innerHeight<screen.height"));
await press("ArrowRight");await delay(600);s=await snap();check("skip ahead",s.positionSecs>10,s.positionSecs);
await press(" ","Space");await delay(400);check("pause",(await snap()).phase==="paused");await press(" ","Space");
await m.invoke("player_select_track",{kind:"subtitle",id:2});await m.invoke("player_set_volume",{volume:3});await delay(300);
await press("n","KeyN");s=await until(async()=>{const s=await snap();return s.episode===3&&s.phase==="playing"&&s.positionSecs>.1&&s},"next");check("next episode",true);await delay(500);s=await snap();
check("chosen subtitle language is kept",sel("subtitle")==="ar",sel("subtitle"));check("volume is kept",Math.round(s.volume)===3,s.volume);
await press("Escape");await delay(700);check("closed to the same page and place",!(await page())&&Math.abs(await m.eval(`document.querySelector('[role=dialog]').scrollTop`)-y)<3);
check("progress shown on the page",await until(()=>m.eval(`!!document.querySelector('[role=dialog] li i')`),"progress",4000).catch(()=>false));
fix.streams=[];await m.eval(`document.querySelectorAll('[role=dialog] li button')[6].click()`);
const e=await until(async()=>{const p=await page();return p&&/Try again/.test(p.text)&&p},"error",15000);check("no source is explained",e.video==="false",e.text.replace(/\n+/g," / "));
fix.streams=[{name:"Dead",url:"http://127.0.0.1:9581/nothing.mkv"},{name:"Short",url:"http://127.0.0.1:9581/small.mp4"}];
await m.eval(`[...document.querySelectorAll('[data-glass][data-video] button')].find(b=>b.textContent==='Try again').click()`);
s=await playing(25000);check("a dead source falls back to the next",true,s.durationSecs);
await m.invoke("player_seek",{positionSecs:s.durationSecs-2});s=await until(async()=>{const x=await snap();return x.episode===5&&x.phase==="playing"&&x},"autoplay",25000);check("next episode starts by itself",true);
await press("Escape");await delay(700);check("closed again",!(await page()));
}catch(e){bad++;note("FAIL",e.message,JSON.stringify(await snap().catch(()=>0)).slice(0,400));note("page",JSON.stringify(await page().catch(()=>0)));await m.shot(path.join(work,"fail.png"))}
console.log([...new Set(m.log.filter(x=>!/404|callback id|IPC custom|CORS|ERR_FAILED/.test(x)).map(x=>x.slice(0,260)))].slice(0,8).join("\n"));await app.close();stop();console.log(bad?"FAILED "+bad:"ALL PASS");process.exit(0)
