"use strict";
// Runs in the page world. Observe metadata the player has already consumed;
// never refetch, clone a response, read cookies, or retain video payloads.
(() => {
  const LIMIT = 512 * 1024;
  const capabilities={pageFetchConsumed:true,pageXhrConsumed:true,performanceResourceUrl:true,
    workerResponseBody:false,mseAppendBufferAncestry:false,responseCloning:false,drmBypass:false};
  let enabled = false;
  let installed = false;
  const originals = {};
  let wrappers = null;
  const seen = new Set();
  // Addresses HLS media playlists list: a WebVTT segment of a subtitle rendition is part of a
  // stream, not a subtitle file of its own.
  const playlistEntries = new Set();
  function rememberPlaylistEntries(text, base) {
    for (const raw of text.split(/\r?\n/)) {
      const line = raw.trim();
      if (!line || line.startsWith("#")) continue;
      try { playlistEntries.add(new URL(line, base).href); } catch (_) {}
      while (playlistEntries.size > 20000) playlistEntries.delete(playlistEntries.values().next().value);
    }
  }
  const send = window.postMessage.bind(window);
  // Tells this document's controls from other messages. Both the attribute and
  // messages are page-visible; the isolated script and worker enforce privacy.
  function controlToken() {
    try { return document.documentElement?.getAttribute?.("data-ssdownload-observer-token") || ""; }
    catch (_) { return ""; }
  }
  function control(event) {
    if (event.source !== window || event.data?.channel !== "ssdownload-observer-control") return;
    const expected = controlToken();
    if (!expected || typeof event.data.token !== "string" || event.data.token !== expected) return;
    const next=event.data.enabled === true, changed=next!==enabled;
    enabled = next;
    if (!enabled) seen.clear();
    setObserved(enabled);
    if (enabled) for (const media of document.querySelectorAll?.("video, audio") || []) observePlayer(media);
    if(changed) send({channel:"ssdownload-observer-ready",capabilities},"*");
  }
  // The address a player reads its blob source from. A page with several players requests all their
  // manifests at once, so neither the order nor the time of the requests tells which one an element plays.
  // video.js does: the player on the element's parent (or on the element itself) names the element it plays
  // in and the address behind its present source. An element it does not name, as an advertisement's laid
  // over the film, gets nothing.
  function observePlayer(media) {
    if (!enabled) return;
    try {
      const blob = media.currentSrc;
      if (!blob?.startsWith("blob:")) return;
      for (const owner of [media, media.parentElement]) {
        if (typeof owner?.player?.tech !== "function") continue;
        const tech = owner.player.tech(true);
        if (tech?.el?.() !== media) continue;
        const url = new URL(tech.currentSrc(), document.baseURI).href;
        if (/^https?:/.test(url) && url.length <= 16384) send({channel:"ssdownload-observed-player",blob,url}, "*");
        return;
      }
    } catch (_) { /* Page objects are untrusted. */ }
  }
  const playerChanged = event => observePlayer(event.target);
  function listen() {
    window.addEventListener("message", control);
    for (const name of ["loadstart", "loadedmetadata", "play"]) window.addEventListener(name, playerChanged, true);
  }
  listen();
  // document.open() drops the window's listeners and gives the document another root; without the
  // controls the page would keep the wrapped functions. Adding a listener twice changes nothing.
  new MutationObserver(listen).observe(document, {childList:true});
  // Thumbnails for the seek bar can have a manifest of their own. It is no media source, so instead of
  // relations it gets the one that says so: itself, as an image.
  function onlyImages(mpd) {
    const types=[];
    const visit=(node,parentType)=>{
      const type=node.getAttribute?.("mimeType") || node.getAttribute?.("contentType") || parentType;
      if(node.localName==="Representation") types.push(type);
      else for(const child of node.children) visit(child,type);
    };
    visit(mpd,"");
    return types.length>0 && types.every(type=>/^image(?:\/|$)/i.test(type));
  }
  function hlsRelations(text, base) {
    if(/^#EXT-X-IMAGES-ONLY\s*$/m.test(text)) return [{url:base,role:"image"}];
    const relations=[];
    let variant=false;
    for(const raw of text.split(/\r?\n/)) {
      const line=raw.trim();
      if(line.startsWith("#EXT-X-STREAM-INF:")) { variant=true; continue; }
      let role=null, uri=null;
      if(/^#EXT-X-MEDIA:/.test(line)) { role=/\bTYPE=AUDIO\b/i.test(line)?"audio":"variant"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":")+1))?.[1]; }
      else if(/^#EXT-X-I-FRAME-STREAM-INF:/.test(line)) { role="variant"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":")+1))?.[1]; }
      else if(/^#EXT-X-MAP:/.test(line)) { role="init"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":")+1))?.[1]; }
      else if(variant && line && !line.startsWith("#")) { role="variant"; uri=line; variant=false; }
      else if(line && !line.startsWith("#")) { role="segment"; uri=line; }
      if(uri) { const url=new URL(uri,base).href; if(/^https?:/.test(url) && url.length<=16384) relations.push({url,role}); }
      if(relations.length>=200) break;
    }
    return relations;
  }
  function dashRelations(text, base) {
    if(typeof DOMParser!=="function") return [];
    const xml=new DOMParser().parseFromString(text,"application/xml");
    if(xml.querySelector("parsererror") || !xml.documentElement || xml.documentElement.localName!=="MPD") return [];
    if(onlyImages(xml.documentElement)) return [{url:base,role:"image"}];
    const relations=[];
    const add=(value,parentBase,role)=>{
      if(!value || relations.length>=200) return;
      const url=new URL(value,parentBase).href;
      if(/^https?:/.test(url) && url.length<=16384) relations.push({url,role});
    };
    const walk=(node,parentBase,parentRole="variant")=>{
      let localBase=parentBase;
      const direct=[...node.children].find(child=>child.localName==="BaseURL");
      if(direct?.textContent?.trim()) { localBase=new URL(direct.textContent.trim(),parentBase).href; add(direct.textContent.trim(),parentBase,parentRole); }
      const content=`${node.getAttribute?.("contentType")||""} ${node.getAttribute?.("mimeType")||""}`;
      const role=/audio/i.test(content)?"audio":parentRole;
      for(const child of node.children) {
        if(child.localName==="BaseURL") continue;
        if(child.localName==="Initialization") add(child.getAttribute("sourceURL"),localBase,"init");
        else if(child.localName==="SegmentURL") add(child.getAttribute("media"),localBase,"segment");
        else {
          if(child.localName==="SegmentTemplate") { add(child.getAttribute("initialization"),localBase,"init"); add(child.getAttribute("media"),localBase,"segment"); }
          walk(child,localBase,role);
        }
        if(relations.length>=200) break;
      }
    };
    walk(xml.documentElement,base);
    return relations;
  }
  // A subtitle file the player loaded itself: players that draw their own captions add no
  // <track> element. Thumbnail sprites and HLS subtitle segments are WebVTT as well and are
  // not subtitles of their own.
  function subtitleFormat(text) {
    const head=text.slice(0,4096).replace(/^\uFEFF/,"");
    if(/^WEBVTT(?:[ \t]|\r?\n|$)/.test(head))
      return /X-TIMESTAMP-MAP=/i.test(head) || /#xywh=|^\S+\.(?:jpe?g|png|webp|gif)(?:[?#]\S*)?$/im.test(head) ? null : "vtt";
    return /^\s*\d+\r?\n\d{1,2}:\d{2}:\d{2},\d{3} --> /.test(head) ? "srt" : null;
  }
  // A response the page built itself has no address: its body is no file at the page's own.
  function observe(text, base, type="") {
    if (!enabled || typeof text !== "string" || !base) return;
    try {
      base = new URL(base, document.baseURI).href;
      if (!/^https?:/.test(base) || base.length>16384) return;
      const subtitle=subtitleFormat(text);
      if(subtitle) {
        if(playlistEntries.has(base)) return;
        const key=`subtitle\n${base}`;
        if(seen.has(key)) return;
        seen.add(key); while (seen.size > 64) seen.delete(seen.values().next().value);
        send({channel:"ssdownload-observed-subtitle",url:base,format:subtitle},"*");
        return;
      }
      if (text.length > LIMIT) return;
      const trimmed=text.trimStart();
      const named=/dash\+xml|\.mpd(?:$|[?#])/i.test(`${type} ${base}`);
      const kind=trimmed.startsWith("#EXTM3U")?"hls":/<(?:[\w.-]+:)?MPD(?:\s|>)/i.test(named?trimmed:trimmed.slice(0,2048))?"dash":null;
      if(!kind) return;
      if(kind==="hls") rememberPlaylistEntries(text,base);
      const raw=kind==="hls"?hlsRelations(text,base):dashRelations(text,base);
      const unique=new Map();
      for(const relation of raw) if(!unique.has(`${relation.role}\n${relation.url}`)) unique.set(`${relation.role}\n${relation.url}`,relation);
      const relations=[...unique.values()].slice(0,200);
      if(JSON.stringify(relations).length>32768) return;
      const key=JSON.stringify([base,relations]);
      if (seen.has(key)) return;
      seen.add(key); while (seen.size > 64) seen.delete(seen.values().next().value);
      send({channel:"ssdownload-observed-manifest",url:base,kind,relations,children:relations.filter(r=>r.role==="variant"||r.role==="audio").map(r=>r.url)}, "*");
    } catch (_) { /* Page metadata is untrusted. */ }
  }
  // The page's prototypes are patched only while the observer is enabled and are
  // restored the moment it is turned off: with detection off the page sees its own
  // Response and XMLHttpRequest exactly as it left them. Both wrappers lean on
  // observe()'s own enabled check, so an in-flight promise from before a disable
  // still reports nothing. A proxy keeps the name, the length and the native look of the
  // function behind it, so a page that inspects its own functions finds nothing changed.
  function looksLikeTextManifest(value) {
    const bytes = value instanceof Uint8Array
      ? value
      : ArrayBuffer.isView(value)
        ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
        : value instanceof ArrayBuffer
          ? new Uint8Array(value)
          : null;
    if (!bytes || !bytes.byteLength) return false;
    let offset = 0;
    if (bytes.byteLength >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) offset = 3;
    const end = Math.min(bytes.byteLength, offset + 256);
    while (offset < end && (bytes[offset] === 0x20 || bytes[offset] === 0x09 || bytes[offset] === 0x0a || bytes[offset] === 0x0d)) offset++;
    if (offset >= end) return false;
    const first = bytes[offset];
    if (first !== 0x23 && first !== 0x3c && first !== 0x57) return false;
    const head = new TextDecoder().decode(bytes.subarray(offset, end));
    return /^(?:#EXTM3U|<MPD(?:\s|>)|<\?xml\b|WEBVTT(?:[ \t]|\r?\n|$))/i.test(head);
  }
  function shouldDecodeBytes(value, type, url) {
    if (!value || !(value.byteLength <= LIMIT)) return false;
    if (/mpegurl|dash\+xml|\.(?:m3u8|mpd)(?:$|[?#])/i.test(`${type} ${url}`)) return true;
    return looksLikeTextManifest(value);
  }
  function observeBlob(blob, url, type) {
    if (!enabled || !url || !blob || typeof blob.arrayBuffer !== "function") return;
    if (!(blob.size > 0 && blob.size <= LIMIT)) return;
    const blobType = type || blob.type || "";
    // looksLikeTextManifest() reads no further than this, so an image is not copied as a whole.
    blob.slice(0, 259).arrayBuffer()
      .then(head => shouldDecodeBytes(head, blobType, url) ? blob.arrayBuffer() : null)
      .then(body => { if (body) observe(new TextDecoder().decode(body), url, blobType); })
      .catch(() => {});
  }
  function responseWrapper(method, original) {
    return new Proxy(original, {apply(target, response, args) {
      return Reflect.apply(target, response, args).then(value => {
        try {
          const type=response.headers.get("content-type") || "";
          if (method === "text") observe(value, response.url, type);
          else if (method === "blob") observeBlob(value, response.url, type);
          else if (shouldDecodeBytes(value, type, response.url)) observe(new TextDecoder().decode(value), response.url, type);
        } catch (_) {}
        return value;
      });
    }});
  }
  function sendWrapper(original) {
    return new Proxy(original, {apply(target, request, args) {
      const loaded = () => {
        try {
          const type=request.getResponseHeader("content-type") || "";
          if (!request.responseType || request.responseType === "text") observe(request.responseText, request.responseURL, type);
          else if (request.responseType === "blob") observeBlob(request.response, request.responseURL, type);
          else if (request.responseType === "arraybuffer" && shouldDecodeBytes(request.response, type, request.responseURL)) observe(new TextDecoder().decode(request.response), request.responseURL, type);
        } catch (_) {}
      };
      // Called on anything but a request, the function itself says so.
      try { request.addEventListener("load", loaded, {once:true}); } catch (_) {}
      return Reflect.apply(target, request, args);
    }});
  }
  function setObserved(next) {
    if (next === installed) return;
    if (!next && !wrappers) return;
    if (next) {
      wrappers = {};
      for (const method of ["text", "arrayBuffer", "bytes", "blob"]) {
        if (typeof Response.prototype[method] !== "function") continue;
        originals[method] = Response.prototype[method];
        wrappers[method] = responseWrapper(method, originals[method]);
        try { Response.prototype[method] = wrappers[method]; } catch (_) {}
      }
      originals.send = XMLHttpRequest.prototype.send;
      wrappers.send = sendWrapper(originals.send);
      try { XMLHttpRequest.prototype.send = wrappers.send; } catch (_) {}
      capabilities.pageFetchConsumed = ["text", "arrayBuffer", "bytes", "blob"].some(method => wrappers[method] && Response.prototype[method] === wrappers[method]);
      capabilities.pageXhrConsumed = XMLHttpRequest.prototype.send === wrappers.send;
      installed = true;
    } else {
      for (const method of Object.keys(wrappers)) {
        if (method === "send") continue;
        try { if (Response.prototype[method] === wrappers[method]) Response.prototype[method] = originals[method]; } catch (_) {}
      }
      try { if (XMLHttpRequest.prototype.send === wrappers.send) XMLHttpRequest.prototype.send = originals.send; } catch (_) {}
      wrappers = null;
      installed = false;
    }
  }
  send({channel:"ssdownload-observer-ready",capabilities}, "*");
})();
