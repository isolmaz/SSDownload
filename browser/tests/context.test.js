"use strict";

const assert = require("node:assert/strict");
const { webcrypto } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { i18nApi, loadI18n, tabsQuery } = require("./i18n-harness");
const { openBrowser } = require("./worker-harness");

const extensionDir = path.resolve(__dirname, "..", "chromium");
const source = name => fs.readFileSync(path.join(extensionDir, name), "utf8");

function event() {
  const listeners=[];
  return {listeners,addListener(listener){listeners.push(listener);}};
}

function capabilities(modes={video:true,file:true,audio:true}) {
  return {ok:true,result:{capabilities:{protocol:2,capability_version:3,usage_modes:modes,onboarding_version:1,settings_revision:4}}};
}

function backgroundHarness({session={},local={},native=async request=>request.action?.type==="capabilities"?capabilities():{ok:true,message:"ok"},permissions={async contains(){return true;},async request(){return {granted:true};}},cookies,webNavigation}={}) {
  const events={before:event(),redirect:event(),headers:event(),message:event(),removed:event(),updated:event(),installed:event(),startup:event(),menu:event(),activated:event()};
  const storage={session:{...session},local:{...local}}, menus=[];
  const nativeRequests=[];
  const browser={
    i18n:i18nApi(),
    storage:{local:{async get(defaults){return {...defaults,...storage.local};},async set(value){Object.assign(storage.local,value);}},
      session:{async get(keys){return Object.fromEntries(keys.map(key=>[key,storage.session[key]]));},async set(value){Object.assign(storage.session,value);}}},
    webRequest:{onBeforeSendHeaders:events.before,onBeforeRedirect:events.redirect,onHeadersReceived:events.headers},
    permissions,
    cookies:cookies||{async getAllCookieStores(){return [{id:"chrome-main",tabIds:[7]},{id:"chrome-other",tabIds:[8]}];},async getPartitionKey(){return {partitionKey:{topLevelSite:"https://site.example"}};},async getAll(){return [];}},
    tabs:{onRemoved:events.removed,onUpdated:events.updated,onActivated:events.activated,async sendMessage(){},query:tabsQuery([{id:7,url:"https://site.example/watch",active:true,incognito:false}]),async get(id){return {id,url:"https://site.example/watch",cookieStoreId:"chrome-main"};}},
    runtime:{id:"fixture",lastError:null,onInstalled:events.installed,onStartup:events.startup,onMessage:events.message,
      async sendNativeMessage(_host,request){nativeRequests.push(request);return native(request);},getURL(value){return `moz-extension://fixture/${value}`;}},
    action:{async setBadgeText(){},async setBadgeBackgroundColor(){},async setTitle(){}},
    contextMenus:{onClicked:events.menu,async removeAll(){menus.length=0;},create(entry){menus.push(entry);}},
    windows:{async create(){}},
    ...(webNavigation?{webNavigation}:{}),
  };
  const context=vm.createContext({browser,URL,crypto:webcrypto,TextEncoder,Uint8Array,Promise,Map,Set,Array,Object,Number,String,RegExp,JSON,Error,Date,
    queueMicrotask,setTimeout(callback){queueMicrotask(callback);return 1;},clearTimeout(){}});
  loadI18n(context);
  vm.runInContext(source("background.js"),context,{filename:"background.js"});
  // `publicState` looks at the worker's discovery records, also at those it only explains to the user.
  // What can be downloaded has to be offered by the lists of the popup and the menu.
  vm.runInContext(`function publicState(tabId) {
  const values = mediaByTab.get(tabId);
  const items=values?Array.from(values.values()).reverse().filter(item=>!relatedRole(tabId,item.frameId,item.url)).map(item=>publicSource(tabId,item)):[];
  const allVideos=videoRecords(tabId).map(item=>publicSource(tabId,item));
  const unlisted=allVideos.filter(item=>item.downloadable && item.selectable!==true);
  if(unlisted.length) throw new Error("downloadable but offered nowhere: "+unlisted.map(item=>item.videoId));
  return {
    detectionEnabled,
    items,
    videos:allVideos.filter(item=>!item.suspectedAd && !item.ambiguous && !item.preview),
    candidates:allVideos.filter(item=>item.suspectedAd || item.ambiguous || item.preview),
    observationCapabilities:[...frames.values()].filter(frame=>frame.tabId===tabId && frame.observationCapabilities).map(frame=>({frameId:frame.frameId,documentId:frame.documentId,...frame.observationCapabilities})),
    capabilities:capabilityState
  };
}`, context, { filename: "harness.js" });
  async function send(message,sender={id:"fixture",url:"moz-extension://fixture/popup.html"}) {
    const listener=events.message.listeners.at(-1);
    return new Promise(resolve=>listener(message,sender,resolve));
  }
  async function content(message,{tabId=7,frameId=0,documentId="doc",url="https://site.example/watch",title="Film"}={}) {
    const result=await send(message,{id:"fixture",tab:{id:tabId,title},frameId,documentId,url});
    await new Promise(resolve=>setImmediate(resolve));
    return result;
  }
  // Discovery state comes from the worker global; the popup that exposed it is gone.
  const state=async tabId=>JSON.parse(await vm.runInContext(`(async () => { await sessionReady; return JSON.stringify(publicState(${Number(tabId)})); })()`,context));
  async function menu(menuItemId,info={}){const tab=info.tab||{id:7,url:"https://site.example/watch"};events.menu.listeners[0]({menuItemId,pageUrl:tab.url,...info.info},tab);for(let round=0;round<24;round+=1){await Promise.resolve();await new Promise(resolve=>setImmediate(resolve));}}
  async function waitFor(predicate,timeoutMs=500){const deadline=Date.now()+timeoutMs;while(Date.now()<deadline){if(predicate())return true;await new Promise(resolve=>setImmediate(resolve));}return predicate();}
  return {events,storage,menus,context,content,state,menu,waitFor,nativeRequests};
}

function playerMessage(players,sources=[]) {
  return {channel:"ssdownload-content",event:"scan",documentId:"ignored-page-command",pageUrl:"https://site.example/watch",pageTitle:"Film",players,sources};
}

test("same-document navigation hands off the current video instead of the sender's initial page",async()=>{
  const h=backgroundHarness();
  const initial="https://site.example/library";
  const players=[{id:"player",urls:["blob:https://site.example/reused-player"],active:true}];
  const message={...playerMessage(players),event:"download-video",mediaKind:"video",playerId:"player"};
  const first="https://site.example/watch?v=first",second="https://site.example/watch?v=second";
  await h.content({...message,pageUrl:first},{url:initial,documentId:"same-document"});
  await h.content({...message,pageUrl:second},{url:initial,documentId:"same-document"});
  const handoffs=h.nativeRequests.filter(request=>request.action?.type==="browser_media").map(request=>request.action);
  assert.deepEqual(handoffs.map(action=>action.request.url),[first,second],"the desktop must analyze each selected video, never the library or previous video");
  assert.deepEqual(handoffs.map(action=>action.request.page_url),[first,second]);
  assert.notEqual(handoffs[0].launch_id,handoffs[1].launch_id,"changing the video must not reuse the previous native analysis");
  assert.ok(handoffs.every(action=>action.request.referer===null),"navigation must not fabricate an HTTP Referer");
});

test("a claimed page address cannot move a player handoff outside the sender origin",async()=>{
  const h=backgroundHarness();
  const trusted="https://site.example/watch";
  await h.content({...playerMessage([{id:"player",urls:["blob:https://site.example/player"],active:true}]),
    event:"download-video",mediaKind:"video",playerId:"player",pageUrl:"https://other.example/watch"},{url:trusted});
  const handoff=h.nativeRequests.find(request=>request.action?.type==="browser_media");
  assert.equal(handoff.action.request.url,trusted);
  assert.equal(handoff.action.request.page_url,trusted);
});

function before(headers,url,requestId,extra={}) {
  return {tabId:7,frameId:0,documentId:"doc",documentUrl:"https://site.example/watch",type:"xmlhttprequest",url,requestId,
    requestHeaders:headers.map(([name,value])=>({name,value})),...extra};
}

function response(url,requestId,statusCode=200,type="application/octet-stream") {
  return {tabId:7,frameId:0,documentId:"doc",documentUrl:"https://site.example/watch",type:"xmlhttprequest",url,requestId,statusCode,
    responseHeaders:[{name:"Content-Type",value:type}]};
}

// The site of a fixture address: its last two labels, as the public suffix list gives for *.example.
const fixtureSite=value=>{const url=new URL(value);return `${url.protocol}//${url.hostname.split(".").slice(-2).join(".")}`;};

// Without `frames` the tab holds only its top document and lists no frame tree.
function consentHarness({cookieList=[],partition={topLevelSite:"https://site.example"},scopes=[{site:"https://site.example",storeId:"chrome-main"}],cookieCalls=[],frames}={}) {
  const cookies={
    async getAllCookieStores(){return [{id:"chrome-main",tabIds:[7]},{id:"chrome-other",tabIds:[8]}];},
    async getAll(details){
      cookieCalls.push(details);
      // Firefox refuses a key without a cross-site ancestor for a URL cross-site to its top site.
      if(details.partitionKey?.hasCrossSiteAncestor===false&&fixtureSite(details.url)!==fixtureSite(details.partitionKey.topLevelSite))
        throw new Error("Invalid value for 'partitionKey' attribute");
      return cookieList;
    },
  };
  if(partition!==false)cookies.getPartitionKey=async()=>({partitionKey:partition});
  const tree=frames||[{frameId:0,parentFrameId:-1,url:"https://site.example/watch"}];
  const webNavigation={async getFrame({frameId}){return tree.find(frame=>frame.frameId===frameId)||null;},...(frames?{async getAllFrames(){return frames;}}:{})};
  return backgroundHarness({local:{sessionScopes:scopes},cookies,cookieCalls,webNavigation});
}
const siteCheck=call=>call.partitionKey?.hasCrossSiteAncestor===false;

