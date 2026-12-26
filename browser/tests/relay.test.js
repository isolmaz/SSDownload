"use strict";
const assert=require("node:assert/strict");
const {createHash}=require("node:crypto");
const fs=require("node:fs");
const path=require("node:path");
const test=require("node:test");
const vm=require("node:vm");
const {i18nApi,loadI18n}=require("./i18n-harness");
const context=vm.createContext({Uint8Array,Uint32Array,atob,btoa});
loadI18n(context);
vm.runInContext(fs.readFileSync(path.join(__dirname,"../chromium/relay-sha256.js"),"utf8"),context);
// relay-background.js runs in its own context after i18n.js, like the service worker's importScripts list.
// Time stands still there unless a test brings its own timers.
function runRelayBackground(globals){
  globals.browser.i18n||=i18nApi();
  const relayContext=vm.createContext({setTimeout(){return 1;},clearTimeout(){},...globals});
  loadI18n(relayContext);
  // The worker imports the code table before the relay, as service-worker.js does.
  vm.runInContext(fs.readFileSync(path.join(__dirname,"../chromium/codes.js"),"utf8"),relayContext);
  vm.runInContext(fs.readFileSync(path.join(__dirname,"../chromium/relay-background.js"),"utf8"),relayContext);
}
const Sha256=context.SSDownloadRelaySha256;
const expected=bytes=>createHash("sha256").update(bytes).digest("hex");

test("relay SHA256 survives checkpoint restoration across padding and block boundaries",()=>{
  const input=Buffer.alloc(65537);
  for(let index=0;index<input.length;index++)input[index]=(index*73+19)&255;
  for(const length of [0,55,56,63,64,65,65537]){
    const bytes=input.subarray(0,length);let hash=new Sha256(),offset=0;
    for(const size of [1,54,1,8,65000,473]){
      const end=Math.min(length,offset+size);hash.update(bytes.subarray(offset,end));offset=end;
      assert.equal(hash.digestHex(),expected(bytes.subarray(0,offset)));
      hash=new Sha256(JSON.parse(JSON.stringify(hash.exportState())));
    }
    assert.equal(hash.digestHex(),expected(bytes));
    assert.equal(Sha256.digestHex(bytes),expected(bytes));
  }
});

test("relay SHA256 refuses checkpoint tails inconsistent with acknowledged byte count",()=>{
  const state=new Sha256().update(new Uint8Array([1,2,3])).exportState();
  assert.throws(()=>new Sha256({...state,bytes:64}));
  assert.throws(()=>new Sha256({...state,bytes:-1}));
  assert.throws(()=>new Sha256({...state,bytes:Number.MAX_SAFE_INTEGER+1}));
  assert.throws(()=>new Sha256({...state,tail:"A".repeat(92)}));
});

for (const command of ["pause", "cancel"]) test(`relay ${command} remains retryable after native rejection`,async()=>{
  const jobId="12345678-1234-4234-8234-123456789abc";
  let listener,onNativeMessage,rejectNext=true,desktopStopped=false;
  const token="a".repeat(64),request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  const browser={runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},connectNative(){return {onMessage:{addListener:value=>{onNativeMessage=value;}},onDisconnect:{addListener(){}},disconnect(){},postMessage(message){
    queueMicrotask(()=>{
      const action=message.action;
      if(action.type==="capabilities"){onNativeMessage({ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}});return;}
      if(action.command.operation==="begin"){onNativeMessage({ok:true,result:{browser_transfer:{job_id:jobId,max_chunk_bytes:524288,streams:[],token,request,sender_generation:1}}});return;}
      if(rejectNext){rejectNext=false;onNativeMessage({ok:false,message:"Native operation rejected"});return;}
      desktopStopped=true;
      onNativeMessage({ok:true,result:{browser_transfer:{job_id:message.action.command.id,max_chunk_bytes:524288,streams:[]}}});
    });
  }};}},storage:{session:{async get(){return {browserRelayJobs:[]};},async set(){}}},tabs:{async get(){return {id:7,url:"https://site.example/watch"};},async sendMessage(){return {ok:true};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}}};
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask});
  const control=command=>new Promise(resolve=>listener({channel:"ssdownload-relay-control",command,jobId},{id:"owned",url:"chrome-extension://owned/popup.html"},resolve));
  const begun=await new Promise(resolve=>listener({channel:"ssdownload-relay-control",command:"start",jobId,tabId:7,frameId:0,documentId:"document",restart:false},{id:"owned",url:"chrome-extension://owned/popup.html"},resolve));
  assert.equal(begun.state,"running");
  const rejected=await control(command);
  assert.equal(typeof rejected.error,"string");
  assert.equal(rejected.state,undefined);
  assert.equal(desktopStopped,false);
  assert.equal((await control("status")).state,"running");
  assert.equal((await control(command)).state,command==="pause"?"paused":"cancelled");
  assert.equal(desktopStopped,true);
  assert.equal((await control("status")).state,command==="pause"?"paused":"inactive");
});

