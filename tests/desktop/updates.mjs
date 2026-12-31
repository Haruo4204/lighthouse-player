// Updates against a local server, with a key made for this run and an installer that only leaves a note.
//   node tests/desktop/updates.mjs     needs a development build, rustc, and npx (fetches the Tauri CLI once)
import http from "node:http";import fs from "node:fs";import path from "node:path";import {execFileSync,spawnSync} from "node:child_process";
import {launch,until,delay,work} from "./lab.mjs";
const dir=path.join(work,"updates-"+Date.now());fs.mkdirSync(dir,{recursive:true});const at=n=>path.join(dir,n);
fs.writeFileSync(at("setup.rs"),`fn main(){let a:Vec<String>=std::env::args().skip(1).collect();std::fs::write(std::env::var("LH_MARK").unwrap(),a.join(" ")).unwrap();}`);
execFileSync("rustc",["-O",at("setup.rs"),"-o",at("setup.exe")]);
fs.writeFileSync(at("changed.exe"),Buffer.concat([fs.readFileSync(at("setup.exe")),Buffer.from("x")]));
const cli=(...a)=>{const r=spawnSync("npx",["--yes","@tauri-apps/cli@2.13.1","signer",...a],{shell:true,cwd:dir});if(r.status)throw new Error(String(r.stderr))};
for(const k of ["good","other"])cli("generate","--ci","-p","test","-w",k+".key");
const signed={};const sign=(name,key,version)=>{cli("sign","-f",key+".key","-p","test",...(version?["--app-version",version]:[]),"setup.exe");signed[name]=fs.readFileSync(at("setup.exe.sig"),"utf8").trim()};
sign("good","good","0.2.0");sign("another key","other","0.2.0");sign("another version","good","0.1.5");sign("no version","good");
let mode="";const bytes=()=>fs.readFileSync(at(mode==="changed file"?"changed.exe":"setup.exe"));
const server=http.createServer(async(q,r)=>{
 if(q.url==="/latest.json"){if(mode==="server error"){r.statusCode=500;return r.end()}if(mode==="not a manifest")return r.end("<html>");
  r.setHeader("content-type","application/json");return r.end(JSON.stringify({version:mode==="same version"?"0.1.0":"0.2.0",notes:"Test notes",platforms:{"windows-x86_64":{signature:signed[mode]??signed.good,url:`http://127.0.0.1:${server.address().port}/setup.exe`}}}))}
 if(mode==="missing file"){r.statusCode=404;return r.end()}
 const b=bytes();r.setHeader("content-length",b.length);if(mode==="lost connection"){r.write(b.subarray(0,5000));await delay(150);return r.destroy()}r.end(b)});
await new Promise(r=>server.listen(0,"127.0.0.1",r));
const env={LIGHTHOUSE_UPDATE_ENDPOINT:`http://127.0.0.1:${server.address().port}/latest.json`,LIGHTHOUSE_UPDATE_KEY:fs.readFileSync(at("good.key.pub"),"utf8").trim(),LH_MARK:at("ran.txt")};
let bad=0;const check=(name,ok,x="")=>{if(!ok)bad++;console.log(ok?"PASS":"FAIL",name,ok?"":x)};
const data=path.basename(dir)+"/app";let app=await launch({data,port:9644,env}),m=app.main;const ran=()=>fs.existsSync(at("ran.txt"));
const ask=c=>m.invoke(c).catch(e=>"error: "+(e.message??e));
try{
 check("has a channel",(await ask("update_state")).configured,"not a development build?");
 for(mode of ["server error","not a manifest"]){const r=await ask("update_check");check(mode,/could not be checked/.test(r),r)}
 mode="same version";const same=await ask("update_check");check(mode,same.available===null,JSON.stringify(same));
 for(mode of ["another key","another version","no version","changed file"]){await ask("update_check");const r=await ask("update_install");check(mode+" is refused",/could not be verified/.test(r)&&!ran(),r)}
 for(mode of ["missing file","lost connection"]){await ask("update_check");const r=await ask("update_install");check(mode,/could not be downloaded/.test(r)&&!ran(),r)}
 mode="good";await ask("update_check");m.invoke("update_install").catch(()=>{});
 await until(()=>app.proc.exitCode!==null,"Lighthouse closes",15000);await until(ran,"the installer runs",5000);check("installer starts as an update",/\/UPDATE/.test(fs.readFileSync(at("ran.txt"),"utf8")));
 check("library copied",fs.readdirSync(at("app/data/before-updates")).length===1);m.s.close();
 app=await launch({data,port:9645,env});m=app.main;const after=await until(async()=>{const s=await ask("update_state");return s.failed&&s},"notice",5000).catch(()=>({}));check("the old version says it was not updated",after.failed==="0.2.0",JSON.stringify(after));
}catch(e){check(e.message,false)}
await app.close().catch(()=>{});server.close();console.log(bad?bad+" failed":"ALL PASS");process.exit(bad?1:0);