test("session cookies stay inside the consented store and matching targets",async()=>{
  const cookieCalls=[];
  const h=consentHarness({cookieCalls,cookieList:[
    {name:"media",value:"fixture",domain:"media.example",path:"/video",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"redirect",value:"fixture",domain:"redirect.example",path:"/gate",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"audio",value:"fixture",domain:"audio.example",path:"/tracks/tr",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"fragment",value:"fixture",domain:"segments.example",path:"/movie/",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"wrong-store",value:"fixture",domain:"media.example",path:"/video",secure:true,hostOnly:true,storeId:"chrome-other",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"wrong-path",value:"fixture",domain:"media.example",path:"/private",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"wrong-host",value:"fixture",domain:"other.example",path:"/",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}},
    {name:"wrong-partition",value:"fixture",domain:"media.example",path:"/video",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://other.example"}}
  ]});
  const session=JSON.parse(await vm.runInContext(`(async()=>JSON.stringify(await sessionMetadata(7, {
    url:"https://media.example/video/master.m3u8", pageUrl:"https://site.example/watch", frameId:0,
    requestContext:{url:"https://media.example/video/master.m3u8",headerObservation:"observed",redirects:[{url:"https://redirect.example/gate/start"},{url:"http://insecure.example/open"}]},
    requestChain:[{url:"https://audio.example/tracks/tr/playlist.m3u8",role:"audio"},{url:"https://segments.example/movie/segment-001.m4s",role:"segment"}]
  })))()`,h.context));
  assert.deepEqual(session.session_cookies.map(cookie=>cookie.name).sort(),["audio","fragment","media","redirect"]);
  assert.ok(session.session_cookies.every(cookie=>cookie.store_id==="chrome-main"&&cookie.partition_key==="https://site.example"));
  assert.ok(cookieCalls.some(call=>call.url==="https://redirect.example/gate/start"&&call.storeId==="chrome-main"));
  assert.ok(cookieCalls.every(call=>call.partitionKey===undefined||call.partitionKey.topLevelSite==="https://site.example"));
});

test("consent recorded for another cookie store is refused explicitly",async()=>{
  const cookieCalls=[];
  const h=consentHarness({cookieCalls,scopes:[{site:"https://site.example",storeId:"chrome-other"}],cookieList:[
    {name:"media",value:"fixture",domain:"media.example",path:"/video",secure:true,hostOnly:true,storeId:"chrome-main",partitionKey:{topLevelSite:"https://site.example"}}
  ]});
  await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/watch\",frameId:0})",h.context),/çerez deposu için verilmiş değil/i);
  assert.deepEqual(cookieCalls,[],"a granted site must fail loudly before any cookie is read");
});

test("a failing permission query is surfaced instead of silently dropping a recorded consent",async()=>{
  const h=backgroundHarness({local:{sessionScopes:[{site:"https://site.example",storeId:"chrome-main"}]},
    permissions:{async contains(){throw new Error("permission store unavailable");}}});
  await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/watch\",frameId:0})",h.context),
    error=>error.code==="SSD-EXT-001");
});

test("a site without consent never reaches the cookie API and never gets an invented Referer",async()=>{
  const cookieCalls=[];
  const h=consentHarness({cookieCalls,scopes:[]});
  const session=JSON.parse(await vm.runInContext("(async()=>JSON.stringify(await sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/watch\",frameId:0,requestContext:{url:\"https://media.example/video/master.m3u8\",headerObservation:\"unavailable\"}})))()",h.context));
  assert.equal(session.session_cookies,undefined);
  assert.equal(session.referer,null,"an unobserved Referer is not invented from the page address");
  assert.deepEqual(cookieCalls,[],"consent is checked before any cookie store is resolved");
});

test("unsupported Chrome partition contexts never look like an empty cookie export",async()=>{
  for(const partition of [false,{topLevelSite:"https://site.example/path"},{hasCrossSiteAncestor:true},{topLevelSite:"file:///",hasCrossSiteAncestor:true}]) {
    const cookieCalls=[];
    const h=consentHarness({partition,cookieCalls});
    await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/watch\",frameId:0})",h.context),/bölümlenmiş oturum kapsamı|güvenle aktarılamıyor/i);
    assert.deepEqual(cookieCalls,[],"an unsupported partition must not look like an empty cookie export");
  }
});

test("Firefox without getPartitionKey exports the cookies its top site's partition sends",async()=>{
  const cookieCalls=[];
  const cookie=(name,domain,partitionKey)=>({name,value:"fixture",domain,path:"/",secure:true,hostOnly:true,storeId:"chrome-main",...(partitionKey?{partitionKey}:{})});
  const h=consentHarness({cookieCalls,partition:false,
    scopes:[{site:"https://www.site.example",storeId:"chrome-main"}],
    frames:[{frameId:0,parentFrameId:-1,url:"https://www.site.example/watch"},{frameId:4,parentFrameId:0,url:"https://www.site.example/embed"}],
    cookieList:[cookie("sid","media.example"),cookie("site-session","static.site.example"),
      cookie("third-party","media.example",{topLevelSite:"https://site.example",hasCrossSiteAncestor:true}),
      cookie("first-party","static.site.example",{topLevelSite:"https://site.example",hasCrossSiteAncestor:false}),
      cookie("embedded","static.site.example",{topLevelSite:"https://site.example",hasCrossSiteAncestor:true}),
      cookie("other-site","media.example",{topLevelSite:"https://other.example",hasCrossSiteAncestor:true}),
      cookie("lookalike","media.example",{topLevelSite:"https://ite.example",hasCrossSiteAncestor:true})]});
  const session=JSON.parse(await vm.runInContext(`(async()=>JSON.stringify(await sessionMetadata(7,{url:"https://media.example/video/master.m3u8",pageUrl:"https://www.site.example/embed",frameId:4,
    requestChain:[{url:"https://static.site.example/segment-001.m4s",role:"segment"}]})))()`,h.context));
  assert.deepEqual(session.session_cookies.map(value=>[value.name,value.partition_key]).sort(),
    [["first-party","https://site.example"],["site-session",null],["third-party","https://site.example"]],
    "Total Cookie Protection keeps media.example's own session out of a request made under www.site.example");
  assert.ok(!cookieCalls.some(call=>call.url.startsWith("https://media.example/")&&call.partitionKey===undefined),
    "the unpartitioned cookies of a cross-site target are never read");
  const partitioned=cookieCalls.filter(call=>call.partitionKey!==undefined&&!siteCheck(call));
  assert.ok(partitioned.length>0);
  assert.ok(partitioned.every(call=>JSON.stringify(call.partitionKey)===JSON.stringify({topLevelSite:"https://www.site.example"})),
    "Firefox rejects hasCrossSiteAncestor:false for a cross-site URL, so the query names only the top site");
});

test("Firefox reads no cookie for a frame with a cross-site ancestor and refuses a tab without a top document",async()=>{
  for(const frames of [
    [{frameId:0,parentFrameId:-1,url:"https://site.example/watch"},{frameId:4,parentFrameId:0,url:"https://player.example/embed"},{frameId:9,parentFrameId:4,url:"https://site.example/inner"}],
    [{frameId:0,parentFrameId:-1,url:"https://site.example/watch"},{frameId:4,parentFrameId:0,url:"data:text/html,player"},{frameId:9,parentFrameId:4,url:"https://site.example/inner"}],
    [{frameId:4,parentFrameId:0,url:"https://site.example/inner"}],
  ]) {
    const cookieCalls=[];
    const h=consentHarness({cookieCalls,partition:false,frames});
    const session=vm.runInContext("sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/inner\",frameId:"+frames.at(-1).frameId+"})",h.context);
    if(frames[0].frameId===0) assert.deepEqual([...(await session).session_cookies],[]);
    else await assert.rejects(session,/güvenle aktarılamıyor/i);
    assert.ok(cookieCalls.every(siteCheck),"only site checks run");
  }
});

test("Firefox exports the partition of a frame same-site with the top page, about:blank and blob: frames included",async()=>{
  const cookie=(name,partitionKey)=>({name,value:"fixture",domain:"cdn.site.example",path:"/",secure:true,hostOnly:true,storeId:"chrome-main",...(partitionKey?{partitionKey}:{})});
  for(const [frameId,documentId] of [[4,"player"],[6,"blank"],[7,"blob"]]) {
    const h=consentHarness({partition:false,scopes:[{site:"https://player.site.example",storeId:"chrome-main"}],
      frames:[{frameId:0,parentFrameId:-1,url:"https://www.site.example/watch",documentId:"top"},
        {frameId:4,parentFrameId:0,url:"https://player.site.example/embed",documentId:"player"},
        {frameId:6,parentFrameId:4,url:"about:blank",documentId:"blank"},
        {frameId:7,parentFrameId:4,url:"blob:https://player.site.example/0f6c",documentId:"blob"}],
      cookieList:[cookie("cdn"),cookie("chips",{topLevelSite:"https://site.example",hasCrossSiteAncestor:false})]});
    const session=JSON.parse(await vm.runInContext(`(async()=>JSON.stringify(await sessionMetadata(7,{url:"https://cdn.site.example/v.m3u8",
      pageUrl:"https://player.site.example/embed",frameId:${frameId},documentId:"${documentId}"})))()`,h.context));
    assert.deepEqual(session.session_cookies.map(value=>[value.name,value.partition_key]).sort(),[["cdn",null],["chips","https://site.example"]],`frame ${frameId}`);
  }
});