// An older desktop sends only the sentence, in its interface language; both wordings are the TRF-013 policy stop.
for(const [language,sentence] of [["Turkish","Tarayıcı aktarımı kuyruk kotası, zaman veya eşzamanlılık sınırında durduruldu."],["English","Browser transfer stopped at the queue quota, time, or concurrency limit"]]) test(`policy-stopped relay resumes automatically on the same source document (${language} desktop sentence)`,async()=>{
  const jobId="12345678-1234-4234-8234-123456789abc";
  const originalToken="a".repeat(64), resumedToken="c".repeat(64);
  const request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  let listener,onNativeMessage,resumeTimer,started,initialStart,beginCount=0;
  const startedPromise=new Promise(resolve=>{started=resolve;});
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},connectNative(){return {onMessage:{addListener:value=>{onNativeMessage=value;}},onDisconnect:{addListener(){}},disconnect(){},postMessage(message){
      queueMicrotask(()=>{
        const action=message.action;
        if(action.type==="capabilities"){onNativeMessage({ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}});return;}
        if(action.command.operation==="begin")beginCount++;
        onNativeMessage({ok:true,result:{browser_transfer:{job_id:jobId,max_chunk_bytes:524288,streams:[],token:beginCount===1?originalToken:resumedToken,request,sender_generation:beginCount}}});
      });
    }};}},
    storage:{session:{async get(){return {browserRelayJobs:[]};},async set(){}}},
    tabs:{async get(){return {id:7,url:"https://site.example/watch"};},async sendMessage(_tabId,message){if(message.command==="start"){if(!initialStart)initialStart=message;else started(message);}return {ok:true};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},
    webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}},
    alarms:{create(){},onAlarm:{addListener(){}}}
  };
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask,setTimeout(callback){resumeTimer=callback;return 1;}});
  const send=(message,sender)=>new Promise(resolve=>listener(message,sender,resolve));
  const begun=await send({channel:"ssdownload-relay-control",command:"start",jobId,tabId:7,frameId:0,documentId:"document",restart:false},{id:"owned",url:"chrome-extension://owned/popup.html"});
  assert.equal(begun.state,"running");
  const stopped=await send({channel:"ssdownload-relay-internal",command:"failed",jobId,token:originalToken,runToken:initialStart.runToken,documentId:"document",error:sentence},{id:"owned",tab:{id:7},frameId:0,documentId:"document"});
  assert.equal(stopped.automatic_resume,true);
  const paused=await send({channel:"ssdownload-relay-control",command:"status",jobId},{id:"owned",url:"chrome-extension://owned/popup.html"});
  assert.equal(paused.state,"paused");assert.equal(paused.automaticResume,true);
  resumeTimer();
  const startMessage=await startedPromise;
  assert.equal(startMessage.token,resumedToken);
  const running=await send({channel:"ssdownload-relay-control",command:"status",jobId},{id:"owned",url:"chrome-extension://owned/popup.html"});
  assert.equal(running.state,"running");assert.equal(running.automaticResume,false);
});

