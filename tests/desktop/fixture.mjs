import http from "node:http"; import fs from "node:fs"; import path from "node:path"; import {execFileSync} from "node:child_process"; import {work,until} from "./lab.mjs";
export const fix={slow:0,streams:null,log:[]};
const F=path.join(work,"media"); let base;
/** Small made-up videos: one with three audio and three subtitle languages, one short, one for the stalling server. */
function media(){if(fs.existsSync(path.join(F,"stall-src.mp4")))return;fs.mkdirSync(F,{recursive:true});const ff=(...a)=>execFileSync("ffmpeg",["-v","error","-y",...a],{cwd:F,stdio:"ignore"});
 for(const [n,t] of [["eng","Hello from English"],["ara","مرحبا بالعربية"],["fre","Bonjour en francais"]])fs.writeFileSync(path.join(F,n+".srt"),Array.from({length:37},(_,i)=>{const c=s=>`00:0${Math.floor(s/60)}:${String(s%60).padStart(2,"0")},000`;return `${i+1}\n${c(i*4)} --> ${c(i*4+4)}\n${t} ${i+1}\n`}).join("\n"));
 const x=["-c:v","libx264","-preset","veryfast","-pix_fmt","yuv420p","-g","48"];
 ff("-f","lavfi","-i","testsrc2=s=1920x800:r=24:d=150",...[330,440,550].flatMap(f=>["-f","lavfi","-i",`sine=${f}:d=150`]),"-i","fre.srt","-i","ara.srt","-i","eng.srt",...[0,1,2,3,4,5,6].flatMap(i=>["-map",String(i)]),...x,"-c:a","aac","-c:s","srt",
  ...["jpn","eng","fre"].flatMap((l,i)=>[`-metadata:s:a:${i}`,`language=${l}`]),...["fre","ara","eng"].flatMap((l,i)=>[`-metadata:s:s:${i}`,`language=${l}`]),"-disposition:a:0","default","-disposition:s:0","default","wide.mkv");
 ff("-f","lavfi","-i","testsrc2=s=1280x720:r=24:d=40","-f","lavfi","-i","sine=440:d=40",...x,"-c:a","aac","-movflags","+faststart","small.mp4");
 ff("-i","wide.mkv","-map","0:v","-map","0:a:1","-c","copy","-movflags","+faststart","stall-src.mp4");}
const genres=[["Drama","Sci-Fi"],["Comedy"],["Action","Adventure"],["Sci-Fi & Fantasy"],["Thriller"],["Drama","Crime"]];
const mk=(type,i)=>({id:`tt900${type==="movie"?1:2}${String(i).padStart(3,"0")}`,type,name:type==="movie"?`Fixture Movie ${i}`:`Fixture Show ${i}`,releaseInfo:String(2026-i%30),released:`${2026-i%30}-0${1+i%9}-10T00:00:00.000Z`,genres:genres[i%6],imdbRating:String((9.5-(i%40)/10).toFixed(1)),runtime:"112 min",country:"France",
 poster:`${base}/post${1+i%8}.jpg`,background:`${base}/land${1+i%8}.jpg`,description:"A lighthouse keeper on a remote northern coast finds a signal that should not exist, and follows it across two decades, three cities and one very long winter. What begins as a favour for an old friend becomes a search for the person who sent it, and for the reason they stopped. Along the way old loyalties break, new ones form, and the light keeps turning over the water every night without fail.",cast:["Avery Stone","Noor Haddad","Jun Park"],director:["Mara Lind"]});