test("a source whose frame now shows another document is refused before any cookie is read",async()=>{
  for(const partition of [{topLevelSite:"https://site.example"},false]) {
    for(const [frames,item] of [
      [[{frameId:0,parentFrameId:-1,url:"https://site.example/watch",documentId:"new"}],"documentId:\"old\""],
      [[{frameId:0,parentFrameId:-1,url:"https://other.example/watch"}],"documentId:null"],
      [[],"documentId:null"],
    ]) {
      const cookieCalls=[];
      const h=consentHarness({partition,cookieCalls,frames});
      await assert.rejects(vm.runInContext(`sessionMetadata(7,{url:"https://media.example/video/master.m3u8",pageUrl:"https://site.example/watch",frameId:0,${item}})`,h.context),
        error=>error.code==="SSD-EXT-005"&&/eskidi/i.test(error.message));
      assert.deepEqual(cookieCalls,[],"a stale source must not read cookies for the tab's new document");
    }
    const blank=consentHarness({partition,frames:[{frameId:0,parentFrameId:-1,url:"about:blank"}]});
    await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"blob:https://site.example/player\",pageUrl:\"https://site.example/watch\",frameId:0})",blank.context),
      error=>error.code==="SSD-EXT-005","a frame without an http(s) address never matches a source without one");
    const cookieCalls=[];
    const h=consentHarness({partition,cookieCalls});
    vm.runInContext("browser.webNavigation.getFrame=async()=>{throw new Error(\"No frame found with frameId: 0\");}",h.context);
    await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"https://media.example/video/master.m3u8\",pageUrl:\"https://site.example/watch\",frameId:0})",h.context),
      error=>error.code==="SSD-EXT-005","Firefox throws for a frame that is gone");
    assert.deepEqual(cookieCalls,[]);
  }
});

test("a navigation that put the source itself in the frame keeps its cookies",async()=>{
  const cookie={name:"media",value:"fixture",domain:"media.site.example",path:"/",secure:true,hostOnly:true,storeId:"chrome-main"};
  for(const partition of [{topLevelSite:"https://site.example"},false]) {
    const frames=[{frameId:0,parentFrameId:-1,url:"https://media.site.example/v.mp4"}];
    const h=consentHarness({partition,frames,cookieList:[cookie],scopes:[{site:"https://www.site.example",storeId:"chrome-main"}]});
    // A navigation request reports no document ID and names its initiator as the page.
    const session=JSON.parse(await vm.runInContext(`(async()=>JSON.stringify(await sessionMetadata(7,{url:"https://media.site.example/v.mp4",
      pageUrl:"https://www.site.example/",frameId:0})))()`,h.context));
    assert.deepEqual(session.session_cookies.map(value=>value.name),["media"],partition?"Chrome":"Firefox");
  }
});

test("Firefox surfaces a cookie API failure of its site check instead of dropping cookies",async()=>{
  const h=consentHarness({partition:false,frames:[{frameId:0,parentFrameId:-1,url:"https://site.example/watch"}]});
  vm.runInContext("browser.cookies.getAll=async details=>{if(details.partitionKey?.hasCrossSiteAncestor===false)throw new Error(\"Invalid cookie store id\");return [];}",h.context);
  await assert.rejects(vm.runInContext("sessionMetadata(7,{url:\"https://site.example/video.mp4\",pageUrl:\"https://site.example/watch\",frameId:0})",h.context),/Invalid cookie store id/);
});

test("final redirect context distinguishes observed header absence from unavailable capture",async()=>{
  const h=backgroundHarness();
  await h.content(playerMessage([{id:"p",title:"Film",urls:["https://media.example/final.mp4"],active:true}],[]));
  const capture=h.events.before.listeners[0];
  capture(before([["Accept","video/*"],["Referer","https://site.example/watch"],["Cookie","secret"],["Authorization","secret"]],"https://origin.example/start.mp4","request-1"));
  h.events.redirect.listeners[0]({...response("https://origin.example/start.mp4","request-1",302,"video/mp4"),redirectUrl:"https://media.example/final.mp4"});
  capture(before([["Accept","video/mp4"]],"https://media.example/final.mp4","request-1"));
  await h.events.headers.listeners[0](response("https://media.example/final.mp4","request-1",200,"video/mp4"));
  const item=(await h.state(7)).items.find(value=>value.url==="https://media.example/final.mp4");
  assert.equal(item.requestContext.version,1);
  assert.equal(item.requestContext.url,"https://media.example/final.mp4");
  assert.equal(item.requestContext.headerObservation,"observed");
  assert.deepEqual(JSON.parse(JSON.stringify(item.requestContext.redirects)),[{url:"https://origin.example/start.mp4",status:302}]);
  assert.deepEqual(JSON.parse(JSON.stringify(item.requestHeaders)),{accept:"video/mp4"});
  assert.equal(item.requestHeaders.referer,undefined,"an observed absent Referer stays absent");
  assert.equal(item.requestHeaders.cookie,undefined);
  assert.equal(item.requestHeaders.authorization,undefined);
  assert.equal(typeof item.contextRevision,"string");
  assert.equal(item.contextFresh,true);

  await h.events.headers.listeners[0](response("https://media.example/no-before.mp4","request-2",200,"video/mp4"));
  const unavailable=(await h.state(7)).items.find(value=>value.url.endsWith("no-before.mp4"));
  assert.equal(unavailable.requestContext.headerObservation,"unavailable");
  assert.deepEqual(JSON.parse(JSON.stringify(unavailable.requestHeaders)),{});
});

test("explicit HLS ancestry retains stage contexts while init and segments stay hidden",async()=>{
  const h=backgroundHarness();
  await h.content(playerMessage([{id:"blob",title:"Film",urls:["blob:https://site.example/player"],active:true}],[]));
  const urls={root:"https://cdn.example/master.m3u8",audio:"https://audio.example/tr/main.m3u8",init:"https://cdn.example/init.bin",segment:"https://fragments.example/0001.mp4"};
  for(const [role,url] of Object.entries(urls)) {
    h.events.before.listeners[0](before([["Accept",role==="root"?"application/vnd.apple.mpegurl":"*/*"]],url,role));
    await h.events.headers.listeners[0](response(url,role,role==="audio"?403:role==="segment"?404:200,role==="root"?"application/vnd.apple.mpegurl":"application/octet-stream"));
  }
  await h.content({channel:"ssdownload-content",event:"manifest",manifest:{url:urls.root,kind:"hls",relations:[
    {url:urls.audio,role:"audio"},{url:urls.init,role:"init"},{url:urls.segment,role:"segment"}]},sources:[]});
  const state=await h.state(7);
  assert.ok(!state.items.some(item=>item.url===urls.init || item.url===urls.segment));
  const video=state.videos.find(item=>item.url===urls.root);
  assert.ok(video);
  const stages=Object.fromEntries(video.requestChain.map(value=>[value.role,value]));
  assert.equal(stages.root.responseStatus,200);
  assert.equal(stages.audio.responseStatus,403);
  assert.equal(stages.init.responseStatus,200);
  assert.equal(stages.segment.responseStatus,404);
});

test("a subtitle of the manifest travels with the headers observed for its request",async()=>{
  const h=backgroundHarness();
  const master="https://cdn.example/master.m3u8",subtitle="https://cdn.example/subs/tr.m3u8";
  await h.events.before.listeners[0](before([["Referer","https://site.example/watch"],["User-Agent","Fixture/1.0"]],subtitle,"subtitle"));
  await h.events.before.listeners[0](before([["Accept","*/*"]],master,"master"));
  await h.events.headers.listeners[0](response(master,"master",200,"application/vnd.apple.mpegurl"));
  const players=[{id:"p",title:"Film",urls:[master],active:true,tracks:[{url:subtitle,language:"tr",label:"Türkçe",kind:"subtitles"}]}];
  await h.content(playerMessage(players));
  await h.content({channel:"ssdownload-content",event:"manifest",manifest:{url:master,kind:"hls",relations:[{url:subtitle,role:"variant"}]},sources:[]});
  await h.content({...playerMessage(players),event:"download-video",mediaKind:"video",playerId:"p"});
  const request=h.nativeRequests.find(value=>value.action?.type==="browser_media")?.action.request;
  assert.equal(request?.url,master);
  const [track]=request.external_subtitles;
  assert.equal(track.url,subtitle);
  assert.equal(track.referer,"https://site.example/watch");
  assert.equal(track.headers["user-agent"],"Fixture/1.0");
});

test("page-world manifest commands cannot invent an unobserved source",async()=>{
  const h=backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"manifest",manifest:{url:"https://attacker.example/fake.m3u8",relations:[
    {url:"https://attacker.example/fake-segment.mp4",role:"segment"}]},sources:[{url:"https://attacker.example/fake.m3u8",contentType:"application/vnd.apple.mpegurl"}]});
  const state=await h.state(7);
  assert.equal(state.items.length,0);
  assert.equal(vm.runInContext("manifestLinks.size",h.context),0);
});

test("expired worker-session headers are restored only as stale unavailable provenance",async()=>{
  const old=Date.now()-120001;
  const item={url:"https://cdn.example/old.m3u8",kind:"hls",label:"HLS",contentType:"application/vnd.apple.mpegurl",source:"network",
    networkStatus:200,pageUrl:"https://site.example/watch",frameId:0,documentId:"doc",requestHeaders:{referer:"https://site.example/watch"},
    requestContext:{version:1,requestId:"old",url:"https://cdn.example/old.m3u8",frameId:0,documentId:"doc",documentUrl:"https://site.example/watch",
      observedAt:old,role:"root",redirects:[],headerObservation:"observed"},downloadable:true,firstSeen:old,lastSeen:old,generation:"g"};
  const discovery={media:[[7,[["legacy",item]]]],frames:[],links:[],contexts:[]};
  const h=backgroundHarness({session:{discovery}});
  const restored=(await h.state(7)).items[0];
  assert.equal(restored.contextExpired,true);
  assert.equal(restored.contextFresh,false);
  assert.equal(restored.requestContext.headerObservation,"unavailable");
  assert.deepEqual(JSON.parse(JSON.stringify(restored.requestHeaders)),{});
  assert.ok(restored.contextAgeMs>=120001);
});