// A current desktop tags the refusal with SSD-TRF-014 and words the sentence in any of its
// languages; an older one sent the bare Turkish or English sentence.
for(const [language,refusal] of [["Turkish","Bu iş tarayıcı aktarımı için ayrılamaz."],["English","This job cannot be set aside for a browser transfer."],["Turkish job-gone","İş bulunamadı"],["English job-gone","Job not found"],["German coded","SSD-TRF-014 Dieser Auftrag kann nicht für eine Browserübertragung zurückgestellt werden."]]) test(`a desktop refusal in ${language} ends the automatic resumption of a paused relay`,async()=>{
  const jobId="12345678-1234-4234-8234-123456789abc";
  const token="a".repeat(64),request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  let listener,onNativeMessage,resumeTimer,beginCount=0,initialStart;
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},connectNative(){return {onMessage:{addListener:value=>{onNativeMessage=value;}},onDisconnect:{addListener(){}},disconnect(){},postMessage(message){
      queueMicrotask(()=>{
        const action=message.action;
        if(action.type==="capabilities"){onNativeMessage({ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}});return;}
        if(action.command.operation==="begin"&&++beginCount>1){onNativeMessage({ok:false,message:refusal});return;}
        onNativeMessage({ok:true,result:{browser_transfer:{job_id:jobId,max_chunk_bytes:524288,streams:[],token,request,sender_generation:1}}});
      });
    }};}},
    storage:{session:{async get(){return {browserRelayJobs:[]};},async set(){}}},
    tabs:{async get(){return {id:7,url:"https://site.example/watch"};},async sendMessage(_tabId,message){if(message.command==="start")initialStart=message;return {ok:true};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},
    webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}},
    alarms:{create(){},onAlarm:{addListener(){}}}
  };
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask,setTimeout(callback){resumeTimer=callback;return 1;}});
  const owner={id:"owned",url:"chrome-extension://owned/popup.html"};
  const send=(message,sender=owner)=>new Promise(resolve=>listener(message,sender,resolve));
  assert.equal((await send({channel:"ssdownload-relay-control",command:"start",jobId,tabId:7,frameId:0,documentId:"document",restart:false})).state,"running");
  const stopped=await send({channel:"ssdownload-relay-internal",command:"failed",jobId,token,runToken:initialStart.runToken,documentId:"document",error:"Tarayıcı aktarımı kuyruk kotası, zaman veya eşzamanlılık sınırında durduruldu."},{id:"owned",tab:{id:7},frameId:0,documentId:"document"});
  assert.equal(stopped.automatic_resume,true);
  resumeTimer();
  for(let round=0;round<20;round++)await new Promise(resolve=>setImmediate(resolve));
  assert.equal((await send({channel:"ssdownload-relay-control",command:"status",jobId})).state,"inactive","a job the desktop refuses for good is dropped, not retried every second");
});

test("native host disconnect pauses each relay through a replacement host",async()=>{
  const jobId="12345678-1234-4234-8234-123456789abc";
  const token="a".repeat(64), request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  let listener,firstPort,pauseCount=0,aborted=false,saved=[];
  const ports=[];
  function port(){
    const messages=[],disconnects=[];
    return {onMessage:{addListener(value){messages.push(value);}},onDisconnect:{addListener(value){disconnects.push(value);}},disconnect(){},close(){for(const value of disconnects)value();},postMessage(message){queueMicrotask(()=>{
      const action=message.action;
      const response=action.type==="capabilities"?{ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}}:action.command.operation==="begin"?{ok:true,result:{browser_transfer:{job_id:jobId,max_chunk_bytes:524288,streams:[],token,request,sender_generation:1}}}:{ok:true,result:{browser_transfer:{job_id:jobId,max_chunk_bytes:524288,streams:[]}}};
      if(action.command?.operation==="pause")pauseCount++;
      for(const value of messages)value(response);
    });}};
  }
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},connectNative(){const value=port();ports.push(value);return value;}},
    storage:{session:{async get(){return {browserRelayJobs:[]};},async set(value){saved=value.browserRelayJobs;}}},
    tabs:{async get(){return {id:7,url:"https://site.example/watch"};},async sendMessage(_tabId,message){if(message.command==="abort")aborted=true;return {ok:true};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},
    webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}}
  };
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask});
  const send=message=>new Promise(resolve=>listener(message,{id:"owned",url:"chrome-extension://owned/popup.html"},resolve));
  assert.equal((await send({channel:"ssdownload-relay-control",command:"start",tabId:7,frameId:0,documentId:"document",jobId,restart:false})).state,"running");
  firstPort=ports[0];firstPort.close();
  await new Promise(resolve=>setImmediate(resolve));
  const status=await send({channel:"ssdownload-relay-control",command:"status",jobId});
  assert.equal(status.state,"paused");assert.equal(status.automaticResume,false);
  assert.equal(pauseCount,1);assert.equal(aborted,true);assert.equal(saved[0].paused,true);
});

