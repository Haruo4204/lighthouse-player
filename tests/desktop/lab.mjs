import {execFile as exf} from "node:child_process";
import fs from "node:fs"; import path from "node:path"; import {spawn,execFile} from "node:child_process";
export const delay=(ms)=>new Promise(r=>setTimeout(r,ms));
export class CDP{constructor(e){this.s=new WebSocket(e);this.n=0;this.w=new Map();this.log=[];this.on={};this.s.addEventListener("message",({data})=>{const m=JSON.parse(data);if(m.id&&this.w.has(m.id)){const[r,j]=this.w.get(m.id);this.w.delete(m.id);m.error?j(new Error(JSON.stringify(m.error))):r(m.result);}else if(m.method){if(m.method==="Runtime.consoleAPICalled"&&["error","warning"].includes(m.params.type))this.log.push(m.params.type+": "+m.params.args.map(a=>a.value??a.description).join(" "));if(m.method==="Runtime.exceptionThrown")this.log.push("EXC "+(m.params.exceptionDetails.exception?.description??m.params.exceptionDetails.text));if(m.method==="Log.entryAdded"&&m.params.entry.level==="error")this.log.push("LOG "+m.params.entry.text+" "+(m.params.entry.url??""));this.on[m.method]?.(m.params);}})}
 async open(){if(this.s.readyState!==1)await new Promise((r,j)=>{this.s.addEventListener("open",r,{once:true});this.s.addEventListener("error",j,{once:true})})}
 async send(method,params={},t=60000){await this.open();const id=++this.n;return new Promise((r,j)=>{const k=setTimeout(()=>{this.w.delete(id);j(new Error("timeout "+method))},t);this.w.set(id,[v=>{clearTimeout(k);r(v)},e=>{clearTimeout(k);j(e)}]);this.s.send(JSON.stringify({id,method,params}))})}
 async eval(x){const r=await this.send("Runtime.evaluate",{expression:x,awaitPromise:true,returnByValue:true,userGesture:true});if(r.exceptionDetails)throw new Error(r.exceptionDetails.exception?.value??r.exceptionDetails.exception?.description??r.exceptionDetails.text);return r.result.value}
 invoke(c,a={}){return this.eval(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(c)},${JSON.stringify(a)})`)}
 async shot(f,q){const r=await this.send("Page.captureScreenshot",{format:q?"jpeg":"png",quality:q});fs.writeFileSync(f,Buffer.from(r.data,"base64"))}
 mouse(type,x,y,o={}){return this.send("Input.dispatchMouseEvent",{type,x,y,...o})}
 async click(x,y){await this.mouse("mouseMoved",x,y);await this.mouse("mousePressed",x,y,{button:"left",clickCount:1});await this.mouse("mouseReleased",x,y,{button:"left",clickCount:1})}
 async key(key,code=key,vk=0){await this.send("Input.dispatchKeyEvent",{type:"keyDown",key,code,windowsVirtualKeyCode:vk});await this.send("Input.dispatchKeyEvent",{type:"keyUp",key,code,windowsVirtualKeyCode:vk})}
 async rect(sel){return this.eval(`(()=>{const e=${sel};if(!e)return null;const r=e.getBoundingClientRect();return{x:r.x+r.width/2,y:r.y+r.height/2,l:r.left,t:r.top,w:r.width,h:r.height}})()`)}}
export async function until(fn,label,timeout=16000,step=100){const s=Date.now();let e;while(Date.now()-s<timeout){try{const v=await fn();if(v)return v}catch(x){e=x}await delay(step)}throw new Error("Timed out: "+label+(e?": "+e.message:""))}
export const here=path.dirname(new URL(import.meta.url).pathname.replace(/^\//,""));
export const root=path.resolve(here,"../..");export const work=path.join(root,"target/desktop-tests");
export async function launch({exe=process.env.LIGHTHOUSE_EXE??path.join(root,"target/debug/lighthouse.exe"),data,port=9571,env={},labels=["main"]}){
 const dir=path.join(work,data);fs.mkdirSync(dir,{recursive:true});
 const t0=performance.now();const proc=spawn(exe,[],{cwd:root,stdio:["ignore","ignore",fs.openSync(path.join(dir,"stderr.txt"),"w")],env:{...process.env,CHEZ_HARUO_CINEMA_DATA_DIR:path.join(dir,"data"),CHEZ_HARUO_CINEMA_SAMPLE:"0",WEBVIEW2_USER_DATA_FOLDER:path.join(dir,"webview"),WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS:`--remote-debugging-port=${port}`,...env}});
 const away=()=>{try{exf("python",[path.join(here,"other_screen.py"),String(proc.pid)],()=>{})}catch{}};for(const t of [80,200,350,600,1000,1800])setTimeout(away,t);
 const app={proc,t0,dir};process.on("exit",()=>{try{proc.kill()}catch{}});
 for(const label of labels)app[label]=await until(async()=>{const l=(await(await fetch(`http://127.0.0.1:${port}/json/list`)).json()).filter(p=>p.type==="page");for(const p of l){const c=new CDP(p.webSocketDebuggerUrl);const n=await c.eval("window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label");if(n===label)return c;c.s.close()}},"window "+label,20000,40);
 for(const l of labels){await app[l].send("Runtime.enable");await app[l].send("Log.enable")}
 app.close=async()=>{for(const l of labels)app[l].s.close();const x=new Promise(r=>proc.once("exit",r));proc.kill();await x};
 if(app.main)await app.main.invoke("settings_change",{change:{name:"volume",value:0}}).catch(()=>{});
 return app}