test("same-title players with different track children are not merged",async()=>{
  const h=backgroundHarness();
  const url="https://cdn.example/shared.mp4";
  await h.content(playerMessage([
    {id:"one",title:"Film",urls:[url],active:true,tracks:[{url:"https://cdn.example/one.vtt",language:"tr",label:"One",kind:"subtitles",playerId:"one"}]},
    {id:"two",title:"Film",urls:[url],active:true,tracks:[{url:"https://cdn.example/two.vtt",language:"en",label:"Two",kind:"subtitles",playerId:"two"}]}
  ],[]));
  await h.events.headers.listeners[0](response(url,"shared",200,"video/mp4"));
  const state=await h.state(7);
  assert.equal(state.videos.length,2);
  assert.notEqual(state.videos[0].playerId,state.videos[1].playerId);
  assert.notEqual(state.videos[0].tracks[0].url,state.videos[1].tracks[0].url);
});

test("suspected ads and ambiguous roots are explicit selectable candidates, never normal videos",async()=>{
  const h=backgroundHarness();
  await h.content(playerMessage([{id:"ad",title:"Trailer",urls:["https://cdn.example/trailer.mp4"],active:true,
    adSignals:["player-identity","player-identity","skip-control"]}],[]));
  await h.events.headers.listeners[0](response("https://cdn.example/trailer.mp4","ad-request",200,"video/mp4"));
  let state=await h.state(7);
  assert.equal(state.videos.some(item=>item.playerId==="ad"),false);
  const ad=state.candidates.find(item=>item.playerId==="ad");
  assert.equal(ad.suspectedAd,true);
  assert.equal(ad.selectable,true);
  assert.deepEqual(JSON.parse(JSON.stringify(ad.adSignals)),["player-identity","skip-control"]);

  const other=backgroundHarness();
  await other.content(playerMessage([{id:"blob",title:"Film",urls:["blob:https://site.example/main"],active:true}],[]));
  for(const id of ["one","two"]) await other.events.headers.listeners[0](response(`https://cdn.example/${id}.m3u8`,id,200,"application/vnd.apple.mpegurl"));
  state=await other.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,2);
  assert.ok(state.candidates.every(item=>item.ambiguous && item.requiresConfirmation && item.playerId==="blob"));
});

test("content discovery keeps only actual track children of their player",async()=>{
  const sent=[];
  const track={src:"/captions/tr.vtt",srclang:"tr",label:"Türkçe",kind:"subtitles",default:true,getAttribute(name){return this[name]||null;},hasAttribute(name){return name==="default";}};
  const unrelated={src:"/captions/wrong.vtt",srclang:"en",label:"Wrong",kind:"captions",default:false,getAttribute(name){return this[name]||null;},hasAttribute(){return false;}};
  const media={tagName:"VIDEO",currentSrc:"/movie.mp4",src:"/movie.mp4",srcObject:null,paused:false,currentTime:1,readyState:3,duration:90,
    getAttribute(name){return name==="title"?"Actual film":null;},querySelectorAll(selector){if(selector==="track[src]")return [track];if(selector==="source[src]")return [];return [];},
    getBoundingClientRect(){return {width:640,height:360,left:0,top:0,bottom:360};},checkVisibility(){return true;}};
  const document={baseURI:"https://site.example/watch",documentElement:{},title:"Page",querySelector(){return null;},
    querySelectorAll(selector){if(selector==="video, audio")return [media];if(selector==="track[src]")return [track,unrelated];return [];},addEventListener(){}};
  class Observer{constructor(callback){this.callback=callback;}observe(){}}
  const runtimeEvent=event();
  const context=vm.createContext({browser:{i18n:i18nApi(),runtime:{sendMessage(message){sent.push(message);return Promise.resolve(message.event==="usage-modes"?{status:"ready",usageModes:{video:true,file:true,audio:true}}:{});},onMessage:runtimeEvent}},
    URL,document,location:{href:"https://site.example/watch",origin:"https://site.example"},MutationObserver:Observer,PerformanceObserver:Observer,
    setTimeout,clearTimeout,setInterval(){return 1;},JSON,String,Number,Map,WeakMap,WeakSet,Array,Object,Date,Math});
  loadI18n(context);
  vm.runInContext(source("content.js"),context,{filename:"content.js"});
  const players=JSON.parse(vm.runInContext("JSON.stringify(players())",context));
  const sources=JSON.parse(vm.runInContext("JSON.stringify(collectSources())",context));
  assert.deepEqual(players[0].tracks,[{url:"https://site.example/captions/tr.vtt",language:"tr",label:"Türkçe",kind:"subtitles",isDefault:true,playerId:players[0].id}]);
  assert.deepEqual(sources.find(item=>item.url.endsWith("movie.mp4")).tracks,players[0].tracks);
  assert.ok(!JSON.stringify(players).includes("wrong.vtt"));
});

// The real content.js in a page that plays one video. `timeline` has what the browser requested for the
// document, `sendMessage` is the worker and `posted` is what page-observer.js reports of the player.
function videoPage({address,tracks=[],sendMessage}) {
  const media={tagName:"VIDEO",currentSrc:address,src:address,srcObject:null,paused:false,currentTime:1,readyState:3,duration:90,
    getAttribute(){return null;},querySelectorAll(selector){return selector==="track[src]"?tracks:[];},
    getBoundingClientRect(){return {width:640,height:360,left:0,top:0,bottom:360};},checkVisibility(){return true;}};
  const document={baseURI:"https://site.example/watch",documentElement:{},title:"Page",querySelector(){return null;},
    querySelectorAll(selector){return ["video, audio","video"].includes(selector)?[media]:[];},addEventListener(){}};
  const listeners={};
  const window={addEventListener(name,listener){(listeners[name]||=[]).push(listener);},postMessage(){}};
  const location={href:"https://site.example/watch",origin:"https://site.example"};
  class Observer{constructor(callback){this.callback=callback;}observe(){}}
  const timeline=new Set();
  const context=vm.createContext({browser:{i18n:i18nApi(),runtime:{sendMessage,onMessage:event()}},
    performance:{getEntriesByName(name,type){return type==="resource"&&timeline.has(name)?[{name}]:[];}},
    window,URL,document,location,MutationObserver:Observer,PerformanceObserver:Observer,
    setTimeout,clearTimeout,setInterval(){return 1;},JSON,String,Number,Map,Set,WeakMap,WeakSet,Array,Object,Date,Math});
  loadI18n(context);
  vm.runInContext(source("content.js"),context,{filename:"content.js"});
  vm.runInContext("hiddenHosts=[]",context);
  return {media,location,timeline,context,players:()=>JSON.parse(vm.runInContext("JSON.stringify(players())",context)),
    posted(url){for(const listener of listeners.message) listener({source:window,data:{channel:"ssdownload-observed-subtitle",url,format:"vtt"}});return new Promise(resolve=>setImmediate(resolve));},
    names(blob,url){for(const listener of listeners.message) listener({source:window,data:{channel:"ssdownload-observed-player",blob,url}});}};
}

test("content discovery reports the source a player names only for the blob it was named for",()=>{
  const page=videoPage({address:"blob:https://site.example/one",async sendMessage(){return {};}});
  assert.equal(page.players()[0].source,"");
  page.names("blob:https://site.example/one","https://cdn.example/one.m3u8");
  page.names("blob:https://site.example/one","javascript:alert(1)");
  assert.equal(page.players()[0].source,"https://cdn.example/one.m3u8");
  page.media.currentSrc=page.media.src="blob:https://site.example/two";
  assert.equal(page.players()[0].source,"","the next video of the element has to be named anew");
});