test("relay reports a refused extension identity instead of a missing registration",async()=>{
  let listener;
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},
      // Chrome's wording contains "specified native messaging host", the not-found phrase.
      connectNative(){throw new Error("Access to the specified native messaging host is forbidden.");}},
    storage:{session:{async get(){return {browserRelayJobs:[]};},async set(){}}},
    tabs:{async get(){return {id:7,url:"https://site.example/watch"};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},
    webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}}
  };
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask});
  const reply=await new Promise(resolve=>listener({channel:"ssdownload-relay-control",command:"start",jobId:"12345678-1234-4234-8234-123456789abc",tabId:7,frameId:0,documentId:"document",restart:false},{id:"owned",url:"chrome-extension://owned/popup.html"},resolve));
  assert.match(reply.error,/izin vermiyor/);
  assert.doesNotMatch(reply.error,/bulunamadı/);
});

test("the persistent native port is released once the last relay job is gone",async()=>{
  const jobId="12345678-1234-4234-8234-123456789abc";
  const token="a".repeat(64),request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  let listener,onNativeMessage,disconnects=0;
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}},connectNative(){return {onMessage:{addListener:value=>{onNativeMessage=value;}},onDisconnect:{addListener(){}},disconnect(){disconnects++;},postMessage(message){
      queueMicrotask(()=>{
        const action=message.action;
        if(action.type==="capabilities"){onNativeMessage({ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}});return;}
        const transfer={job_id:jobId,max_chunk_bytes:524288,streams:[]};
        if(action.command.operation==="begin")Object.assign(transfer,{token,request,sender_generation:1});
        onNativeMessage({ok:true,result:{browser_transfer:transfer}});
      });
    }};}},
    storage:{session:{async get(){return {browserRelayJobs:[]};},async set(){}}},
    tabs:{async get(){return {id:7,url:"https://site.example/watch"};},async sendMessage(){return {ok:true};},onRemoved:{addListener(){}},onUpdated:{addListener(){}}},
    webNavigation:{async getAllFrames(){return [{frameId:0,documentId:"document",url:"https://site.example/watch"}];}}
  };
  runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask});
  const owner={id:"owned",url:"chrome-extension://owned/popup.html"};
  const send=message=>new Promise(resolve=>listener(message,owner,resolve));
  assert.equal((await send({channel:"ssdownload-relay-control",command:"start",jobId,tabId:7,frameId:0,documentId:"document",restart:false})).state,"running");
  assert.equal(disconnects,0,"a running relay keeps its port");
  assert.equal((await send({channel:"ssdownload-relay-control",command:"cancel",jobId})).state,"cancelled");
  assert.equal(disconnects,1,"no job is left, so the port, the worker keep-alive and the host process go");
});