const server=http.createServer((q,r)=>{const u=decodeURIComponent(q.url);fix.log.push(u);
 const json=(o)=>setTimeout(()=>{r.writeHead(200,{"content-type":"application/json"});r.end(JSON.stringify(o))},fix.slow);
 if(u==="/manifest.json")return json({id:"lighthouse.test.fixture",name:"Fixture",version:"1.0.0",types:["movie","series"],resources:["catalog","meta","stream","subtitles"],idPrefixes:["tt900"],catalogs:["movie","series"].map(type=>({id:"fixture",name:"Fixture "+type,type,extra:[{name:"search"},{name:"skip"}]}))});
 let m;
 if(m=/^\/catalog\/(\w+)\/fixture(?:\/(.*))?\.json/.exec(u)){const s=Number(/skip=(\d+)/.exec(m[2]??"")?.[1]??0);const term=/search=([^&]*)/.exec(m[2]??"")?.[1];let l=Array.from({length:120},(_,i)=>mk(m[1],i+1));l=term?l.filter(x=>x.name.toLowerCase().includes(term.toLowerCase())):l.slice(s,s+40);return json({metas:l})}
 if(m=/^\/meta\/(\w+)\/tt900\d(\d+)/.exec(u)){const x=mk(m[1],Number(m[2]));if(m[1]==="movie")x.trailerStreams=[{title:"Trailer",ytId:"x"}],x.trailers=undefined;if(m[1]==="movie")x.trailerStreams=[{url:base+"/small.mp4"}];
  if(m[1]==="series")x.videos=[1,2,3].flatMap(s=>Array.from({length:8},(_,e)=>({id:`${x.id}:${s}:${e+1}`,title:`Chapter ${s}.${e+1}`,season:s,episode:e+1,released:"2024-01-01T00:00:00.000Z",thumbnail:`${base}/land${1+(s+e)%8}.jpg`,overview:"The crew reaches the harbour and learns who sent the first message."})));return json({meta:x})}
 if(u.startsWith("/stream/"))return json({streams:fix.streams??[{name:"Fixture 1080p",url:base+"/wide.mkv"},{name:"Fixture 720p",url:base+"/small.mp4"}]});
 if(u.startsWith("/subtitles/"))return json({subtitles:[{id:"e",lang:"eng",url:base+"/eng.srt"},{id:"s",lang:"spa",url:base+"/fre.srt"},{id:"a",lang:"ara",url:base+"/ara.srt"}]});
 if(u==="/stall.mp4"){const full=fs.readFileSync(path.join(F,"stall-src.mp4"));const n=Math.floor(full.length*.18);const g=/^bytes=(\d+)-/.exec(q.headers.range??"");const a=g?+g[1]:0;r.writeHead(g?206:200,{"accept-ranges":"bytes","content-type":"video/x-matroska","content-length":full.length-a,...(g?{"content-range":`bytes ${a}-${full.length-1}/${full.length}`}:{})});if(a<n)r.write(full.subarray(a,n));else if(a>full.length*.9)r.end(full.subarray(a));return}
 const f=path.join(F,path.basename(u));if(!fs.existsSync(f)){r.writeHead(404);return r.end()}
 const size=fs.statSync(f).size,t={".mkv":"video/x-matroska",".mp4":"video/mp4",".jpg":"image/jpeg",".srt":"text/plain"}[path.extname(f)];const g=/^bytes=(\d+)-(\d*)$/.exec(q.headers.range??"");const a=g?+g[1]:0,b=g&&g[2]?Math.min(+g[2],size-1):size-1;
 if(a>=size){r.writeHead(416);return r.end()}
 r.writeHead(g?206:200,{"accept-ranges":"bytes","content-type":t,"content-length":b-a+1,...(g?{"content-range":`bytes ${a}-${b}/${size}`}:{})});if(q.method==="HEAD")return r.end();fs.createReadStream(f,{start:a,end:b}).on("error",()=>r.destroy()).pipe(r).on("error",()=>{});
});
export async function serve(port){media();base=`http://127.0.0.1:${port}`;await new Promise(r=>server.listen(port,"127.0.0.1",r));return base}
export async function install(m){const f=await m.invoke("extension_preview",{address:base+"/manifest.json"});const g=await m.invoke("extension_grant",{ticket:f.ticket});await m.invoke("extension_confirm",{ticket:g.ticket,replacement:false});await m.eval("location.reload()");await new Promise(r=>setTimeout(r,600));
 await m.invoke("welcome_finish",{ids:[]}).catch(()=>{});await m.eval("location.reload()");
 return until(async()=>{const h=await m.invoke("home_snapshot",{refresh:true});return h.shelves.some(s=>s.cards.some(c=>c.title.startsWith("Fixture")))&&h},"fixture home")}
export const stop=()=>server.close();