test("content discovery offers the subtitle files a player loaded itself",async()=>{
  const bare={src:"/subs/film.tr.vtt",kind:"subtitles",default:false,getAttribute(name){return name==="src"?this.src:null;},hasAttribute(){return false;}};
  const network=new Set();
  const {media,location,timeline,context,players,posted}=videoPage({address:"/movie.mp4",tracks:[bare],
    sendMessage:message=>Promise.resolve(message.event==="subtitle"?{observed:network.has(message.url)}:{})});
  const offered=()=>players()[0].tracks.map(track=>track.url);
  const observed=(url,record=network)=>{record.add(url);return posted(url);};
  await observed("https://cdn.example/vtt/awm4-tr-film-s01e07-webdl-trdual.vtt");
  await observed("https://cdn.example/vtt/awm4-tr-film-subtitles01.eng.vtt",timeline);
  await observed("https://cdn.example/vtt/9f8e7d.vtt");
  await observed("https://cdn.example/vtt/Film%20T%C3%BCrk%C3%A7e.srt");
  await observed("javascript:alert(1)");
  await observed("https://cdn.example/vtt/film-chapters.vtt");
  await posted("https://cdn.example/vtt/never-requested.en.vtt");
  const tracks=JSON.parse(vm.runInContext("JSON.stringify(players()[0].tracks)",context));
  const id=tracks[0].playerId;
  assert.deepEqual(tracks,[
    {url:"https://site.example/subs/film.tr.vtt",language:"tr",label:"",kind:"subtitles",isDefault:false,playerId:id},
    {url:"https://cdn.example/vtt/awm4-tr-film-s01e07-webdl-trdual.vtt",language:"tr",label:"awm4-tr-film-s01e07-webdl-trdual.vtt",kind:"subtitles",isDefault:false,playerId:id},
    {url:"https://cdn.example/vtt/awm4-tr-film-subtitles01.eng.vtt",language:"en",label:"awm4-tr-film-subtitles01.eng.vtt",kind:"subtitles",isDefault:false,playerId:id},
    {url:"https://cdn.example/vtt/9f8e7d.vtt",language:"und",label:"9f8e7d.vtt",kind:"subtitles",isDefault:false,playerId:id},
    {url:"https://cdn.example/vtt/Film%20T%C3%BCrk%C3%A7e.srt",language:"tr",label:"Film Türkçe.srt",kind:"subtitles",isDefault:false,playerId:id}
  ]);

  // Names are read word by word: a title's "Chapter" or "Thumbelina" is no chapter or thumbnail
  // track, a word joined to digits names no language, and a code that is a common word in
  // another language counts only right before the extension.
  const rejected=name=>vm.runInContext(`notSubtitleFile(${JSON.stringify(`https://cdn.example/${encodeURIComponent(name)}`)})`,context);
  assert.deepEqual(["Stranger.Things.S01E01.Chapter.One.en.vtt","Thumbelina.1994.tr.vtt","film-chapters.vtt","thumbs01.vtt","video-chapter.vtt"].map(rejected),
    [false,false,true,true,true]);
  const language=name=>vm.runInContext(`addressLanguage(${JSON.stringify(`https://cdn.example/${encodeURIComponent(name)}`)})`,context);
  assert.deepEqual(["la-casa-de-papel-s01e01.vtt","el-camino.vtt","Kurtlar Vadisi Pusu da bitti.srt","film-1080p-24hr.vtt","Film.de.vtt","Movie.Name.es.srt"].map(language),
    ["","","","","de","es"]);

  // The next episode on the same page: the earlier subtitles belong to the earlier source.
  media.currentSrc="/episode-2.mp4";
  assert.deepEqual(offered(),["https://site.example/subs/film.tr.vtt"]);
  await observed("https://cdn.example/vtt/episode-2.tr.vtt");
  assert.deepEqual(offered(),["https://site.example/subs/film.tr.vtt","https://cdn.example/vtt/episode-2.tr.vtt"]);
  // A fragment change stays on the same page.
  location.href="https://site.example/watch#comments";
  assert.deepEqual(offered(),["https://site.example/subs/film.tr.vtt","https://cdn.example/vtt/episode-2.tr.vtt"]);
  // A single-page move to another address leaves them behind as well.
  location.href="https://site.example/watch/next";
  assert.deepEqual(offered(),["https://site.example/subs/film.tr.vtt"]);
});

for (const firefox of [false,true]) test(`a blob player hands over the subtitles it loaded after its film, and none the page only names (${firefox?"Firefox":"Chrome"})`,async()=>{
  const h=await openBrowser({firefox,tabs:[{id:7,url:"https://site.example/watch",title:"Film"}]});
  const page=videoPage({address:"blob:https://site.example/film",sendMessage:message=>h.send(message)});
  await h.network({url:"https://cdn.example/film.m3u8",mime:"application/vnd.apple.mpegurl"});
  await h.scan({players:page.players()});
  const loaded="https://cdn.example/film.en.vtt";
  await h.network({url:loaded,mime:"text/vtt"});
  for (const url of [loaded,"https://cdn.example/never-requested.en.vtt","http://192.168.1.1/router.en.vtt"]) { await page.posted(url); await h.settle(); }
  const [player]=page.players();
  await h.scan({players:[player]});
  await h.tile(player.id);
  const request=h.handoffs().at(-1);
  assert.equal(request?.url,"https://cdn.example/film.m3u8");
  assert.deepEqual(request.external_subtitles.map(({url})=>url),[loaded]);
});

// The real content script on one media element. `loaded` is what the element holds: a source that is taken away
// stays its `currentSrc`, without data.
async function sourcesOfOnePlayer() {
  const h=await openBrowser({tabs:[{id:7,url:"https://site.example/watch",title:""}]});
  const page=videoPage({address:"",sendMessage:message=>h.send(message)});
  return {
    async shows(name,loaded) {
      Object.assign(page.media,{currentSrc:`blob:https://site.example/${name}`,currentTime:loaded?1:0,readyState:loaded?4:0});
      await h.scan({title:"Film",players:page.players()});
      await h.advance(1500);
    },
    requests:name=>h.network({url:`https://cdn.example/${name}.m3u8`,mime:"application/vnd.apple.mpegurl"}).then(()=>h.advance(500)),
    async handedOver(){await h.tile(page.players()[0].id);return h.handoffs().at(-1)?.url;}
  };
}

test("a player that recreates its MediaSource while it starts keeps the film's playlist",async()=>{
  const {shows,requests,handedOver}=await sourcesOfOnePlayer();
  await shows("one",false);
  await requests("film");
  await shows("one",false);
  await shows("two",false);
  await shows("two",true);
  assert.equal(await handedOver(),"https://cdn.example/film.m3u8");
});

test("a player that has shown a film does not hand its playlist over for the next one",async()=>{
  const {shows,requests,handedOver}=await sourcesOfOnePlayer();
  await shows("one",false);
  await requests("film");
  await shows("one",true);
  await shows("one",false);
  await shows("two",false);
  assert.equal(await handedOver(),"https://site.example/watch","no playlist of its own was seen");
  await requests("next");
  await shows("two",true);
  assert.equal(await handedOver(),"https://cdn.example/next.m3u8");
});

test("page observer reports the source video.js names for the element it plays in",()=>{
  const posted=[],listeners={},media=[];
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){listeners[name]=listener;}};
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",querySelectorAll(){return media;},
    documentElement:{getAttribute(){return "fixture-token";}}},URL,Response:class{},XMLHttpRequest:class{send(){}},
    TextDecoder,TextEncoder,Reflect,Proxy,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  const enable=enabled=>listeners.message({source:window,data:{channel:"ssdownload-observer-control",enabled,token:"fixture-token"}});
  const named=()=>posted.splice(0).filter(message=>message.channel==="ssdownload-observed-player").map(({blob,url})=>[blob,url]);
  const element=(name,player,own=false)=>{
    const value={currentSrc:`blob:https://site.example/${name}`,parentElement:{}};
    (own?value:value.parentElement).player=player?.(value);
    return value;
  };
  const videoJs=(address,playsIn)=>value=>({tech:()=>({el:()=>playsIn||value,currentSrc:()=>address})});
  const first=element("first",videoJs("/lists/first.m3u8")), second=element("second",videoJs("https://cdn.example/second.m3u8"),true);
  media.push(first,second,element("bare"));
  listeners.play({target:first});
  assert.deepEqual(named(),[],"nothing is read before the observer is on");
  enable(true);
  const both=[["blob:https://site.example/first","https://site.example/lists/first.m3u8"],["blob:https://site.example/second","https://cdn.example/second.m3u8"]];
  assert.deepEqual(named(),both,"the players that are there already");
  for(const name of ["loadstart","loadedmetadata","play"]) { listeners[name]({target:first}); assert.deepEqual(named(),[both[0]],name); }
  const silent={
    "an advertisement's element inside the film's player":element("ad",videoJs("https://cdn.example/film.m3u8",first)),
    "a source that is a file":{...first,currentSrc:"https://cdn.example/film.mp4"},
    "a source that has no address of its own":element("own",videoJs("blob:https://site.example/own")),
    "another library's player":element("other",()=>({tech:"html5"})),
    "a player that throws":element("broken",()=>({tech(){throw new Error("page");}})),
    "the document":{}
  };
  for(const [what,target] of Object.entries(silent)) { listeners.loadstart({target}); assert.deepEqual(named(),[],what); }
  enable(false);
  listeners.play({target:first});
  assert.deepEqual(named(),[],"nothing is read once the observer is off");
});