// A browser with one authorized relay job for the document "document" in tab 7. `frames` is what the tab
// shows now, and only a document in it answers; `answers` says which native messages the host replies to at once
// (`answerHeld` replies to the others) and `refuses` which ones the desktop refuses. While `full` is set
// the session storage takes nothing.
function relayBrowser({answers=()=>true,refuses=()=>false}={}) {
  const jobId="12345678-1234-4234-8234-123456789abc",token="a".repeat(64),started=[],operations=[],timers=new Map();
  const request={url:"https://media.example/file.bin",source_identity:{frame_id:0,document_id:"document",page_url:"https://site.example/watch"}};
  const listeners={message:[],updated:[],removed:[],committed:[]};
  const listen=name=>({addListener(listener){listeners[name].push(listener);}});
  const frames=[{frameId:0,documentId:"document",url:"https://site.example/watch"}];
  const relay={jobId,token,started,operations,frames,connections:0,disconnections:0};
  const held=[];
  let hostGone,saved="[]";
  const reply=action=>{
    if(action.type==="capabilities")return {ok:true,result:{capabilities:{source_refresh_jobs:[{id:jobId}]}}};
    if(refuses(action))return {ok:false,message:"There is no active browser transfer for this job."};
    const transfer={job_id:jobId,max_chunk_bytes:524288,streams:[]};
    if(action.command.operation==="begin")Object.assign(transfer,{token,request,sender_generation:1});
    return {ok:true,result:{browser_transfer:transfer}};
  };
  const browser={
    runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:listen("message"),connectNative(){
      let onMessage;
      relay.connections+=1;
      return {onMessage:{addListener(listener){onMessage=listener;}},onDisconnect:{addListener(listener){hostGone=listener;}},disconnect(){relay.disconnections+=1;},postMessage({action}){
        operations.push(action.command?.operation||action.type);
        if(answers(action))queueMicrotask(()=>onMessage(reply(action)));
        else held.push(()=>onMessage(reply(action)));
      }};
    }},
    storage:{session:{async get(){return {browserRelayJobs:JSON.parse(saved)};},async set(value){
      if(relay.full)throw new Error("Session storage quota bytes exceeded. Values were not stored.");
      saved=JSON.stringify(value.browserRelayJobs);
    }}},
    tabs:{async get(){return {id:7,url:frames[0].url};},onRemoved:listen("removed"),onUpdated:listen("updated"),async sendMessage(_tabId,message,options){
      if(!frames.some(frame=>frame.frameId===options.frameId&&frame.documentId===options.documentId))throw new Error("Could not establish connection. Receiving end does not exist.");
      if(message.command==="start")started.push(message);
      return {ok:true};
    }},
    webNavigation:{onCommitted:listen("committed"),async getAllFrames(){return frames.map(frame=>({...frame}));}},
    alarms:{create(){},onAlarm:{addListener(){}}}
  };
  let nextTimer=0;
  const startWorker=()=>runRelayBackground({browser,URL,TextEncoder,crypto:require("node:crypto").webcrypto,queueMicrotask,
    setTimeout(callback,delay){timers.set(++nextTimer,{callback,delay});return nextTimer;},clearTimeout(id){timers.delete(id);}});
  startWorker();
  const settle=async()=>{for(let round=0;round<10;round++)await new Promise(resolve=>setImmediate(resolve));};
  const send=(message,sender)=>new Promise(resolve=>listeners.message[0](message,sender,resolve));
  const content=(command,fields={})=>send({channel:"ssdownload-relay-internal",command,jobId,token,runToken:started.at(-1).runToken,documentId:"document",...fields},{id:"owned",tab:{id:7},frameId:0,documentId:"document"});
  return Object.assign(relay,{settle,content,
    async answerHeld(){for(const answer of held.splice(0))answer();await settle();},
    async loseHost(){hostGone();await settle();},
    // The browser ends the worker, its host included, and an event starts a new one on the same page and storage.
    async restartWorker(){for(const list of Object.values(listeners))list.length=0;timers.clear();held.length=0;startWorker();await settle();},
    async closeTab(){frames.length=0;for(const listener of listeners.removed)listener(7);await settle();},
    control:command=>send({channel:"ssdownload-relay-control",command,jobId,...(command==="start"?{tabId:7,frameId:0,documentId:"document",restart:false}:{})},{id:"owned",url:"chrome-extension://owned/popup.html"}),
    // The page's transfer stopped at a limit of the desktop, which ends by itself.
    stoppedByPolicy:()=>content("failed",{error:"SSD-TRF-013 stopped"}),
    async updated(change){for(const listener of listeners.updated)listener(7,change);await settle();},
    async committed(details){for(const listener of listeners.committed)listener({tabId:7,...details});await settle();},
    // Lets every pending timer expire once.
    async expire(){for(const [id,timer] of [...timers]){timers.delete(id);timer.callback();}await settle();}});
}

