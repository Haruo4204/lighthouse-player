import {launch,until,delay} from "./lab.mjs";import {serve,install,stop,fix} from "./fixture.mjs";
const exe=process.argv[2];const B=await serve(9595);const app=await launch({...(exe?{exe}:{}),data:"stall-"+Date.now(),port:9596});const m=app.main;const h=await install(m);
const c=h.shelves.flatMap(s=>s.cards).find(c=>c.title==="Fixture Show 1");fix.streams=[{name:"Stalls 1080p",url:B+"/stall.mp4"},{name:"Good 720p",url:B+"/wide.mkv"}];
const t=Date.now();const src=await m.invoke("watch_sources",{id:c.id,season:1,episode:1});await m.invoke("watch_play",{ids:src.map(s=>s.id)});let last="",max=0;
await until(async()=>(await m.invoke("player_get_snapshot")).phase==="playing","play",30000).catch(()=>{});await m.invoke("player_speed",{speed:4});
while(Date.now()-t<60000){const s=await m.invoke("player_get_snapshot");const k=[s.phase,s.buffering,s.quality,s.errorMessage].join();if(k!==last){console.log(((Date.now()-t)/1000).toFixed(1),k,"at",s.positionSecs.toFixed(1));last=k}if(s.quality===720&&s.phase==="playing"&&s.positionSecs>max+3){console.log("recovered; furthest before",max.toFixed(1),"now",s.positionSecs.toFixed(1));break}if(s.quality===1080)max=Math.max(max,s.positionSecs);await delay(150)}
await m.invoke("player_stop");console.log("watched?",(await m.invoke("library_snapshot")).watched.length);await app.close();stop();process.exit(0)