test("page observer reports subtitle files but not thumbnail sprites or stream segments",async()=>{
  const posted=[];
  let control;
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){if(name==="message")control=listener;}};
  class FixtureResponse {
    constructor(text,url){this.value=text;this.url=url;this.headers={get(){return "text/plain";}};}
    text(){return Promise.resolve(this.value);}
    arrayBuffer(){return Promise.resolve(new TextEncoder().encode(this.value).buffer);}
  }
  const loads=[];
  class FixtureXhr {
    constructor(){this.responseType="";}
    addEventListener(name,listener){if(name==="load")loads.push(()=>listener.call(this));}
    send(){}
    getResponseHeader(){return "text/vtt";}
  }
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(name){return name==="data-ssdownload-observer-token"?"fixture-token":null;}}},URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,
    TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:true,token:"fixture-token"}});
  const cue=index=>`${index}\n00:00:0${index},000 --> 00:00:0${index},900\nLine ${index}\n\n`;
  // A long film's subtitles exceed the manifest size bound and are still reported.
  const film="﻿WEBVTT\n\n"+"00:00:01.000 --> 00:00:02.000\nMerhaba.\n\n".repeat(8000);
  await vm.runInContext(`new Response(${JSON.stringify(film)},"/subs/film.vtt").text()`,context);
  await vm.runInContext(`new Response(${JSON.stringify(cue(1)+cue(2))},"https://cdn.example/film.srt").text()`,context);
  const fetched=(body,url)=>vm.runInContext(`new Response(${JSON.stringify(body)},${JSON.stringify(url)}).text()`,context);
  await fetched("WEBVTT\n\n00:00.000 --> 00:05.000\nsprite.jpg#xywh=0,0,160,90\n","https://cdn.example/thumbs.vtt");
  await fetched("WEBVTT\n\n00:00.000 --> 00:05.000\nhttps://img.example/sprite?id=4#xywh=0,0,160,90\n","https://cdn.example/thumbs-2.vtt");
  await fetched("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00.000 --> 00:02.000\nHi\n","https://cdn.example/sub-1.vtt");
  await fetched("<html>not a subtitle</html>","https://cdn.example/page.html");
  // A response the page built itself has no address and is no file at the page's address.
  await fetched("WEBVTT\n\n00:00.000 --> 00:02.000\nBuilt\n","");
  // A subtitle rendition's segments are listed by its playlist, with or without a timestamp map.
  await fetched("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg-1.vtt\n#EXT-X-ENDLIST\n","https://cdn.example/subs/tr.m3u8");
  await fetched("WEBVTT\n\n00:00.000 --> 00:02.000\nHi\n","https://cdn.example/subs/seg-1.vtt");
  vm.runInContext(`const xhr=new XMLHttpRequest();xhr.responseText=${JSON.stringify("WEBVTT\n\n00:00.000 --> 00:01.000\nHi\n")};xhr.responseURL="https://cdn.example/xhr.tr.vtt";xhr.send();`,context);
  for(const load of loads) load();
  await vm.runInContext(`new Response(${JSON.stringify(film)},"/subs/film.vtt").text()`,context);
  const subtitles=posted.filter(message=>message.channel==="ssdownload-observed-subtitle").map(message=>[message.url,message.format]);
  assert.deepEqual(subtitles,[
    ["https://site.example/subs/film.vtt","vtt"],
    ["https://cdn.example/film.srt","srt"],
    ["https://cdn.example/xhr.tr.vtt","vtt"]
  ]);
});

// The page world with functions of its own, and an observer that this document's token controls.
function observedPage() {
  let listeners=[];
  const observers=[];
  const window={postMessage(){},addEventListener(name,listener){if(name==="message" && !listeners.includes(listener))listeners.push(listener);}};
  class FixtureResponse {text(){return Promise.resolve("");} arrayBuffer(){return Promise.resolve(new ArrayBuffer(0));}}
  class FixtureXhr {addEventListener(){} send(body){this.body=body;}}
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(){return "fixture-token";}}},URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,
    MutationObserver:class{constructor(callback){this.callback=callback;}observe(target){observers.push([target,this.callback]);}},TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object});
  const functions=()=>[context.Response.prototype.text,context.Response.prototype.arrayBuffer,context.XMLHttpRequest.prototype.send];
  const own=functions();
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  return {context,functions,own,
    control(enabled){for(const listener of listeners) listener({source:window,data:{channel:"ssdownload-observer-control",enabled,token:"fixture-token"}});},
    // document.open(): the window's listeners are gone and the document gets another root.
    rewrite(){listeners=[];for(const [target,callback] of observers) if(target===context.document) callback([{type:"childList"}]);}};
}

test("the page gets its own functions back after it rewrote its document",()=>{
  const page=observedPage();
  page.control(true);
  assert.notDeepEqual(page.functions(),page.own);
  page.rewrite();
  page.control(false);
  assert.deepEqual(page.functions(),page.own);
});

test("the functions the observer wraps look to the page like the browser's",()=>{
  const page=observedPage();
  const looks=()=>page.functions().map(value=>[value.name,value.length,Object.getOwnPropertyNames(value).sort().join()]);
  const before=looks();
  page.control(true);
  assert.deepEqual(looks(),before);
  for(const value of page.functions()) assert.match(Function.prototype.toString.call(value),/^function \w*\(\) \{ \[native code\] \}$/);
});

test("page observer reports bounded HLS relations and its worker/MSE observation boundary",async()=>{
  const posted=[];
  let control;
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){if(name==="message")control=listener;}};
  class FixtureResponse {
    constructor(text,url,type){this.value=text;this.url=url;this.headers={get(){return type;}};}
    text(){return Promise.resolve(this.value);}
    arrayBuffer(){return Promise.resolve(new TextEncoder().encode(this.value).buffer);}
  }
  class FixtureXhr {addEventListener(){}send(){}getResponseHeader(){return "";}}
  const node=(localName,attributes={},children=[],textContent="")=>({localName,children,textContent,getAttribute(name){return attributes[name]||null;}});
  class FixtureDomParser {parseFromString(){
    const representation=node("Representation",{},[
      node("BaseURL",{},[],"audio/main.m4a"),
      node("SegmentList",{},[node("Initialization",{sourceURL:"../init.mp4"}),node("SegmentURL",{media:"segment-1.m4s"})])
    ]);
    const root=node("MPD",{},[node("BaseURL",{},[],"media/"),node("Period",{},[node("AdaptationSet",{contentType:"audio"},[representation])])]);
    return {documentElement:root,querySelector(){return null;}};
  }}
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(name){return name==="data-ssdownload-observer-token"?"fixture-token":null;}}},URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,DOMParser:FixtureDomParser,
    TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  const ready=posted.find(message=>message.channel==="ssdownload-observer-ready");
  assert.deepEqual(JSON.parse(JSON.stringify(ready.capabilities)),{pageFetchConsumed:true,pageXhrConsumed:true,performanceResourceUrl:true,
    workerResponseBody:false,mseAppendBufferAncestry:false,responseCloning:false,drmBypass:false});
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:true,token:"fixture-token"}});
  const body='#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI="audio/main.m3u8"\n#EXT-X-MAP:URI="init.mp4"\nsegment-1.m4s\n';
  await vm.runInContext(`new Response(${JSON.stringify(body)},"https://cdn.example/path/media.m3u8","application/vnd.apple.mpegurl").text()`,context);
  const manifest=posted.find(message=>message.channel==="ssdownload-observed-manifest");
  assert.deepEqual(JSON.parse(JSON.stringify(manifest.relations)),[
    {url:"https://cdn.example/path/audio/main.m3u8",role:"audio"},
    {url:"https://cdn.example/path/init.mp4",role:"init"},
    {url:"https://cdn.example/path/segment-1.m4s",role:"segment"}
  ]);
  await vm.runInContext('new Response("<MPD></MPD>","https://cdn.example/path/master.mpd","application/dash+xml").text()',context);
  await vm.runInContext('new Response("<html>Not found</html>","https://cdn.example/path/gone.mpd","text/html").text()',context);
  await vm.runInContext('new Response("....moof","https://cdn.example/path/part-1.m4s","application/dash+xml").text()',context);
  const [dash,...noManifest]=posted.filter(message=>message.channel==="ssdownload-observed-manifest" && message.kind==="dash");
  assert.deepEqual(noManifest,[],"an address or a media type alone makes no manifest");
  assert.deepEqual(JSON.parse(JSON.stringify(dash.relations)),[
    {url:"https://cdn.example/path/media/",role:"variant"},
    {url:"https://cdn.example/path/media/audio/main.m4a",role:"audio"},
    {url:"https://cdn.example/path/media/init.mp4",role:"init"},
    {url:"https://cdn.example/path/media/audio/segment-1.m4s",role:"segment"}
  ]);
  assert.equal(typeof FixtureResponse.prototype.clone,"undefined","observer does not add response cloning");
});

test("page observer tells a manifest of images alone from one that also has a film",async()=>{
  const posted=[];
  let control;
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){if(name==="message")control=listener;}};
  class FixtureResponse {
    constructor(text,url,type){this.value=text;this.url=url;this.headers={get(){return type;}};}
    text(){return Promise.resolve(this.value);}
  }
  class FixtureXhr {send(){}}
  // The elements and attributes of a manifest without text; enough of a parser for the ones below.
  class FixtureDomParser {parseFromString(text){
    const root={children:[]}, open=[root];
    for(const [,end,localName,attributes,empty] of text.matchAll(/<(\/?)(\w+)([^>]*?)(\/?)>/g)) {
      if(end) { open.pop(); continue; }
      const values=Object.fromEntries([...attributes.matchAll(/(\w+)="([^"]*)"/g)].map(([,name,value])=>[name,value]));
      const element={localName,children:[],textContent:"",getAttribute(name){return values[name]??null;}};
      open.at(-1).children.push(element);
      if(!empty) open.push(element);
    }
    return {documentElement:root.children[0],querySelector(){return null;}};
  }}
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(){return "fixture-token";}}},URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,DOMParser:FixtureDomParser,
    TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:true,token:"fixture-token"}});
  let reads=0;
  const roles=async(text,type)=>{
    posted.length=0;
    await vm.runInContext(`new Response(${JSON.stringify(text)},"https://cdn.example/opaque/${reads++}",${JSON.stringify(type)}).text()`,context);
    return posted.flatMap(message=>message.relations.map(relation=>relation.role));
  };
  const mpd=sets=>`<MPD><Period>${sets}</Period></MPD>`, dash="application/dash+xml", hls="application/vnd.apple.mpegurl";
  const template='<SegmentTemplate media="part-$Number$"/>';
  const images=`<AdaptationSet mimeType="image/jpeg">${template}<Representation id="t1"/><Representation id="t2"/></AdaptationSet>`;
  const manyParts=`<AdaptationSet contentType="image"><Representation><SegmentList>${Array.from({length:210},(_,index)=>`<SegmentURL media="tile-${index}"/>`).join("")}</SegmentList></Representation></AdaptationSet>`;
  const film=`<AdaptationSet contentType="video">${template}<Representation mimeType="video/mp4"/></AdaptationSet>`;
  assert.deepEqual(await roles(mpd(images),dash),["image"]);
  assert.deepEqual(await roles(mpd(`<AdaptationSet contentType="image">${template}<Representation/></AdaptationSet>`),dash),["image"]);
  assert.deepEqual(await roles("#EXTM3U\n#EXT-X-IMAGES-ONLY\n#EXTINF:10,\ntile-1.jpg\n",hls),["image"]);
  assert.deepEqual(await roles(mpd(images+film),dash),["segment"]);
  assert.ok(!(await roles(mpd(manyParts+film),dash)).includes("image"),"a film after a long list of images");
  assert.deepEqual(await roles(mpd(`<AdaptationSet>${template}<Representation/></AdaptationSet>`),dash),["segment"],"no type is no sign of images");
});