test("a relay goes on while its document stays and stops when the tab shows another one",async()=>{
  const relay=relayBrowser();
  assert.equal((await relay.control("start")).state,"running");
  // pushState, a hash link and an embedded frame's navigation, as Chrome reports them.
  await relay.updated({status:"loading"});
  await relay.updated({url:"https://site.example/watch#part"});
  relay.frames.push({frameId:4,documentId:"embedded",url:"https://ads.example/"});
  await relay.committed({frameId:4,documentId:"embedded"});
  assert.equal((await relay.control("status")).state,"running");

  relay.frames.splice(0,2,{frameId:0,documentId:"next",url:"https://site.example/next"});
  await relay.updated({status:"loading"});
  await relay.committed({frameId:0,documentId:"next"});
  assert.equal((await relay.control("status")).state,"inactive");
  assert.equal(relay.operations.at(-1),"pause","the desktop's permit ends with the document");
});

test("a relay that waits to resume by itself still does after a hash link",async()=>{
  const relay=relayBrowser();
  await relay.control("start");
  assert.equal((await relay.stoppedByPolicy()).automatic_resume,true);
  await relay.updated({status:"loading"});
  await relay.updated({url:"https://site.example/watch#part"});
  const status=await relay.control("status");
  assert.equal(status.state,"paused");assert.equal(status.automaticResume,true);
  await relay.expire();
  assert.equal((await relay.control("status")).state,"running");
});

for(const [moment,meet] of [
  ["resumes by itself",async relay=>{await relay.stoppedByPolicy();relay.full=true;await relay.expire();}],
  ["asks for its next request",async relay=>{
    relay.full=true;
    const {error}=await relay.content("begin_request",{requestId:"relay-12345678-1234-4234-8234-123456789abc"});
    assert.match(error,/quota/);
    // The page's worker reports every failure once its requests have ended.
    await relay.content("failed",{error});
  }],
  ["is found by a new worker",async relay=>{relay.full=true;await relay.restartWorker();}]
]) test(`a relay whose session cannot be saved when it ${moment} is paused and can start again`,async()=>{
  const relay=relayBrowser();
  await relay.control("start");
  await meet(relay);
  const status=await relay.control("status");
  assert.equal(status.state,"paused");assert.ok(status.reason);
  assert.equal(relay.operations.at(-1),"pause","the desktop hears of it");
  assert.equal(relay.started.length,1,"the page sends nothing");
  relay.full=false;
  assert.equal((await relay.control("start")).state,"running");
  assert.equal(relay.started.length,2);
});

test("a relay the user paused holds no native host",async()=>{
  const relay=relayBrowser();
  await relay.control("start");
  assert.equal((await relay.control("pause")).state,"paused");
  assert.equal(relay.disconnections,relay.connections,"nothing is running, so the port and its host process go");
});

test("a native host that never answers fails the command instead of blocking every later one",async()=>{
  let silent=true;
  const relay=relayBrowser({answers:()=>!silent});
  let reply;
  relay.control("start").then(value=>{reply=value;});
  await relay.settle();
  await relay.expire();
  assert.equal(typeof reply?.error,"string","the start is refused once the reply is overdue");
  silent=false;
  assert.equal((await relay.control("start")).state,"running","a new host serves the next command");
});

// The desktop hashes a sealed stream, and a finish merges and verifies the file: both take as long as the file needs.
const LONG_WORK={seal_stream:["seal",{streamId:1,sha256:"b".repeat(64)}],finish:["finish",{}]};
for(const [operation,message] of Object.entries(LONG_WORK)) test(`a ${operation} the desktop still works on is waited for`,async()=>{
  const relay=relayBrowser({answers:action=>action.command?.operation!==operation});
  await relay.control("start");
  let reply;
  relay.content(...message).then(value=>{reply=value;});
  await relay.settle();
  await relay.expire();
  assert.equal(reply,undefined,"no reply limit ends it");
  assert.equal(relay.disconnections,0,"its host stays");
  await relay.answerHeld();
  assert.equal(reply?.job_id,relay.jobId);
  assert.equal((await relay.control("status")).state,operation==="finish"?"inactive":"running");
});

