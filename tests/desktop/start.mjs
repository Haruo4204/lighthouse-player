// Time from pressing Play to a moving picture, when providers behave and when they do not.
//   node tests/desktop/start.mjs [program] [--public]   --public also streams Sintel (CC BY, Blender Foundation) from its public torrent
import {launch,until,delay,work} from "./lab.mjs";import {serve} from "./fixture.mjs";import http from "node:http";import fs from "node:fs";import path from "node:path";
const exe=process.argv.slice(2).find(a=>!a.startsWith("--")),open=process.argv.includes("--public");
const media=9641,port=9642,base=`http://127.0.0.1:${port}`,good=`http://127.0.0.1:${media}`;
const sintel={infoHash:"08ada5a7a6183aae1e09d831df6748d566095a10",sources:["udp://tracker.opentrackr.org:1337/announce","udp://explodie.org:6969/announce","udp://tracker.torrent.eu.org:451/announce","udp://open.stealth.si:80/announce"].map(t=>"tracker:"+t)};
const dead={infoHash:"00000000000000000000000000000000000000aa"};
const wide={name:"Good 1080p",url:base+"/wide.mkv"},small={name:"Good 720p",url:base+"/small.mp4"};
// [title number, name, streams of provider A, how provider B behaves]
const only=/--only=([\d,]+)/.exec(process.argv.join(" "))?.[1].split(",").map(Number);
const cases=[[1,"everything answers",[wide,small],"empty"],[2,"one provider never answers",[wide,small],"hang"],[3,"best provider needs 6 s",[small],"late"],
 [4,"details never load",[wide,small],"empty"],[5,"first video hangs",[{name:"Hanging 1080p",url:base+"/hang.mkv"},wide,small],"empty"],[6,"prepared by the details page",[wide,small],"hang"],
 ...(open?[[7,"public torrent",[{name:"Sintel 1080p",title:"Sintel.1080p 👤 90",...sintel}],"empty"],[8,"dead torrent first",[{name:"Dead 1080p",title:"Dead.1080p 👤 900",...dead},{name:"Sintel 1080p",title:"Sintel.1080p 👤 90",...sintel}],"empty"]]:[])].filter(([n])=>!only||only.includes(n));
const id=n=>"tt9003"+String(n).padStart(3,"0"),of=u=>cases.find(([n])=>u.includes(id(n)));
http.createServer((q,r)=>{const u=decodeURIComponent(q.url),json=(o,ms=120)=>setTimeout(()=>{r.writeHead(200,{"content-type":"application/json"});r.end(JSON.stringify(o))},ms);
 const manifest=(id,resources,catalogs)=>({id,name:id,version:"1.0.0",types:["movie","series"],resources,idPrefixes:["tt900"],catalogs});
 if(u==="/a/manifest.json")return json(manifest("lighthouse.test.start",["catalog","meta","stream"],[{id:"start",name:"Start",type:"series",extra:[]}]));
 if(u==="/b/manifest.json")return json(manifest("lighthouse.test.second",["stream"],[]));
 const show=n=>({id:id(n),type:"series",name:"Start "+n,poster:good+"/post1.jpg",background:good+"/land1.jpg",releaseInfo:"2020",description:"Local check."});
 if(u.startsWith("/a/catalog/"))return json({metas:cases.map(([n])=>show(n))});
 if(/^\/\w+\.(mkv|mp4)$/.test(u)&&u!=="/hang.mkv"){const p=http.request(good+u,{headers:q.headers},x=>{r.writeHead(x.statusCode,x.headers);x.pipe(r)});p.on("error",()=>r.destroy());r.on("close",()=>p.destroy());return p.end()}
 const c=of(u);if(u==="/hang.mkv"||!c)return u==="/hang.mkv"?0:json({},0);
 if(u.startsWith("/a/meta/"))return c[0]===4?0:json({meta:{...show(c[0]),videos:[1,2,3].map(e=>({id:`${id(c[0])}:1:${e}`,title:"Part "+e,season:1,episode:e,released:"2020-01-01T00:00:00.000Z"}))}});
 if(u.startsWith("/a/stream/"))return json({streams:c[2]},300);
 if(u.startsWith("/b/stream/"))return c[3]==="hang"?0:json({streams:c[3]==="late"?[wide]:[]},c[3]==="late"?6000:100);
}).listen(port,"127.0.0.1");
await serve(media);const app=await launch({...(exe?{exe}:{}),data:"start-"+Date.now(),port:9643});const m=app.main;
for(const p of ["a","b"]){const f=await m.invoke("extension_preview",{address:`${base}/${p}/manifest.json`});const g=await m.invoke("extension_grant",{ticket:f.ticket});await m.invoke("extension_confirm",{ticket:g.ticket,replacement:false})}
await m.invoke("welcome_finish",{ids:[]}).catch(()=>{});
let cards=[];await until(async()=>{const h=await m.invoke("home_snapshot",{refresh:true});cards=h.shelves.flatMap(s=>s.cards).filter(c=>c.title.startsWith("Start "));return cards.length>=cases.length},"titles",30000);
await delay(1500);
for(const [n,name] of cases){const card=cards.find(c=>c.title==="Start "+n).id;
 if(n===6||(n>6&&process.argv.includes("--prepared"))){m.invoke("watch_details",{id:card}).catch(()=>{});m.invoke("watch_sources",{id:card,season:1,episode:1,prepare:true}).catch(()=>{});await delay(2500)}
 const t=Date.now();let sources=0,s;
 try{const found=await m.invoke("watch_sources",{id:card,season:1,episode:1});sources=Date.now()-t;await m.invoke("watch_play",{ids:found.map(x=>x.id)});
 await until(async()=>{s=await m.invoke("player_get_snapshot");if(s.phase==="error")throw new Error(s.errorMessage);return s.phase==="playing"&&s.positionSecs>.05},"play",n>6?75000:30000,20);
 console.log(`${name.padEnd(30)} sources ${String(sources).padStart(5)} ms   picture ${String(Date.now()-t).padStart(6)} ms   ${s.quality??""}p`)}catch(e){console.log(`${name.padEnd(30)} sources ${String(sources).padStart(5)} ms   FAILED after ${Date.now()-t} ms: ${e.message}`)}
 await m.invoke("player_stop").catch(()=>{});await delay(400)}
await app.close();process.exit(0);