test("sub_frame request headers carry over to frame page and embed candidates without fabricating Referer",async()=>{
  const h=backgroundHarness();
  const topUrl="https://site.example/watch";
  const startUrl="https://gate.example/embed/start";
  const frameUrl="https://player.example/embed/42";
  const capture=h.events.before.listeners[0];
  await capture({tabId:7,frameId:2,parentDocumentId:"doc-top",documentUrl:topUrl,type:"sub_frame",url:startUrl,requestId:"sub-1",
    requestHeaders:[{name:"Referer",value:topUrl},{name:"User-Agent",value:"Fixture/1.0"},{name:"Cookie",value:"secret"},{name:"Authorization",value:"Bearer secret"}]});
  await h.events.redirect.listeners[0]({tabId:7,frameId:2,documentUrl:topUrl,type:"sub_frame",url:startUrl,redirectUrl:frameUrl,statusCode:302,requestId:"sub-1"});
  await capture({tabId:7,frameId:2,parentDocumentId:"doc-top",documentUrl:topUrl,type:"sub_frame",url:frameUrl,requestId:"sub-1",
    requestHeaders:[{name:"Referer",value:topUrl},{name:"Accept-Language",value:"en-US"},{name:"Cookie",value:"secret"}]});
  await h.events.headers.listeners[0]({tabId:7,frameId:2,documentUrl:topUrl,type:"sub_frame",url:frameUrl,requestId:"sub-1",statusCode:200,
    responseHeaders:[{name:"Content-Type",value:"text/html"}]});

  await h.content({channel:"ssdownload-content",event:"scan",documentId:"doc-top",pageUrl:topUrl,pageTitle:"Watch",players:[],sources:[],
    playerSignals:{embeds:[{url:frameUrl,title:"Film"}],containers:false,playerScripts:false}},{frameId:0,documentId:"doc-top",url:topUrl});
  await h.content({channel:"ssdownload-content",event:"scan",documentId:"doc-child",pageUrl:frameUrl,pageTitle:"Player",
    players:[{id:"inner",title:"Film",urls:["blob:https://player.example/inner"],active:true}],sources:[]},
    {frameId:2,documentId:"doc-child",url:frameUrl});

  const state=await h.state(7);
  const frameCandidate=state.videos.find(item=>item.frameId===2 && item.kind==="page" && item.url===frameUrl);
  const embedCandidate=state.videos.find(item=>String(item.videoId).includes(":embed:") && item.url===frameUrl);
  assert.ok(frameCandidate && embedCandidate);
  for(const candidate of [frameCandidate,embedCandidate]) {
    assert.equal(candidate.contextFresh,true);
    assert.equal(candidate.requestContext.headerObservation,"observed");
    assert.deepEqual(JSON.parse(JSON.stringify(candidate.requestHeaders)),{referer:topUrl,"accept-language":"en-US"});
    assert.equal(candidate.requestHeaders.cookie,undefined);
    assert.equal(candidate.requestHeaders.authorization,undefined);
    assert.deepEqual(JSON.parse(JSON.stringify(candidate.requestContext.redirects)),[{url:startUrl,status:302}]);
  }

  // Handing off the frame candidate sends the observed Referer.
  await h.content({channel:"ssdownload-content",event:"download-video",mediaKind:"video",playerId:"inner",documentId:"doc-child",pageUrl:frameUrl,
    players:[{id:"inner",title:"Film",urls:["blob:https://player.example/inner"],active:true}],sources:[]},
    {frameId:2,documentId:"doc-child",url:frameUrl});
  const handoff=h.nativeRequests.find(request=>request.action?.type==="browser_media")?.action.request;
  assert.equal(handoff?.url,frameUrl);
  assert.equal(handoff?.referer,topUrl);
  assert.equal(handoff?.headers?.["accept-language"],"en-US");

  // An expired sub_frame observation becomes unavailable with empty headers.
  vm.runInContext('requestContexts.get("7\\nsub-1").observedAt = Date.now() - 120001;',h.context);
  const expired=(await h.state(7)).videos.find(item=>item.frameId===2 && item.kind==="page" && item.url===frameUrl);
  assert.equal(expired.contextFresh,false);
  assert.equal(expired.contextExpired,true);
  assert.equal(expired.requestContext.headerObservation,"unavailable");
  assert.deepEqual(JSON.parse(JSON.stringify(expired.requestHeaders)),{});

  // A sub_frame observed without Referer keeps Referer absent.
  const noRefUrl="https://player.example/embed/noref";
  await capture({tabId:7,frameId:3,documentUrl:topUrl,type:"sub_frame",url:noRefUrl,requestId:"sub-2",
    requestHeaders:[{name:"Accept-Language",value:"tr-TR"}]});
  await h.content({channel:"ssdownload-content",event:"scan",documentId:"doc-child-2",pageUrl:noRefUrl,pageTitle:"Player 2",
    players:[{id:"inner2",title:"Film 2",urls:["blob:https://player.example/inner2"],active:true}],sources:[]},
    {frameId:3,documentId:"doc-child-2",url:noRefUrl});
  const noRef=(await h.state(7)).videos.find(item=>item.frameId===3 && item.url===noRefUrl);
  assert.equal(noRef.requestHeaders.referer,undefined);
  assert.equal(noRef.requestHeaders["accept-language"],"tr-TR");
});

test("page observer sniffs extensionless manifests from arrayBuffer, bytes and XHR while ignoring binary payloads",async()=>{
  const posted=[];
  let control;
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){if(name==="message")control=listener;}};
  class FixtureResponse {
    constructor(data,url,type="application/octet-stream"){
      this.bytesData=data instanceof Uint8Array?data:new TextEncoder().encode(data);
      this.url=url;
      this.headers={get(){return type;}};
    }
    text(){return Promise.resolve(new TextDecoder().decode(this.bytesData));}
    arrayBuffer(){return Promise.resolve(this.bytesData.slice().buffer);}
    bytes(){return Promise.resolve(new Uint8Array(this.bytesData));}
  }
  const loads=[];
  class FixtureXhr {
    constructor(){this.responseType="arraybuffer";}
    addEventListener(name,listener){if(name==="load")loads.push(()=>listener.call(this));}
    send(){}
    getResponseHeader(){return "application/octet-stream";}
  }
  const node=(localName,attributes={},children=[],textContent="")=>({localName,children,textContent,getAttribute(name){return attributes[name]||null;}});
  class FixtureDomParser {parseFromString(){
    return {documentElement:node("MPD",{},[node("BaseURL",{},[],"video/seg.m4s")]),querySelector(){return null;}};
  }}
  const originalBytes=FixtureResponse.prototype.bytes;
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(name){return name==="data-ssdownload-observer-token"?"fixture-token":null;}}},
    URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,DOMParser:FixtureDomParser,Uint8Array,ArrayBuffer,
    TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:true,token:"fixture-token"}});
  assert.notEqual(FixtureResponse.prototype.bytes,originalBytes,"Response.prototype.bytes is wrapped while enabled");

  // Extensionless application/octet-stream HLS with UTF-8 BOM via arrayBuffer().
  const hls="\uFEFF#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvariant/stream\n";
  await vm.runInContext(`new Response(${JSON.stringify(hls)},"https://cdn.example/stream/opaque-hls").arrayBuffer()`,context);
  // Extensionless application/octet-stream DASH via bytes().
  const dash="  \n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\"></MPD>";
  await vm.runInContext(`new Response(${JSON.stringify(dash)},"https://cdn.example/stream/opaque-dash").bytes()`,context);
  // Extensionless application/octet-stream HLS via XHR arraybuffer.
  const xhrHls="#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg-1.bin\n";
  vm.runInContext(`const xhr=new XMLHttpRequest();xhr.response=new TextEncoder().encode(${JSON.stringify(xhrHls)}).buffer;xhr.responseURL="https://cdn.example/stream/opaque-xhr";xhr.send();`,context);
  for(const load of loads) load();
  // Long HLS manifest (>256 KB, <=512 KB) is still observed.
  const longHls="#EXTM3U\n#EXT-X-TARGETDURATION:6\n"+"#EXTINF:6,\nhttps://cdn.example/long-signed-segment-path-token-0123456789abcdef.ts\n".repeat(4000);
  assert.ok(longHls.length>256*1024 && longHls.length<512*1024);
  await vm.runInContext(`new Response(${JSON.stringify(longHls)},"https://cdn.example/stream/long-playlist").arrayBuffer()`,context);
  // Binary MP4 and MPEG-TS payloads are ignored.
  await vm.runInContext('new Response(new Uint8Array([0x00,0x00,0x00,0x18,0x66,0x74,0x79,0x70,0x69,0x73,0x6f,0x6d]),"https://cdn.example/stream/seg-mp4").arrayBuffer()',context);
  await vm.runInContext('new Response(new Uint8Array([0x47,0x40,0x00,0x10,0x00,0x00,0xb0,0x0d]),"https://cdn.example/stream/seg-ts").bytes()',context);

  const observed=posted.filter(message=>message.channel==="ssdownload-observed-manifest").map(message=>[message.url,message.kind]);
  assert.deepEqual(observed,[
    ["https://cdn.example/stream/opaque-hls","hls"],
    ["https://cdn.example/stream/opaque-dash","dash"],
    ["https://cdn.example/stream/opaque-xhr","hls"],
    ["https://cdn.example/stream/long-playlist","hls"]
  ]);

  control({source:window,data:{channel:"ssdownload-observer-control",enabled:false,token:"fixture-token"}});
  assert.equal(FixtureResponse.prototype.bytes,originalBytes,"Response.prototype.bytes is restored on disable");
});