for(const [operation,message] of Object.entries(LONG_WORK)) test(`a host that is gone during a ${operation} pauses the job, which can start again`,async()=>{
  // The desktop ends the transfer of a host that is gone by itself: a pause finds none.
  const relay=relayBrowser({answers:action=>action.command?.operation!==operation,refuses:action=>action.command?.operation==="pause"});
  await relay.control("start");
  let reply;
  relay.content(...message).then(value=>{reply=value;});
  await relay.settle();
  await relay.loseHost();
  assert.equal(typeof reply?.error,"string","the page hears that its command failed");
  const status=await relay.control("status");
  assert.equal(status.state,"paused");assert.ok(status.reason);
  assert.equal((await relay.control("start")).state,"running");
});

for(const [operation,message] of Object.entries(LONG_WORK)) test(`a ${operation} the desktop refuses leaves the job ready to start again`,async()=>{
  // With its refusal the desktop ends the transfer.
  let ended=false;
  const relay=relayBrowser({refuses:action=>{
    if(action.command.operation==="begin")ended=false;
    if(action.command.operation===operation)ended=true;
    return ended;
  }});
  await relay.control("start");
  const {error}=await relay.content(...message);
  assert.match(error,/no active browser transfer/);
  // The page's worker reports every failure once its requests have ended.
  await relay.content("failed",{error});
  const status=await relay.control("status");
  assert.equal(status.state,"paused");
  assert.match(status.reason,/no active browser transfer/);
  assert.equal((await relay.control("start")).state,"running");
});

// A running job whose worker stops in the middle of `operation`. The desktop ends the transfer of the host that
// went with it, and refuses every command for it until the next begin.
async function stoppedDuring(operation) {
  let ended=false;
  const relay=relayBrowser({answers:action=>action.command?.operation!==operation,refuses:action=>{
    if(action.command.operation==="begin")ended=false;
    return ended;
  }});
  await relay.control("start");
  relay.content(...LONG_WORK[operation]);
  await relay.settle();
  ended=true;
  return relay;
}

for(const operation of Object.keys(LONG_WORK)) test(`a worker that stops during a ${operation} leaves the job ready to start again`,async()=>{
  const relay=await stoppedDuring(operation);
  await relay.restartWorker();
  const status=await relay.control("status");
  assert.equal(status.state,"paused");assert.ok(status.reason);
  assert.equal((await relay.control("pause")).state,"paused");
  assert.equal((await relay.control("start")).state,"running");
});

test("a job whose worker stopped can be cancelled",async()=>{
  const relay=await stoppedDuring("finish");
  await relay.restartWorker();
  assert.equal((await relay.control("cancel")).state,"cancelled");
  assert.equal((await relay.control("status")).state,"inactive");
});

test("a job whose worker stopped does not outlive its page",async()=>{
  const closed=await stoppedDuring("finish");
  closed.frames.length=0;
  await closed.restartWorker();
  await closed.closeTab();
  assert.notEqual((await closed.control("status")).state,"running");

  const left=await stoppedDuring("finish");
  left.frames.splice(0,1,{frameId:0,documentId:"next",url:"https://site.example/next"});
  await left.restartWorker();
  await left.committed({frameId:0,documentId:"next"});
  assert.equal((await left.control("status")).state,"inactive");
});

test("relay controls accept own extension tabs but reject web content and other extensions",async()=>{
  let listener;
  const browser={runtime:{id:"owned",getURL:value=>`chrome-extension://owned/${value}`,onMessage:{addListener:value=>{listener=value;}}},storage:{session:{async get(){return {browserRelayJobs:[]};}}},tabs:{onRemoved:{addListener(){}},onUpdated:{addListener(){}}}};
  runRelayBackground({browser,URL,TextEncoder});
  const status=sender=>new Promise(resolve=>listener({channel:"ssdownload-relay-control",command:"status",jobId:"none"},sender,resolve));
  const permitted=await status({id:"owned",url:"chrome-extension://owned/popup.html",tab:{id:7}});
  assert.equal(permitted.state,"inactive");
  for(const sender of [{id:"owned",url:"https://site.example/",tab:{id:7}},{id:"other",url:"chrome-extension://other/popup.html"},{id:"owned"}]){
    const denied=await status(sender);assert.equal(denied.state,undefined);assert.equal(typeof denied.error,"string");
  }
});