test("page observer sniffs manifests from Response.prototype.blob and XHR blob while ignoring binary blobs",async()=>{
  const posted=[];
  let control;
  const window={postMessage(value){posted.push(value);},addEventListener(name,listener){if(name==="message")control=listener;}};
  class FixtureBlob {
    constructor(data,type=""){this.bytes=data instanceof Uint8Array?data:new TextEncoder().encode(data);this.size=this.bytes.byteLength;this.type=type;}
    slice(start,end){return new FixtureBlob(this.bytes.slice(start,end));}
    arrayBuffer(){copied.push(this.size);return Promise.resolve(this.bytes.slice().buffer);}
  }
  const copied=[];
  class FixtureResponse {
    constructor(data,url,type="application/octet-stream"){this.data=data;this.url=url;this.type=type;this.headers={get(){return type;}};}
    text(){return Promise.resolve("");}
    arrayBuffer(){return Promise.resolve(new ArrayBuffer(0));}
    blob(){return Promise.resolve(new FixtureBlob(this.data,this.type));}
  }
  const loads=[];
  class FixtureXhr {
    constructor(){this.responseType="blob";}
    addEventListener(name,listener){if(name==="load")loads.push(()=>listener.call(this));}
    send(){}
    getResponseHeader(){return "application/octet-stream";}
  }
  const originalBlob=FixtureResponse.prototype.blob;
  const context=vm.createContext({window,document:{baseURI:"https://site.example/watch",documentElement:{getAttribute(name){return name==="data-ssdownload-observer-token"?"fixture-token":null;}}},
    URL,Response:FixtureResponse,XMLHttpRequest:FixtureXhr,FixtureBlob,Uint8Array,ArrayBuffer,
    TextDecoder,TextEncoder,Reflect,Set,Map,JSON,String,Array,Object,MutationObserver:class{observe(){}}});
  vm.runInContext(source("page-observer.js"),context,{filename:"page-observer.js"});
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:true,token:"fixture-token"}});
  assert.notEqual(FixtureResponse.prototype.blob,originalBlob,"Response.prototype.blob is wrapped while enabled");
  assert.match(Function.prototype.toString.call(FixtureResponse.prototype.blob),/^function \w*\(\) \{ \[native code\] \}$/);

  const hls="#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nvariant/stream\n";
  await vm.runInContext(`new Response(${JSON.stringify(hls)},"https://cdn.example/stream/blob-hls").blob()`,context);
  await vm.runInContext('new Response(new Uint8Array([0x00,0x00,0x00,0x18,0x66,0x74,0x79,0x70,0x69,0x73,0x6f,0x6d]),"https://cdn.example/stream/seg.mp4").blob()',context);
  const xhrHls="#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg-1.ts\n";
  vm.runInContext(`const xhr=new XMLHttpRequest();xhr.response=new FixtureBlob(${JSON.stringify(xhrHls)});xhr.responseURL="https://cdn.example/stream/xhr-blob";xhr.send();`,context);
  for(const load of loads) load();
  await new Promise(resolve=>setImmediate(resolve));

  const observed=posted.filter(message=>message.channel==="ssdownload-observed-manifest").map(message=>[message.url,message.kind]);
  assert.deepEqual(observed,[
    ["https://cdn.example/stream/blob-hls","hls"],
    ["https://cdn.example/stream/xhr-blob","hls"]
  ]);
  copied.length=0;
  await vm.runInContext('new Response(new Uint8Array(200000).fill(0x89),"https://cdn.example/poster").blob()',context);
  await new Promise(resolve=>setImmediate(resolve));
  assert.ok(copied.length===1 && copied[0]<1024,"only the first bytes of a blob that is no manifest are copied");
  control({source:window,data:{channel:"ssdownload-observer-control",enabled:false,token:"fixture-token"}});
  assert.equal(FixtureResponse.prototype.blob,originalBlob,"Response.prototype.blob is restored on disable");
});

test("content discovery tells ad boxes from ordinary wrappers and reports hidden embeds apart from shown ones",()=>{
  const makeMedia=({title="",className="",src="https://cdn.example/v.mp4",box=""})=>({
    parentElement:{id:"",className:"inner",querySelectorAll(){return [];},parentElement:{id:"",className:box,querySelectorAll(){return [];}}},
    tagName:"VIDEO",currentSrc:src,src,srcObject:null,id:"",className,paused:false,currentTime:1,readyState:3,duration:30,
    getAttribute(name){return name==="title"?title:null;},
    closest(){return null;},
    querySelectorAll(){return [];},
    getBoundingClientRect(){return {width:640,height:360,left:0,top:0,bottom:360};},
    checkVisibility(){return true;}
  });
  const adTitleVideo=makeMedia({title:"Advertisement",src:"https://gcdn.2mdn.net/videoplayback/source/web_video_ads/1"});
  const adSlotVideo=makeMedia({className:"ad-video",box:"ima-ad-container"});
  const mainVideo=makeMedia({title:"Actual Film",src:"blob:https://site.example/main"});
  const ordinary=["lead-wrapper","head-wrapper","download-container","upload-slot","vjs-adaptive"].map(box=>makeMedia({title:"Ad Astra",box}));
  const titleOnly=makeMedia({title:"Advertisement"});
  const hiddenAdFrame={src:"https://imasdk.googleapis.com/player/bridge",getAttribute(n){return this[n]||null;},getBoundingClientRect(){return {width:0,height:0};},checkVisibility(){return false;}};
  const shownAdFrame={...hiddenAdFrame,src:"https://s0.2mdn.net/creative/video/index.html",getBoundingClientRect(){return {width:300,height:250};},checkVisibility(){return true;}};
  const audioIframe={title:"Song",src:"https://embed.example/player/audio",getAttribute(n){return this[n]||null;},getBoundingClientRect(){return {width:300,height:40};},checkVisibility(){return true;}};
  const adUiBox={id:"",className:"videoAdUiActionCta",getBoundingClientRect(){return {width:400,height:200};},checkVisibility(){return true;}};
  let containers=[adUiBox];
  const hiddenIframe={title:"Player",src:"https://embed.example/player/hidden",getAttribute(n){return this[n]||null;},getBoundingClientRect(){return {width:0,height:0};},checkVisibility(){return false;}};
  const adIframe={title:"Advertisement",src:"https://embed.example/player/ad",getAttribute(n){return this[n]||null;},getBoundingClientRect(){return {width:640,height:360};},checkVisibility(){return true;}};
  const realIframe={title:"Player",src:"https://embed.example/player/real",getAttribute(n){return this[n]||null;},getBoundingClientRect(){return {width:640,height:360};},checkVisibility(){return true;}};
  const document={baseURI:"https://site.example/watch",documentElement:{},title:"Page",querySelector(){return null;},
    querySelectorAll(selector){
      if(selector==="video, audio")return [adTitleVideo,adSlotVideo,mainVideo,titleOnly,...ordinary];
      if(selector==="iframe")return [hiddenIframe,hiddenIframe,hiddenAdFrame,shownAdFrame,adIframe,realIframe,audioIframe];
      if(selector.includes('[class*="player"'))return containers;
      return [];
    },addEventListener(){}};
  class Observer{observe(){}}
  const context=vm.createContext({browser:{i18n:i18nApi(),runtime:{sendMessage(){return Promise.resolve({});},onMessage:event()}},
    URL,document,location:{href:"https://site.example/watch",origin:"https://site.example"},MutationObserver:Observer,PerformanceObserver:Observer,
    setTimeout,clearTimeout,setInterval(){return 1;},JSON,String,Number,Map,Set,WeakMap,WeakSet,Array,Object,Date,Math});
  loadI18n(context);
  vm.runInContext(source("content.js"),context,{filename:"content.js"});
  const found=JSON.parse(vm.runInContext("JSON.stringify(players())",context));
  assert.deepEqual(found[0].adSignals,["ad-title","request-host","ad-server"]);
  assert.deepEqual(found[1].adSignals,["player-identity","ad-container"]);
  assert.deepEqual(found[2].adSignals,[]);
  assert.deepEqual(found[3].adSignals,["ad-title"]);
  const offered=JSON.parse(vm.runInContext('JSON.stringify(((nodes,seen)=>nodes.map((node,index)=>offersMedia(node,seen[index])))(queryMediaRoots("video, audio"),players()))',context));
  assert.deepEqual(offered,[false,false,true,false,...ordinary.map(()=>true)],"an element titled only as an ad gets no button, a film in an ordinary wrapper does");
  assert.deepEqual(found.slice(4).map(player=>player.adSignals),ordinary.map(()=>[]),"an ordinary wrapper or film title is no sign of an ad");
  const collect=()=>JSON.parse(vm.runInContext("JSON.stringify(collectPlayerSignals())",context));
  const signals=collect();
  assert.equal(signals.containers,false,"ad UI containers do not count as a player container");
  assert.deepEqual(signals.embeds.map(e=>e.url),["https://embed.example/player/real","https://embed.example/player/audio"]);
  assert.deepEqual(signals.hiddenEmbeds,["https://embed.example/player/hidden"]);
  containers=[adUiBox,{...adUiBox,className:"ad-free-player"}];
  assert.equal(collect().containers,true,"a player named after having no ads is a player container");
});
