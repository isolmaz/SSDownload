"use strict";

// These tests intentionally use only Node's built-in test runner. The Chrome
// extension must remain usable unpacked without an npm dependency tree, so a
// small browser/DOM double is preferable to a test-only UI framework here.
const assert = require("node:assert/strict");
const { webcrypto } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { i18nApi, loadI18n, tabsQuery } = require("./i18n-harness");

const extensionDir = path.resolve(__dirname, "..", "chromium");
const source = (name) => fs.readFileSync(path.join(extensionDir, name), "utf8");

function event() {
  const listeners = [];
  return { listeners, addListener(listener) { listeners.push(listener); } };
}

const nativeCapabilities={ok:true,result:{capabilities:{protocol:2,capability_version:3,site_entries:true,usage_modes:{video:true,file:true,audio:true},onboarding_version:1,settings_revision:1,source_refresh_jobs:[]}}};

// The keys Chrome's downloads.search and downloads.erase accept in a DownloadQuery; it throws on any other.
const DOWNLOAD_QUERY_KEYS = new Set(["query", "startedBefore", "startedAfter", "endedBefore", "endedAfter", "totalBytesGreater",
  "totalBytesLess", "filenameRegex", "urlRegex", "finalUrlRegex", "limit", "orderBy", "id", "url", "finalUrl", "filename", "danger",
  "mime", "startTime", "endTime", "state", "paused", "error", "exists"]);
function checkedDownloadQuery(query) {
  for (const key of Object.keys(query ?? {})) {
    if (!DOWNLOAD_QUERY_KEYS.has(key)) throw new TypeError(`Error at parameter 'query': Unexpected property: '${key}'.`);
  }
  return query ?? {};
}

// `downloadItems` is the browser's download list, shared by the workers a test restarts. An item the
// worker is told about through onCreated exists in the browser: the tests announce it by firing the
// listener, so the worker's first pause registers it. After that the doubles answer as Chrome 156 was
// measured to: pause needs a running download, resume needs a paused or resumable one (a running one it
// accepts and leaves alone), cancel leaves `paused` as it was, and a normal browser exit cancels a paused
// download while a crash leaves it interrupted and resumable (see the restart tests).
function backgroundHarness({ native = async request => request?.action?.type==="capabilities"?nativeCapabilities:({ ok: true, message: "Tamam" }), session = {}, local = {}, navigation, pageHtml, fetch: fetchImpl, alarmStore = new Map(), downloadItems = new Map(), browserLanguage = "tr", digestDelayMs = 0, tabUrl = "https://site.example/watch" } = {}) {
  const events = {
    headers: event(), beforeHeaders: event(), removed: event(), updated: event(), installed: event(), startup: event(),
    menu: event(), message: event(), activated: event(), alarm: event(), download: event(), suspend: event()
  };
  // The browser lists a download before it announces it.
  events.download.addListener = listener => events.download.listeners.push(item => {
    if (!downloadItems.has(item.id)) downloadItems.set(item.id, { id: item.id, state: item.state, paused: false, canResume: false });
    return listener(item);
  });
  const storage = { session: { ...session }, local: { ...local } };
  const logs = [];
  const nativeRequests = [];
  const actionCalls = [];
  const alarmCreates = [];
  const alarmClears = [];
  const tabMessages = [];
  const downloadCalls = [];
  // What a test makes the browser refuse: a download search, or the write that remembers a taken-over copy.
  const failures = { search: false, takeoverStore: false };
  // The taken-over downloads the worker still remembered at the moment it called the browser.
  const trackedAtCall = [];
  const noteDownloadCall = (method, id) => {
    downloadCalls.push({ method, id });
    trackedAtCall.push({ method, tracked: [...(storage.local.takeovers ?? [])].map(entry => entry.downloadId) });
  };
  const chromeItem = id => {
    const item = downloadItems.get(id);
    if (!item) throw new Error("Invalid downloadId");
    return item;
  };
  const menuEntries = [];
  const tabCreates = [];
  const timers = new Map();
  let nextTimer = 0;
  const browser = {
    i18n: i18nApi(browserLanguage),
    storage: {
      local: {
        async get(defaults) { return { ...defaults, ...storage.local }; },
        async set(value) {
          if (failures.takeoverStore && "takeovers" in value) throw new Error("QUOTA_BYTES quota exceeded");
          Object.assign(storage.local, value);
        }
      },
      session: {
        async get(keys) {
          if (Array.isArray(keys)) return Object.fromEntries(keys.map(key => [key, storage.session[key]]));
          return { ...keys, ...storage.session };
        },
        async set(value) { Object.assign(storage.session, value); }
      }
    },
    webRequest: { onHeadersReceived: events.headers, onBeforeSendHeaders: events.beforeHeaders },
    // An alarm outlives the worker: the store is shared by every worker a test restarts.
    alarms: {
      create(name, info) { alarmCreates.push({ name, info }); alarmStore.set(name, info); },
      async get(name) { return alarmStore.has(name) ? { name, ...alarmStore.get(name) } : undefined; },
      async clear(name) { alarmClears.push(name); return alarmStore.delete(name); },
      onAlarm: events.alarm
    },
    downloads: {
      onCreated: events.download,
      async pause(id) {
        noteDownloadCall("pause", id);
        const item = chromeItem(id);
        if (item.state !== "in_progress") throw new Error("Download must be in progress");
        item.paused = true;
        item.canResume = true;
      },
      async resume(id) {
        noteDownloadCall("resume", id);
        const item = chromeItem(id);
        if (item.state === "in_progress") { item.paused = false; return; }
        if (!(item.state === "interrupted" && item.canResume)) throw new Error("DownloadItem.canResume must be true");
        Object.assign(item, { state: "in_progress", paused: false });
      },
      async cancel(id) {
        noteDownloadCall("cancel", id);
        const item = chromeItem(id);
        if (item.state === "in_progress" || item.state === "interrupted") Object.assign(item, { state: "interrupted", canResume: false, error: "USER_CANCELED" });
      },
      async erase(query) {
        noteDownloadCall("erase", query.id);
        checkedDownloadQuery(query);
        return downloadItems.delete(query.id) ? [query.id] : [];
      },
      async search(query) {
        if (failures.search) throw new Error("The browser is busy");
        checkedDownloadQuery(query);
        return [...downloadItems.values()].filter(item => (query.id === undefined || item.id === query.id)).map(item => ({ ...item }));
      }
    },
    // Without a frame tree of its own, the tab holds only its top document.
    webNavigation: navigation ?? { async getFrame({ frameId }) { return frameId === 0 ? { frameId: 0, parentFrameId: -1, url: tabUrl } : null; } },
    permissions: {
      async contains() { return storage.granted === true; },
      async request() { storage.granted = true; return { granted: true }; }
    },
    cookies: {
      async getAllCookieStores() { return [{ id: "0", tabIds: [7] }]; },
      async getPartitionKey() { return { partitionKey: { topLevelSite: "https://site.example" } }; },
      async getAll() { return []; }
    },
    tabs: {
      onRemoved: events.removed, onUpdated: events.updated, onActivated: events.activated,
      // The worker asks the page for its own markup at the moment of a handoff; a tab that
      // cannot answer (a restarted worker, an about:blank frame) is the omitted field.
      async sendMessage(tabId, message, options) {
        if (message?.channel !== "ssdownload-background") return undefined;
        if (message.command !== "page-html") { tabMessages.push({ tabId, ...message, ...(options?.frameId === undefined ? {} : { frameId: options.frameId }) }); return undefined; }
        return typeof pageHtml === "function" ? pageHtml(message) : pageHtml === undefined ? undefined : { html: pageHtml };
      },
      query: tabsQuery([{ id: 7, url: "https://site.example/watch", active: true, incognito: false }]),
      async get(id) { return { id, url: tabUrl, cookieStoreId: "0" }; },
      async create(value) { tabCreates.push(value); return { id: 99, ...value }; }
    },
    runtime: {
      id: "test-extension", getURL(value = "") { return `chrome-extension://test-extension/${value}`; },
      getManifest() { return { version: "1.4.8" }; },
      lastError: null, onInstalled: events.installed, onStartup: events.startup, onMessage: events.message, onSuspend: events.suspend,
      async sendNativeMessage(_host, request) {
        nativeRequests.push(request);
        if (request?.action?.type === "log") logs.push(request.action.request.events);
        return native(request);
      }
    },
    action: {
      onClicked: event(),
      async setBadgeText(value) { actionCalls.push({ method: "setBadgeText", ...value }); },
      async setBadgeBackgroundColor(value) { actionCalls.push({ method: "setBadgeBackgroundColor", ...value }); },
      async setTitle(value) { actionCalls.push({ method: "setTitle", ...value }); }
    },
    contextMenus: { onClicked: events.menu, async removeAll() { menuEntries.length = 0; }, create(entry) { menuEntries.push(entry); } }
  };
  const scheduleTimer = (callback, delay) => { const id = ++nextTimer; timers.set(id, { callback, delay }); return id; };
  const cancelTimer = id => { timers.delete(id); };
  // The duplicate check of a context-menu add hashes on another thread; a delay makes the hashes finish late.
  const slowCrypto = { subtle: { digest: async (...args) => { await new Promise(resolve => setTimeout(resolve, digestDelayMs)); return webcrypto.subtle.digest(...args); } },
    randomUUID: () => webcrypto.randomUUID(), getRandomValues: array => webcrypto.getRandomValues(array) };
  const context = vm.createContext({ browser, URL, crypto: digestDelayMs ? slowCrypto : webcrypto, TextEncoder, TextDecoder, AbortController, Uint8Array, Promise, Map, Set, Array, Object, Number, String, RegExp, JSON, Error, Date, queueMicrotask, setTimeout: scheduleTimer, clearTimeout: cancelTimer, fetch: fetchImpl });
  loadI18n(context);
  for (const name of ["codes.js", "events.js", "background.js"]) vm.runInContext(source(name), context, { filename: name });
  // The context-menu adds the worker has finished with, whether it sent a request or recognised a repeat.
  vm.runInContext(`globalThis.__addsFinished = 0; { const decide = contextAdd; contextAdd = async (...args) => { try { return await decide(...args); } finally { globalThis.__addsFinished += 1; } }; }`, context);
  const addsFinished = () => vm.runInContext("globalThis.__addsFinished", context);
  // `publicState` and `hlsChildren` look at the worker's discovery records, also at those it only explains
  // to the user. What can be downloaded has to be offered by the lists of the popup and the menu.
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
}
function hlsChildren(text, base) { return hlsRelations(text,base).filter(item=>item.role==="variant"||item.role==="audio").map(item=>item.url); }`, context, { filename: "harness.js" });
  // Discovery state is read straight from the worker global: the popup that used
  // to expose it is gone, and the candidate list is only reachable through the
  // context menu and the native picker now.
  async function state(tabId) {
    const id = Number(tabId);
    // The worker reads a playlist itself only when the page has not described it for this long.
    runTimers(1500);
    return JSON.parse(await vm.runInContext(`(async () => { await sessionReady; await pruneFrames(${id}); await Promise.all([...manifestTasks].filter(([key]) => key.startsWith("${id}\\n")).map(([, task]) => task)); return JSON.stringify(publicState(${id})); })()`, context));
  }
  let linkClicks = 0;
  async function menu(menuItemId, info = {}) {
    if (menuItemId === "ssdownload-link") linkClicks += 1;
    const tab = info.tab || { id: 7, url: "https://site.example/watch" };
    events.menu.listeners.at(-1)({ menuItemId, pageUrl: tab.url, ...info.info }, tab);
    await settle();
  }
  // Context-menu handlers are fire-and-forget in the worker; tests need to wait
  // for the observable effect instead of guessing a tick count.
  async function waitFor(predicate, timeoutMs = 500) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      if (predicate()) return true;
      await new Promise(resolve => setImmediate(resolve));
      await settle();
    }
    if (predicate()) return true;
    throw new Error(`waitFor timed out after ${timeoutMs}ms: ${String(predicate)}`);
  }
  async function content(message, tabId = 7, frameId = 0, tabTitle, tabUrl) {
    message={...message,sources:message.sources?.map(s=>({...s,playerId:s.playerId||message.players?.find(p=>p.urls?.includes(s.url))?.id}))};
    const listener = events.message.listeners.at(-1);
    let reply = null;
    assert.equal(listener(message, { id: "test-extension", url: message.pageUrl || "https://site.example/watch", tab: { id: tabId, ...(tabTitle === undefined ? {} : { title: tabTitle }), ...(tabUrl === undefined ? {} : { url: tabUrl }) }, frameId }, value => { reply = value; }), true);
    for (let round = 0; round < 8; round += 1) {
      await Promise.resolve();
      await new Promise(resolve => setImmediate(resolve));
    }
    return reply;
  }
  function runTimers(delay) {
    for (const [id, entry] of [...timers]) if (delay === undefined || entry.delay === delay) { timers.delete(id); entry.callback(); }
  }
  // The worker settles asynchronously (persisted state load, menu rebuild,
  // serialized toggle chain); tests need a deterministic point past all of it.
  async function settle() {
    for (let round = 0; round < 8; round += 1) {
      // The session write trails a burst by a debounce; a settled worker has written it.
      runTimers(750);
      for (let index = 0; index < 8; index += 1) await Promise.resolve();
      await new Promise(resolve => setImmediate(resolve));
    }
  }
  return { events, storage, content, menu, state, waitFor, context, logs, timers, runTimers, settle, linkClicks: () => linkClicks, addsFinished, actionCalls, menuEntries, nativeRequests, alarmCreates, alarmClears, alarmStore, tabMessages, downloadItems, downloadCalls, trackedAtCall, failures, tabCreates, action: browser.action };
}

// The status line the worker last showed in the page.
const lastNotice = h => h.tabMessages.filter(message => message.command === "status").at(-1);
// The menu ID of a source by its place in the "Choose source" submenu.
const candidateEntry = (h, index) => h.menuEntries.filter(entry => entry.parentId === "ssdownload-candidates" && entry.type !== "separator")[index].id;

// The toolbar icon opens popup.html; its switch sends this message to the worker.
async function popupToggle(h) {
  const listener = h.events.message.listeners.at(-1);
  const value = h.storage.local.detectionEnabled === false;
  listener({ channel: "ssdownload-popup", command: "set-detection", value },
    { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, () => {});
  await h.settle();
}

test("network discovery keeps final resources, filters fragments, and accepts RFC 8187 language tags", async () => {
  const h = backgroundHarness();
  const headers = h.events.headers.listeners.at(-1);
  await headers({ tabId: 7, statusCode: 200, url: "https://cdn.example/video.m3u8?token=ok", responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }], frameId: 0 });
  await headers({ tabId: 7, statusCode: 200, url: "https://cdn.example/segment-0001.m4s", responseHeaders: [{ name: "content-type", value: "video/iso.segment" }], frameId: 0 });
  await headers({ tabId: 7, statusCode: 200, url: "https://cdn.example/video", responseHeaders: [{ name: "content-type", value: "video/mp4" }, { name: "content-disposition", value: "attachment; filename*=UTF-8'tr'video%20ad%C4%B1.mp4" }, { name: "content-length", value: "42" }], frameId: 0 });
  const state = await h.state(7);
  assert.equal(state.items.length, 2);
  assert.deepEqual(state.items.map(item => item.kind).sort(), ["hls", "video"]);
  assert.equal(state.items.find(item => item.kind === "video").filename, "video adı.mp4");
  assert.equal(state.items.find(item => item.kind === "video").size, 42);
});

test("content sources retain direct files but mark blob and WebRTC as non-downloadable", async () => {
  const h = backgroundHarness();
  await h.content({ channel: "ssdownload-content", event: "play", documentId:"doc",pageUrl:"https://site.example/watch",players:[{id:"p",urls:["https://media.example/movie.mp4"]}], sources: [
    { url: "https://media.example/movie.mp4", contentType: "video/mp4", kind: "url", pageUrl: "https://site.example/watch" },
    { url: "blob:https://site.example/abc", kind: "blob", pageUrl: "https://site.example/watch" },
    { url: "webrtc:https://site.example", kind: "webrtc", pageUrl: "https://site.example/watch" },
    { url: "https://files.example/archive.zip", kind: "file", filename: "archive.zip", pageUrl: "https://site.example/watch" },
    { url: `blob:${"x".repeat(16385)}`, kind: "blob", pageUrl: "https://site.example/watch" }
  ] });
  const state = await h.state(7);
  assert.equal(state.items.length, 4);
  assert.equal(state.items.find(item => item.kind === "blob").downloadable, false);
  assert.equal(state.items.find(item => item.kind === "webrtc").downloadable, false);
  assert.equal(state.items.find(item => item.kind === "file").filename, "archive.zip");
});

test("an about:blank frame cannot claim a cross-origin page URL", async () => {
  const h = backgroundHarness();
  const listener = h.events.message.listeners.at(-1);
  const message = {
    channel: "ssdownload-content", event: "scan", documentId: "blank",
    pageUrl: "https://attacker.example/watch",
    players: [{ id: "p", urls: ["https://cdn.attacker.example/movie.mp4"] }],
    sources: [{ url: "https://cdn.attacker.example/movie.mp4", contentType: "video/mp4", playerId: "p" }]
  };
  listener(message, { id: "test-extension", url: "about:blank", origin: "https://site.example",
    tab: { id: 7, title: "Site" }, frameId: 3 }, () => {});
  await h.settle();
  const frameUrl = harness => vm.runInContext('frames.get("7\\n3")?.url ?? null', harness.context);
  assert.equal(frameUrl(h), "https://site.example/", "a forged baseURI falls back to the browser-supplied origin");
  assert.equal((await h.state(7)).items.length, 1, "the frame and its player stay listed");

  const sameOrigin = backgroundHarness();
  sameOrigin.events.message.listeners.at(-1)({ ...message, documentId: "same", pageUrl: "https://site.example/frame" },
    { id: "test-extension", url: "about:blank", origin: "https://site.example",
      tab: { id: 7, title: "Site" }, frameId: 3 }, () => {});
  await sameOrigin.settle();
  assert.equal(frameUrl(sameOrigin), "https://site.example/frame", "a same-origin baseURI is the frame URL");
  const items = (await sameOrigin.state(7)).items;
  assert.equal(items.length, 1);
  assert.equal(items[0].url, "https://cdn.attacker.example/movie.mp4");
});

test("a sandboxed frame with an opaque origin takes its nearest http(s) ancestor as its page", async () => {
  const tree = { 3: { url: "about:srcdoc", parentFrameId: 2 }, 2: { url: "about:blank", parentFrameId: 0 }, 0: { url: "https://site.example/watch", parentFrameId: -1 } };
  const navigation = { async getFrame({ frameId }) { return tree[frameId] ?? null; } };
  const message = {
    channel: "ssdownload-content", event: "scan", documentId: "sandboxed",
    pageUrl: "https://attacker.example/watch",
    players: [{ id: "p", urls: ["https://cdn.example/movie.mp4"] }],
    sources: [{ url: "https://cdn.example/movie.mp4", contentType: "video/mp4", playerId: "p" }]
  };
  const sender = { id: "test-extension", url: "about:srcdoc", origin: "null", tab: { id: 7, title: "Site" }, frameId: 3 };
  const h = backgroundHarness({ navigation });
  h.events.message.listeners.at(-1)(message, sender, () => {});
  await h.settle();
  assert.equal(vm.runInContext('frames.get("7\\n3")?.url ?? null', h.context), "https://site.example/watch",
    "the browser's frame tree, not the page's claim, names the page");
  assert.equal((await h.state(7)).items.length, 1);

  const orphan = backgroundHarness({ navigation: { async getFrame() { return { url: "about:srcdoc", parentFrameId: -1 }; } } });
  orphan.events.message.listeners.at(-1)(message, sender, () => {});
  await orphan.settle();
  assert.equal(vm.runInContext('frames.get("7\\n3")?.url ?? null', orphan.context), null, "without an http(s) ancestor the frame has no identity");
  assert.equal((await orphan.state(7)).items.length, 0);
});

test("page-declared HLS is listed but not fetched until the browser has observed it", async () => {
  const calls = [];
  const page = backgroundHarness({ fetch: async url => { calls.push(url); return { ok: true, body: null }; } });
  const hls = "https://attacker.example/playlist.m3u8";
  await page.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://attacker.example/watch",
    players: [{ id: "p", urls: [hls] }], sources: [{ url: hls, contentType: "application/vnd.apple.mpegurl", playerId: "p" }] });
  await page.settle();
  assert.equal((await page.state(7)).items.length, 1, "the source is still visible");
  assert.deepEqual(calls, [], "a page-declared type/src pair must not trigger a service-worker fetch");

  const observed = backgroundHarness({ fetch: async url => { calls.push(url); return { ok: true, body: null }; } });
  await observed.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "d", statusCode: 200, url: hls,
    responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  await observed.state(7);
  assert.deepEqual(calls, [hls], "a browser-observed manifest still prefetches its relations");
});

test("a page-reported HLS source joined to a browser-observed request is prefetched", async () => {
  const calls = [];
  const h = backgroundHarness({ fetch: async url => { calls.push(url); return { ok: true, body: null }; } });
  await h.state(7);
  const url = "https://cdn.example/list/opaque";
  const pageUrl = "https://player.example/watch";
  await h.events.beforeHeaders.listeners[0]({ tabId: 7, requestId: "r1", frameId: 0, documentId: "doc", url,
    requestHeaders: [{ name: "Accept", value: "*/*" }] });
  h.events.message.listeners.at(-1)({ channel: "ssdownload-content", event: "scan", documentId: "doc", pageUrl,
    players: [{ id: "p", urls: [url] }], sources: [{ url, contentType: "application/vnd.apple.mpegurl", playerId: "p" }] },
  { id: "test-extension", tab: { id: 7 }, frameId: 0, documentId: "doc", url: pageUrl }, () => {});
  await h.settle();
  const item = (await h.state(7)).items.find(entry => entry.url === url);
  assert.equal(item?.source, "page", "the source comes from the page, not from a webRequest record");
  assert.ok(item.requestContext, "the source is joined to the request the browser observed");
  assert.deepEqual(calls, [url]);
});

test("the toolbar switch flips discovery, persists it, and keeps the badge in step", async () => {
  const h = backgroundHarness();
  await h.settle();
  const last = (method) => h.actionCalls.filter(call => call.method === method).at(-1);
  assert.equal(last("setBadgeText").text, "AÇIK");
  assert.equal(last("setBadgeBackgroundColor").color, "#16803a");
  assert.match(last("setTitle").title, /açık - ayarlar için tıklayın/);

  await h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: "https://files.example/one.pdf", kind: "file" }] });
  assert.equal((await h.state(7)).items.length, 1);

  await popupToggle(h); await popupToggle(h); await popupToggle(h);
  assert.equal(h.storage.local.detectionEnabled, false);
  assert.equal(last("setBadgeText").text, "KAPALI");
  assert.equal(last("setBadgeBackgroundColor").color, "#5f6368");
  assert.match(last("setTitle").title, /kapalı/);

  await h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: "https://files.example/two.pdf", kind: "file" }] });
  assert.equal((await h.state(7)).items.length, 0);
});

test("the toolbar switch refuses context menu submissions while off", async () => {
  const h = backgroundHarness();
  await h.settle();
  await popupToggle(h);
  await h.settle();
  h.events.menu.listeners.at(-1)(
    { menuItemId: "ssdownload-link", linkUrl: "https://files.example/x.zip", pageUrl: "https://site.example/watch" },
    { id: 7, url: "https://site.example/watch" }
  );
  await h.settle();
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 0);
});

test("the player affordance hands the observed candidate to the native picker", async () => {
  const h = backgroundHarness();
  const players = [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players, sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] });
  await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p1", documentId: "d", pageUrl: "https://site.example/watch", players, sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "the affordance must open the picker through the native wire");
  assert.equal(handoff.version, 2);
  assert.equal(typeof handoff.action.launch_id, "string");
  assert.ok(handoff.action.launch_id.length > 0 && handoff.action.launch_id.length <= 128);
  assert.equal(handoff.action.session_consent, false);
  assert.equal(handoff.action.request.url, "https://cdn.example/master.m3u8");
  assert.equal(handoff.action.request.kind, "video");
  assert.equal(handoff.action.request.page_url, "https://site.example/watch");
  assert.equal(handoff.action.request.filename, "Film", "an explicit observed title still suggests the name");
  assert.equal(handoff.action.request.request_id, undefined, "the desktop assigns the queue key");
});

test("a captured media address never becomes the handed-over file name", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const address = "https://cdn.example/videoplayback?itag=18";
  const players = [{ id: "p1", urls: [address], active: true }];
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, statusCode: 200, url: address, responseHeaders: [{ name: "content-type", value: "video/mp4" }, { name: "content-length", value: "42" }] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [{ url: address, contentType: "video/mp4", playerId: "p1" }] });
  await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p1", documentId: "d", pageUrl, players, sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "the player must reach the picker");
  assert.equal(handoff.action.request.url, address);
  assert.ok(!String(handoff.action.request.filename || "").includes("videoplayback"), "the address must never become the file name; an untitled player leaves the desktop's own placeholder");
});

// What a media handoff suggests as the file name. The messages follow the content script's: the
// scan carries the page title, the tile's own message does not.
async function suggestedName({ pageUrl = "https://clips.example/watch", pageTitle, tabTitle, siteNames = [] }) {
  const h = backgroundHarness();
  const manifest = "https://cdn.example/master.m3u8";
  const page = { channel: "ssdownload-content", documentId: "d", pageUrl, siteNames, players: [{ id: "p1", title: pageTitle, urls: [manifest], active: true }],
    sources: [{ url: manifest, contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] };
  await h.content({ ...page, event: "scan", pageTitle }, 7, 0, tabTitle);
  await h.content({ ...page, event: "download-video", mediaKind: "video", playerId: "p1" }, 7, 0, tabTitle);
  return h.nativeRequests.find(request => request?.action?.type === "browser_media").action.request.filename;
}

test("a title that only names the site is not handed over as the file name", async () => {
  assert.equal(await suggestedName({ pageTitle: "Clips", tabTitle: "Clips" }), null, "the host's own label");
  assert.equal(await suggestedName({ pageTitle: "Clips", tabTitle: " CLIPS " }), null, "case and spacing do not make it a title");
  assert.equal(await suggestedName({ pageUrl: "https://watch.example/v/1", pageTitle: "Moviehub", tabTitle: "Moviehub", siteNames: ["Moviehub"] }), null,
    "the name the document declares for its site");
  assert.equal(await suggestedName({ pageTitle: "", tabTitle: "" }), null, "an untitled player leaves the desktop's own placeholder, not 'Video'");
});

test("a title that names the content is still handed over as the file name", async () => {
  assert.equal(await suggestedName({ pageTitle: "A Film - Clips", tabTitle: "A Film - Clips" }), "A Film - Clips", "the site may end a title");
  assert.equal(await suggestedName({ pageTitle: "Clips", tabTitle: "A Film (2011)" }), "A Film (2011)", "a site-only page title yields to the tab's title");
  assert.equal(await suggestedName({ pageUrl: "https://watch.example/v/1", pageTitle: "Moviehub 2", tabTitle: "Moviehub 2", siteNames: ["Moviehub"] }), "Moviehub 2");
});

test("a placeholder of the extension, in any of its languages, is not handed over as the file name", async () => {
  const catalog = vm.createContext({});
  loadI18n(catalog);
  const messages = JSON.parse(vm.runInContext("JSON.stringify(SSDownloadI18n.MESSAGES)", catalog));
  const placeholders = Object.values(messages).flatMap(language => [language.videoTitleFallback, language.playerTitleFallback.replace("{0}", "3"), language.embedTitleFallback]);
  assert.equal(placeholders.length, Object.keys(messages).length * 3, "three placeholder titles for every language the catalog ships");
  assert.ok(placeholders.includes("Vídeo 3") && placeholders.includes("فيديو"));
  for (const title of placeholders) assert.equal(await suggestedName({ pageTitle: title, tabTitle: title }), null, title);
  assert.equal(await suggestedName({ pageTitle: "Video Game Night", tabTitle: "Video Game Night" }), "Video Game Night", "a title that only starts with a placeholder's word");
});

test("a page with no title reports none, whatever the language, so no placeholder reaches the file name", async () => {
  const ready = { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true };
  for (const browserLanguage of ["es", "pt", "fr", "ar", "tr", "de", "en", "id", "ro", "zh", "pl", "uk"]) {
    const h = contentHarness({ browserLanguage, reply: ready });
    await vm.runInContext("refreshUsageModes()", h.context);
    const scans = h.sent.filter(message => message.event === "scan");
    assert.ok(scans.length > 0, browserLanguage);
    assert.deepEqual(scans.map(message => message.pageTitle), scans.map(() => ""), browserLanguage);
  }
  const titled = contentHarness({ reply: ready, nodes: { 'meta[property="og:title"]': [{ content: "Shared Film" }] } });
  titled.document.title = "Tab Film";
  assert.equal(vm.runInContext("pageTitle()", titled.context), "Shared Film", "the title the page shares wins");
  const plain = contentHarness({ reply: ready });
  plain.document.title = "Tab Film";
  assert.equal(vm.runInContext("pageTitle()", plain.context), "Tab Film");
});

test("a leading unread count does not hide that a title only names the site", async () => {
  assert.equal(await suggestedName({ pageTitle: "(3) Clips", tabTitle: "(3) Clips" }), null);
  assert.equal(await suggestedName({ pageUrl: "https://watch.example/v/1", pageTitle: "(12) Moviehub", tabTitle: "(12) Moviehub", siteNames: ["Moviehub"] }), null);
  assert.equal(await suggestedName({ pageTitle: "(3) A Film (2011)", tabTitle: "(3) A Film (2011)" }), "(3) A Film (2011)", "a title that names the content is not rewritten");
  assert.equal(await suggestedName({ pageTitle: "(1917)", tabTitle: "(1917)" }), "(1917)", "a number that is the whole title is no count");
});

test("no site name is built into the rules for a title", async () => {
  assert.equal(await suggestedName({ pageTitle: "YouTube", tabTitle: "YouTube" }), "YouTube", "a title that is not the label of the page's address names content");
  assert.equal(await suggestedName({ pageUrl: "https://www.youtube.com/watch?v=abc", pageTitle: "YouTube", tabTitle: "YouTube" }), null, "the label of the page's own address is the site");
});

test("untitled players are told apart by number in every language", async () => {
  const h = backgroundHarness({ browserLanguage: "es" });
  const [one, two] = ["https://cdn.example/one.m3u8", "https://cdn.example/two.m3u8"];
  const page = { channel: "ssdownload-content", documentId: "d", pageUrl: "https://clips.example/watch", pageTitle: "",
    players: [{ id: "1", title: "", urls: [one], active: true }, { id: "2", title: "", urls: [two], active: true }],
    sources: [one, two].map((url, index) => ({ url, contentType: "application/vnd.apple.mpegurl", playerId: String(index + 1) })) };
  await h.content({ ...page, event: "scan" }, 7, 0, "");
  assert.deepEqual((await h.state(7)).videos.map(video => video.title).sort(), ["Vídeo 1", "Vídeo 2"]);
});

test("without a record of the top document the tab title is judged against the tab's address", async () => {
  const send = async tabTitle => {
    const h = backgroundHarness();
    const manifest = "https://cdn.example/master.m3u8";
    const frame = { channel: "ssdownload-content", documentId: "frame", pageUrl: "https://player.example/embed", pageTitle: "MobiPlayer",
      players: [{ id: "p1", urls: [manifest], active: true }], sources: [{ url: manifest, contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] };
    await h.content({ ...frame, event: "scan" }, 7, 2, tabTitle, "https://clips.example/");
    await h.content({ ...frame, event: "download-video", mediaKind: "video", playerId: "p1" }, 7, 2, tabTitle, "https://clips.example/");
    return h.nativeRequests.find(request => request?.action?.type === "browser_media").action.request.filename;
  };
  assert.equal(await send("Clips"), null);
  assert.equal(await send("A Film (2011)"), "A Film (2011)");
});

test("a tab title that only names the top document's site is not handed over for a player in a frame", async () => {
  const send = async tabTitle => {
    const h = backgroundHarness();
    const manifest = "https://cdn.example/master.m3u8";
    await h.content({ channel: "ssdownload-content", event: "scan", documentId: "top", pageUrl: "https://clips.example/", pageTitle: tabTitle, players: [], sources: [] }, 7, 0, tabTitle);
    const frame = { channel: "ssdownload-content", documentId: "frame", pageUrl: "https://player.example/embed", pageTitle: "MobiPlayer",
      players: [{ id: "p1", urls: [manifest], active: true }], sources: [{ url: manifest, contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] };
    await h.content({ ...frame, event: "scan" }, 7, 2, tabTitle);
    await h.content({ ...frame, event: "download-video", mediaKind: "video", playerId: "p1" }, 7, 2, tabTitle);
    return h.nativeRequests.find(request => request?.action?.type === "browser_media").action.request.filename;
  };
  assert.equal(await send("Clips"), null);
  assert.equal(await send("A Film (2011)"), "A Film (2011)");
});

test("a page handoff does not suggest a title that only names the site", async () => {
  const send = async title => {
    const h = backgroundHarness();
    const message = { channel: "ssdownload-content", documentId: "d", pageUrl: "https://watch.example/film/sample", pageTitle: title, siteNames: ["Moviehub"], players: [], sources: [],
      playerSignals: { embeds: [], containers: true, playerScripts: true } };
    await h.content({ ...message, event: "scan" }, 7, 0, title);
    await h.content({ ...message, event: "download-page", mediaKind: "video" }, 7, 0, title);
    return h.nativeRequests.find(request => request?.action?.type === "browser_media").action.request.filename;
  };
  assert.equal(await send("Moviehub"), null);
  assert.equal(await send("Beastly (2011)"), "Beastly (2011)");
});

test("with several players a player title that only names the site is not suggested either", async () => {
  const h = backgroundHarness();
  const [one, two] = ["https://cdn.example/one.m3u8", "https://cdn.example/two.m3u8"];
  const page = { channel: "ssdownload-content", documentId: "d", pageUrl: "https://clips.example/watch",
    players: [{ id: "p1", title: "Clips", urls: [one], active: true }, { id: "p2", title: "A Film (2011)", urls: [two], active: true }],
    sources: [one, two].map((url, index) => ({ url, contentType: "application/vnd.apple.mpegurl", playerId: `p${index + 1}` })) };
  await h.content({ ...page, event: "scan" }, 7, 0, "Clips - Home");
  const names = [];
  for (const playerId of ["p1", "p2"]) {
    await h.content({ ...page, event: "download-video", mediaKind: "video", playerId }, 7, 0, "Clips - Home");
    names.push(h.nativeRequests.filter(request => request?.action?.type === "browser_media").at(-1).action.request.filename);
  }
  assert.deepEqual(names, [null, "A Film (2011)"]);
});

test("the site names a page reports are bounded strings", async () => {
  const h = backgroundHarness();
  const scan = siteNames => h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", siteNames, players: [], sources: [] });
  const kept = () => JSON.parse(vm.runInContext('JSON.stringify(frames.get("7\\n0").siteNames)', h.context));
  await scan(["a".repeat(500), 7, null, "b", "c", "d", "e"]);
  assert.deepEqual(kept().map(name => name.length), [120, 1, 1, 1]);
  await scan("Clips");
  assert.deepEqual(kept(), []);
});

test("a blob player with one observed manifest hands that manifest, never its blob address", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://www.youtube.com/watch?v=abc";
  const blob = "blob:https://www.youtube.com/0000";
  const players = [{ id: "movie_player", title: "Film", urls: [blob], active: true }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [{ url: blob, kind: "blob" }] });
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "d", statusCode: 200, url: "https://cdn.example/master.m3u8", responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "movie_player", documentId: "d", pageUrl, players, sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "the blob player must reach the picker");
  assert.equal(handoff.action.request.url, "https://cdn.example/master.m3u8", "the inferred manifest is the acted-on player's own source");
  assert.ok(!String(handoff.action.request.url).startsWith("blob:"), "a blob address is never a desktop URL");
  assert.deepEqual(JSON.parse(JSON.stringify(handoff.action.request.source_identity)), { video_id: "0:d:movie_player", frame_id: 0, document_id: "d", page_url: pageUrl });
  assert.equal(reply.ok, true);
});

test("the video context entry on a blob player falls back to the page and its one observed source", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://www.youtube.com/watch?v=abc";
  const blob = "blob:https://www.youtube.com/0000";
  const players = [{ id: "movie_player", title: "Film", urls: [blob], active: true }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [{ url: blob, kind: "blob" }] });
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "d", statusCode: 200, url: "https://cdn.example/master.m3u8", responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  await h.menu("ssdownload-video", { tab: { id: 7, url: pageUrl }, info: { srcUrl: blob } });
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/master.m3u8", "the blob address must not end the lookup before the page is tried");
});

test("an unresolved blob player hands its page address, never its blob or another player's stream", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://www.youtube.com/watch?v=abc";
  const blob = "blob:https://www.youtube.com/0000";
  const players = [
    { id: "movie_player", title: "Film", urls: [blob], active: true },
    { id: "side", title: "Önerilen", urls: ["https://cdn.example/related.mp4"], active: true }
  ];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players,
    sources: [{ url: blob, kind: "blob" }, { url: "https://cdn.example/related.mp4", contentType: "video/mp4", playerId: "side" }] });
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "movie_player", documentId: "d", pageUrl, players, sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "an unresolved player still reaches the picker through its own page address");
  assert.equal(handoff.action.request.url, pageUrl);
  assert.equal(handoff.action.request.page_url, pageUrl);
  assert.notEqual(handoff.action.request.url, "https://cdn.example/related.mp4", "the other player's stream is never substituted");
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 0, "the handoff opens the picker instead of submitting");
  assert.equal(reply.ok, true);
});

test("the video entry on a blob player inside a frame hands over that frame's page, not the top page", async () => {
  const h = backgroundHarness();
  const topUrl = "https://site.example/watch", frameUrl = "https://player.example/embed/1", blob = "blob:https://player.example/inner";
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "dt", pageUrl: topUrl,
    players: [{ id: "main", title: "Ana film", urls: ["blob:https://site.example/top"], active: true }], sources: [] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "df", pageUrl: frameUrl,
    players: [{ id: "inner", title: "Gömülü film", urls: [blob], active: true }], sources: [] }, 7, 2);
  await h.menu("ssdownload-video", { tab: { id: 7, url: topUrl }, info: { srcUrl: blob, frameUrl, pageUrl: topUrl } });
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, frameUrl, "the frame that holds the player is the source");
  assert.deepEqual(JSON.parse(JSON.stringify(handoff.action.request.source_identity)), { video_id: "2:df:inner", frame_id: 2, document_id: "df", page_url: frameUrl });
});

// The media handoff of an unresolved blob player in frame 2 of a tab: the frame's page is the source.
async function framePlayerHandoff({ tabUrl = "https://clips.example/watch/7", frameId = 2, frameUrl = "https://player.example/embed/frame.html", lookup, others = [], observed = [] } = {}) {
  const h = backgroundHarness({ tabUrl });
  if (lookup) vm.runInContext("browser.tabs.get = async () => { throw new Error('The tab is gone'); }", h.context);
  // What the tab's other frames report before the click: [frameId, message] pairs.
  for (const [otherFrame, other] of others) await h.content({ channel: "ssdownload-content", event: "scan", players: [], sources: [], ...other }, 7, otherFrame);
  // Media the network showed in a frame that reported no player: [frameId, address] pairs.
  for (const [observedFrame, url] of observed) await h.events.headers.listeners[0]({ tabId: 7, frameId: observedFrame, statusCode: 200, url, responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  const message = { channel: "ssdownload-content", documentId: "df", pageUrl: frameUrl, pageTitle: "",
    players: [{ id: "inner", title: "", urls: ["blob:https://player.example/inner"], active: true }], sources: [] };
  await h.content({ ...message, event: "scan" }, 7, frameId);
  await h.content({ ...message, event: "download-video", mediaKind: "video", playerId: "inner" }, 7, frameId);
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "the player reaches the picker");
  return handoff.action.request;
}

test("a source in a frame is handed over with the tab's address beside the frame's", async () => {
  const request = await framePlayerHandoff();
  assert.equal(request.url, "https://player.example/embed/frame.html");
  assert.equal(request.page_url, "https://player.example/embed/frame.html");
  assert.equal(request.top_page_url, "https://clips.example/watch/7");
});

test("a source that is not in a frame, or whose frame is the tab's page, names no other page", async () => {
  const topLevel = await framePlayerHandoff({ frameId: 0, frameUrl: "https://clips.example/watch/7", tabUrl: "https://clips.example/watch/7?list=1" });
  assert.equal(topLevel.url, "https://clips.example/watch/7");
  assert.ok(!("top_page_url" in topLevel), "the top document is the tab's page, whatever the tab says");
  const same = await framePlayerHandoff({ tabUrl: "https://player.example/embed/frame.html" });
  assert.ok(!("top_page_url" in same), "a frame at the tab's own address names nothing else");
});

test("the tab's address is sent only when the frame is the one frame of the tab that holds a player or an embed", async () => {
  const frame = "https://player.example/embed/frame.html", top = "https://clips.example/watch/7";
  const topLists = embeds => [0, { documentId: "dt", pageUrl: top, playerSignals: { embeds, containers: false, playerScripts: false } }];
  const sent = async (others, observed) => "top_page_url" in await framePlayerHandoff({ others, observed });
  assert.equal(await sent([]), true, "no other frame is known");
  assert.equal(await sent([topLists([{ url: frame, title: "" }])]), true, "the page lists this frame as its only embed");
  assert.equal(await sent([topLists([{ url: frame, title: "" }, { url: "https://video.example/embed/9", title: "" }])]), false, "the page lists another embed too");
  assert.equal(await sent([[3, { documentId: "do", pageUrl: "https://other.example/embed/x", players: [{ id: "p", urls: ["blob:https://other.example/p"], active: true }] }]]), false, "another frame holds a player");
  assert.equal(await sent([], [[3, "https://cdn.example/a.m3u8"]]), false, "the network showed media in another frame");
  assert.equal(await sent([topLists([{ url: frame, title: "" }]), [3, { documentId: "do", pageUrl: "https://other.example/embed/x", players: [{ id: "p", urls: ["blob:https://other.example/p"], active: true }] }]]), false, "the page lists this frame and another frame holds a player");
});

const otherFrameSent = async other => "top_page_url" in await framePlayerHandoff({ others: [[3, { documentId: "do", pageUrl: "https://v.example/v/abc", ...other }]] });
const playerSignalled = { containers: true, embeds: [], playerScripts: false };

test("the tab's address is not sent when another frame carries only a player signal", async () => {
  assert.equal(await otherFrameSent({ playerSignals: playerSignalled }), false, "a frame with a player container and no media element");
  assert.equal(await otherFrameSent({}), true, "a frame with no signal at all stays silent");
  assert.equal("top_page_url" in await framePlayerHandoff({ others: [[0, { documentId: "dt", pageUrl: "https://clips.example/watch/7", playerSignals: playerSignalled }]] }), true, "a player signal in the top document itself is no other frame");
});

test("the tab's address is not sent when another frame holds a video that has no source and was not played", async () => {
  assert.equal(await otherFrameSent({ players: [{ id: "idle", title: "", urls: [], active: false }], playerSignals: playerSignalled }), false);
});

test("the tab's address is still sent when the only other document just lists this frame as its embed", async () => {
  const parent = [1, { documentId: "dp", pageUrl: "https://host.example/outer", playerSignals: { containers: false, playerScripts: false, embeds: [{ url: "https://player.example/embed/frame.html", title: "" }] } }];
  assert.equal("top_page_url" in await framePlayerHandoff({ others: [parent] }), true);
});

test("the tab's address is left out when the tab cannot give an http(s) one", async () => {
  for (const tabUrl of ["chrome://newtab/", null, "not an address"]) {
    const request = await framePlayerHandoff({ tabUrl });
    assert.ok(!("top_page_url" in request), String(tabUrl));
    assert.equal(request.url, "https://player.example/embed/frame.html", "the handoff itself goes ahead");
  }
  const lost = await framePlayerHandoff({ lookup: "fails" });
  assert.ok(!("top_page_url" in lost), "a tab that cannot be read");
  assert.equal(lost.url, "https://player.example/embed/frame.html");
});

test("only the host of the tab's address is kept with a frame", async () => {
  const h = backgroundHarness();
  const message = { channel: "ssdownload-content", event: "scan", documentId: "df", pageUrl: "https://player.example/embed/frame.html", players: [], sources: [] };
  await h.content(message, 7, 2, "A Film", "https://clips.example/private/watch?token=SECRET-TOKEN#part");
  const kept = JSON.stringify(JSON.parse(vm.runInContext('JSON.stringify(frames.get("7\\n2"))', h.context)));
  assert.equal(JSON.parse(kept).tabHost, "clips.example");
  assert.ok(!("tabUrl" in JSON.parse(kept)));
  await h.settle();
  const saved = JSON.stringify(h.storage.session.discovery?.frames ?? null);
  assert.ok(saved.includes('"tabHost":"clips.example"'), "the saved frame holds the host");
  for (const part of ["SECRET-TOKEN", "/private/", "#part"]) {
    assert.ok(!kept.includes(part) && !saved.includes(part), part);
  }
});

test("two unresolved blob players on one page are told apart only by an explicit submenu choice", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const players = [
    { id: "first", title: "Birinci film", urls: ["blob:https://site.example/a"], active: true },
    { id: "second", title: "İkinci film", urls: ["blob:https://site.example/b"], active: true }
  ];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [] });
  await h.menu("ssdownload-video", { info: { srcUrl: "blob:https://site.example/b" } });
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0, "neither player is picked silently");
  assert.match(lastNotice(h).message, /Kaynak seç menüsünden/);
  h.runTimers(250);
  await h.settle();
  await h.menu(candidateEntry(h, 1));
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.source_identity.video_id, "0:d:second", "the explicit choice hands over that player");
});

test("a blob player with several observed roots never gets an arbitrary one", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const players = [{ id: "p", title: "Film", urls: ["blob:https://site.example/main"], active: true }];
  await h.content({ channel: "ssdownload-content", event: "play", documentId: "d", pageUrl, players, sources: [] });
  for (const name of ["one", "two"]) await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "d", statusCode: 200, url: `https://cdn.example/${name}.m3u8`, responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p", documentId: "d", pageUrl, players, sources: [] });
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0, "an ambiguous player must not have one root chosen for it");
  assert.match(String(reply.error), /Kaynak seç menüsünden/);
  h.runTimers(250);
  await h.settle();
  assert.equal(h.menuEntries.filter(entry => entry.parentId === "ssdownload-candidates").length, 2, "both roots stay reachable through the submenu");
  await h.menu(candidateEntry(h, 0));
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(["https://cdn.example/one.m3u8", "https://cdn.example/two.m3u8"].includes(handoff.action.request.url), "the explicit choice hands over that exact root");
});

test("a preview player is refused implicitly and reachable only by explicit choice", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/";
  const players = [{ id: "preview", title: "Tanıtım", urls: ["https://cdn.example/highlight.mp4"], active: true, loop: true, muted: true, userActivated: false }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players,
    sources: [{ url: "https://cdn.example/highlight.mp4", contentType: "video/mp4", playerId: "preview" }] });
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "preview", documentId: "d", pageUrl, players, sources: [] });
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0, "a preview never reaches the picker implicitly");
  assert.match(String(reply.error), /Kaynak seç menüsünden/);
  h.runTimers(250);
  await h.settle();
  await h.menu(candidateEntry(h, 0));
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/highlight.mp4", "the submenu is the explicit way to that preview");
});

test("a blocked player document refuses the affordance with its own reason", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://frame.example/iframe";
  const players = [{ id: "p", title: "Bölüm", urls: ["blob:https://frame.example/main"], active: true }];
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 2, type: "sub_frame", documentId: "d", statusCode: 403, url: pageUrl, responseHeaders: [] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [] }, 7, 2);
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p", documentId: "d", pageUrl, players, sources: [] }, 7, 2);
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0, "a page that answered 403 is never handed over");
  assert.match(String(reply.error), /HTTP 403/);
});

test("the audio affordance keeps its requested kind on a blob player handoff", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const players = [{ id: "p", title: "Film", urls: ["blob:https://site.example/main"], active: true }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, players, sources: [] });
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "d", statusCode: 200, url: "https://cdn.example/master.m3u8", responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  const reply = await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "audio", playerId: "p", documentId: "d", pageUrl, players, sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "the audio affordance opens the same native picker");
  assert.equal(handoff.action.request.url, "https://cdn.example/master.m3u8");
  assert.equal(handoff.action.request.kind, "audio", "the picker must not open a video request for an audio affordance");
  assert.equal(reply.ok, true);
});

test("a renewed source address gets a fresh launch identity", async () => {
  const h = backgroundHarness();
  const open = async urls => {
    await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p1", documentId: "d",
      pageUrl: "https://site.example/watch", players: [{ id: "p1", title: "Film", urls, active: true }], sources: [] });
    return h.nativeRequests.filter(request => request?.action?.type === "browser_media").at(-1);
  };
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/a.mp4?token=1"], active: true }],
    sources: [{ url: "https://cdn.example/a.mp4?token=1", contentType: "video/mp4", playerId: "p1" }] });
  const first = await open(["https://cdn.example/a.mp4?token=1"]);
  const repeated = await open(["https://cdn.example/a.mp4?token=1"]);
  assert.equal(repeated.action.launch_id, first.action.launch_id, "the same candidate keeps one launch");
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/a.mp4?token=2"], active: true }],
    sources: [{ url: "https://cdn.example/a.mp4?token=2", contentType: "video/mp4", playerId: "p1" }] });
  const renewed = await open(["https://cdn.example/a.mp4?token=2"]);
  assert.equal(renewed.action.request.url, "https://cdn.example/a.mp4?token=2");
  assert.notEqual(renewed.action.launch_id, first.action.launch_id, "a renewed address must not reuse the active launch");
});

test("cookies travel only after an explicit gesture records consent for the site", async () => {
  const h = backgroundHarness();
  const players = [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }];
  const open = async () => {
    await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p1", documentId: "d",
      pageUrl: "https://site.example/watch", players, sources: [] });
    return h.nativeRequests.filter(request => request?.action?.type === "browser_media").at(-1);
  };
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] });
  const before = await open();
  assert.equal(before.action.session_consent, false);
  assert.equal(before.action.request.session_cookies, undefined);
  await h.menu("ssdownload-session-grant");
  vm.runInContext('browser.cookies.getAll = async () => [{ name: "sid", value: "v", domain: "cdn.example", path: "/", storeId: "0", secure: true, sameSite: "no_restriction" }]', h.context);
  const after = await open();
  assert.equal(after.action.session_consent, true);
  assert.equal(after.action.request.session_cookies.length, 1);
  assert.equal(after.action.request.session_cookies[0].name, "sid");
  assert.equal(after.action.request.session_cookies[0].host_only, false);
  await h.menu("ssdownload-session-revoke");
  const revoked = await open();
  assert.equal(revoked.action.session_consent, false);
  assert.equal(revoked.action.request.session_cookies, undefined);
});

test("ambiguous candidates are reachable only through an explicit submenu choice", async () => {
  const h = backgroundHarness();
  const players = [
    { id: "p1", title: "Bölüm 1", urls: ["https://cdn.example/one.mp4"], active: true, adSignals: ["player-identity", "request-host"] },
    { id: "p2", title: "Bölüm 2", urls: ["https://cdn.example/two.mp4"], active: true, adSignals: ["player-identity", "request-host"] }
  ];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: [{ url: "https://cdn.example/one.mp4", contentType: "video/mp4", playerId: "p1" },
      { url: "https://cdn.example/two.mp4", contentType: "video/mp4", playerId: "p2" }] });
  const state = await h.state(7);
  assert.equal(state.videos.length, 0, "flagged candidates must not become implicit videos");
  assert.ok(state.candidates.length >= 1);
  h.runTimers(250);
  await h.settle();
  const submenu = h.menuEntries.filter(entry => entry.parentId === "ssdownload-candidates");
  assert.ok(submenu.length >= 1, "ambiguous candidates stay reachable through the submenu");
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0);
  await h.menu(candidateEntry(h, 0));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff, "choosing a submenu entry opens the picker for that exact candidate");
  assert.ok(["https://cdn.example/one.mp4", "https://cdn.example/two.mp4"].includes(handoff.action.request.url));
});

test("media context entries always open the picker and never submit a download directly", async () => {
  const h = backgroundHarness();
  await h.settle();
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }],
    sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] });
  await h.menu("ssdownload-video", { info: { srcUrl: "https://cdn.example/master.m3u8" } });
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/master.m3u8", "the acted-on source is the one handed over");
  assert.equal(handoff.action.request.kind, "video");
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 0, "media never bypasses the picker");
});

test("a page with several selectable sources requires an explicit submenu choice", async () => {
  const h = backgroundHarness();
  await h.settle();
  const players = [
    { id: "p1", title: "Bölüm 1", urls: ["https://cdn.example/one.mp4"], active: true },
    { id: "p2", title: "Bölüm 2", urls: ["https://cdn.example/two.mp4"], active: true }
  ];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: [{ url: "https://cdn.example/one.mp4", contentType: "video/mp4", playerId: "p1" },
      { url: "https://cdn.example/two.mp4", contentType: "video/mp4", playerId: "p2" }] });
  h.runTimers(250);
  await h.settle();
  const entries = h.menuEntries.filter(entry => entry.parentId === "ssdownload-candidates");
  assert.equal(entries.length, 2, "every selectable source is listed, not only flagged ones");
  assert.match(h.menuEntries.find(entry => entry.id === "ssdownload-candidates").title, /\(2\)/);
  await h.menu("ssdownload-media", { info: { pageUrl: "https://site.example/watch" } });
  await h.settle();
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0, "no source is chosen implicitly");
  const status = lastNotice(h);
  assert.equal(status.error, true);
  assert.match(status.message, /Kaynak seç menüsünden/);
  await h.menu(candidateEntry(h, 1));
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/two.mp4", "the chosen entry is the one handed over");
  assert.deepEqual(JSON.parse(JSON.stringify(handoff.action.request.source_identity)), { video_id: "0:d:p2", frame_id: 0, document_id: "d", page_url: "https://site.example/watch" });
});

test("every selectable source stays reachable in the submenu up to the discovery cap", async () => {
  const h = backgroundHarness();
  await h.settle();
  const players = Array.from({ length: 30 }, (_, index) => ({ id: `p${index + 1}`, title: `Kaynak ${index + 1}`,
    urls: [`https://cdn.example/source-${index + 1}.mp4`], active: true, adSignals: ["player-identity", "request-host"] }));
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: players.map(player => ({ url: player.urls[0], contentType: "video/mp4", playerId: player.id })) });
  h.runTimers(250);
  await h.settle();
  const listed = h.menuEntries.filter(entry => String(entry.id || "").startsWith("ssdownload-candidate:"));
  const header = h.menuEntries.find(entry => entry.id === "ssdownload-candidates");
  assert.equal(listed.length, 30, "the submenu must list every selectable source instead of a truncated slice");
  assert.match(header.title, /\(30\)/, "the header must state the full count");
  assert.ok(h.menuEntries.some(entry => entry.id === "ssdownload-candidate-sep:24"), "a separator groups the list without hiding entries");
  assert.equal(h.menuEntries.filter(entry => entry.type === "separator").length, 1);
  await h.menu(candidateEntry(h, 29));
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/source-30.mp4", "the last listed entry must hand over its own source, not the first");
});

test("the switch and an incompatible desktop block every media entry with a visible error", async () => {
  const off = backgroundHarness();
  await off.settle();
  await off.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }],
    sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] });
  await popupToggle(off);
  await off.settle();
  await off.menu("ssdownload-video", { info: { srcUrl: "https://cdn.example/master.m3u8" } });
  await off.settle();
  assert.equal(off.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0);
  assert.match(lastNotice(off).message, /SSDownload kapalı/);

  const incompatible = backgroundHarness({ native: async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { protocol: 2, capability_version: 1, usage_modes: { video: true, file: true, audio: true },
        onboarding_version: 1, settings_revision: 1 } } }
    : { ok: true, message: "Tamam" } });
  await incompatible.settle();
  await incompatible.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }],
    sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] });
  await incompatible.menu("ssdownload-video", { info: { srcUrl: "https://cdn.example/master.m3u8" } });
  await incompatible.settle();
  assert.equal(incompatible.nativeRequests.filter(request => request?.action?.type === "browser_media").length, 0,
    "an old capability desktop must never receive browser_media");
  assert.equal(lastNotice(incompatible).error, true, "the refusal must reach the page as a visible error");
});

test("a capability mismatch names the side that has to be updated", async () => {
  const h = backgroundHarness({ local: { uiLanguage: "en" } });
  await h.settle();
  const refusal = (protocol, version) => vm.runInContext(`(() => {
    try { validateCapabilities({ ok: true, result: { capabilities: { protocol: ${protocol}, capability_version: ${version},
      usage_modes: { video: true, file: true, audio: true } } } }); return null; } catch (error) { return error.message; } })()`, h.context);
  assert.match(refusal(2, 4), /This extension is older than the SSDownload app/);
  assert.match(refusal(3, 1), /This extension is older than the SSDownload app/);
  assert.match(refusal(2, 2), /Update the SSDownload desktop app/);
  assert.match(refusal(1, 9), /Update the SSDownload desktop app/);
  assert.equal(refusal(2, 3), null);
});

test("site-level entries exist only while the desktop offers them", async () => {
  const pageUrl = "https://site.example/watch";
  const capability = (extra = {}) => async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { protocol: 2, capability_version: 3, usage_modes: { video: true, file: true, audio: true }, ...extra } } }
    : { ok: true, message: "Tamam" };
  const pageCandidate = { channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, pageTitle: "Film",
    players: [], sources: [], playerSignals: { embeds: [], containers: true, playerScripts: true } };
  const handoffCount = h => h.nativeRequests.filter(request => request?.action?.type === "browser_media").length;

  // A desktop that does not offer site entries registers no page item at all; every media
  // entry stays exactly as it was.
  const off = backgroundHarness({ native: capability({ site_entries: false }) });
  await off.settle();
  await off.waitFor(() => off.menuEntries.some(entry => entry.id === "ssdownload-video"));
  assert.equal(off.menuEntries.some(entry => entry.id === "ssdownload-page"), false, "no page entry without the capability");
  assert.equal(off.menuEntries.some(entry => entry.id === "ssdownload-media"), true, "the picker entry is a media entry and stays");
  await off.content(pageCandidate);
  const refused = await off.content({ ...pageCandidate, event: "download-page", mediaKind: "video" });
  assert.equal(handoffCount(off), 0, "a page handoff must not reach a desktop that does not offer it");
  assert.match(String(refused.error), /kapalı/);

  // A flag the desktop never sends is the same as false: the default is off.
  const absent = backgroundHarness({ native: capability() });
  await absent.settle();
  await absent.waitFor(() => absent.menuEntries.some(entry => entry.id === "ssdownload-video"));
  assert.equal(absent.menuEntries.some(entry => entry.id === "ssdownload-page"), false, "a missing flag means off");

  // A refresh that flips the flag rebuilds the menu in both directions.
  const on = backgroundHarness({ native: capability({ site_entries: true }), pageHtml: "<html><body>film</body></html>" });
  await on.settle();
  await on.waitFor(() => on.menuEntries.some(entry => entry.id === "ssdownload-page"));
  const activate = value => `capabilityState=validateCapabilities({ok:true,result:{capabilities:{protocol:2,capability_version:3,site_entries:${value},usage_modes:{video:true,file:true,audio:true}}}})`;
  await vm.runInContext(activate(false), on.context);
  await vm.runInContext("createMenus()", on.context);
  await on.settle();
  assert.equal(on.menuEntries.some(entry => entry.id === "ssdownload-page"), false, "the refresh must withdraw the page entry");
  assert.equal(on.menuEntries.some(entry => entry.id === "ssdownload-video"), true, "the media entries survive the refresh");
  await vm.runInContext(activate(true), on.context);
  await vm.runInContext("createMenus()", on.context);
  await on.settle();
  assert.equal(on.menuEntries.some(entry => entry.id === "ssdownload-page"), true, "and come back when the desktop offers them again");
  // The registered entry hands the page over with the page's own markup for the report.
  await on.content(pageCandidate);
  await on.menu("ssdownload-page");
  await on.waitFor(() => handoffCount(on) > 0);
  const handoff = on.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, pageUrl, "the page entry hands over the acted-on document");
  assert.equal(handoff.action.request.page_html, "<html><body>film</body></html>");
});

test("the picker handoff carries the page's own bounded markup and omits what it cannot capture", async () => {
  const players = [{ id: "p1", title: "Film", urls: ["https://cdn.example/master.m3u8"], active: true }];
  const scan = { channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: [{ url: "https://cdn.example/master.m3u8", contentType: "application/vnd.apple.mpegurl", playerId: "p1" }] };
  const submit = { ...scan, event: "download-video", mediaKind: "video", playerId: "p1", sources: [] };
  const handoffOf = h => h.nativeRequests.find(request => request?.action?.type === "browser_media");

  // The page's markup is the content script's answer at the moment of the handoff.
  const captured = backgroundHarness({ pageHtml: "<html><body>film</body></html>" });
  await captured.content(scan);
  await captured.content(submit);
  assert.equal(handoffOf(captured).action.request.page_html, "<html><body>film</body></html>");

  // An oversized capture is cut at the bound, between two characters, with the marker in place.
  const oversized = backgroundHarness({ pageHtml: "ş".repeat(200000) });
  await oversized.content(scan);
  await oversized.content(submit);
  const bounded = handoffOf(oversized).action.request.page_html;
  assert.equal(typeof bounded, "string");
  assert.equal(bounded.endsWith("<!-- ssdownload:page-html-truncated -->"), true, "a cut capture states the cut");
  assert.ok(Buffer.byteLength(bounded, "utf8") <= 192 * 1024, "the report never exceeds the bound");
  assert.ok(Buffer.byteLength(bounded, "utf8") > 192 * 1024 - 64, "the capture fills the bound it is cut to");
  assert.equal(/[\uD800-\uDFFF]/.test(bounded), false, "the cut lands between two characters");

  // A page that cannot produce its markup (about:blank, a restarted content script, an empty
  // answer) is the omitted field, never an empty string.
  const silent = backgroundHarness({ pageHtml: () => ({}) });
  await silent.content(scan);
  await silent.content(submit);
  const media = handoffOf(silent);
  assert.ok(media);
  assert.equal("page_html" in media.action.request, false, "an unavailable capture stays out of the request");
  assert.equal(media.action.request.url, "https://cdn.example/master.m3u8", "the handoff itself is unaffected");

  // A plain file link is an address the user pointed at, not a page handoff.
  const files = backgroundHarness({ pageHtml: "<html><body>sayfa</body></html>" });
  await files.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: "https://files.example/one.pdf", kind: "file" }] });
  await files.menu("ssdownload-link", { info: { linkUrl: "https://files.example/one.pdf" } });
  await files.waitFor(() => files.nativeRequests.some(request => request?.action?.type === "add"));
  const added = files.nativeRequests.find(request => request?.action?.type === "add");
  assert.equal("page_html" in added.action.request, false, "a file link download carries no page markup");
});

test("an unobserved Referer is never invented for the handed-over request", async () => {
  const h = backgroundHarness();
  await h.settle();
  await h.events.headers.listeners.at(-1)({ tabId: 7, statusCode: 200, url: "https://cdn.example/movie.mp4", frameId: 0,
    responseHeaders: [{ name: "content-type", value: "video/mp4" }] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/movie.mp4"], active: true }], sources: [] });
  await h.content({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "p1", documentId: "d",
    pageUrl: "https://site.example/watch", players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/movie.mp4"], active: true }], sources: [] });
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.ok(handoff);
  assert.equal(handoff.action.request.referer, null, "an unobserved Referer must not become the page address");
});

test("the relay starts only from the explicit context entry for an authorized job", async () => {
  const calls = [];
  const h = backgroundHarness({
    navigation: { async getAllFrames() { return [{ frameId: 0, documentId: "doc-top", url: "https://site.example/watch" }]; } },
    native: async request => request?.action?.type === "capabilities"
      ? { ok: true, result: { capabilities: { protocol: 2, capability_version: 3, usage_modes: { video: true, file: true, audio: true },
          onboarding_version: 1, settings_revision: 1, source_refresh_jobs: [{ id: "job-1", page_url: "https://site.example/watch", title: "Film" }] } } }
      : { ok: true, message: "Tamam" }
  });
  vm.runInContext("globalThis.SSDownloadRelayControl = { start: message => { globalThis.__relayCalls.push(message); return Promise.resolve({ ok: true, state: 'running' }); } }", h.context);
  vm.runInContext("globalThis.__relayCalls = []", h.context);
  await h.settle();
  await h.waitFor(() => h.menuEntries.some(entry => entry.id === "ssdownload-relay"));
  assert.deepEqual(vm.runInContext("JSON.stringify(globalThis.__relayCalls)", h.context), "[]", "no transfer starts without the user gesture");
  const jobEntry = h.menuEntries.find(entry => entry.id === "ssdownload-relay:job-1");
  assert.equal(jobEntry.title, "Film");
  assert.ok(h.menuEntries.some(entry => entry.id === "ssdownload-relay-restart:job-1"));
  await h.menu("ssdownload-relay:job-1");
  await h.waitFor(() => vm.runInContext("globalThis.__relayCalls.length", h.context) > 0);
  assert.deepEqual(JSON.parse(vm.runInContext("JSON.stringify(globalThis.__relayCalls[0])", h.context)),
    { jobId: "job-1", tabId: 7, frameId: 0, documentId: "doc-top", restart: false });
  await h.menu("ssdownload-relay-restart:job-1");
  await h.waitFor(() => vm.runInContext("globalThis.__relayCalls.length", h.context) > 1);
  assert.equal(JSON.parse(vm.runInContext("JSON.stringify(globalThis.__relayCalls[1])", h.context)).restart, true);
});

// Clicks the link entry and waits until the worker has finished with every click made so far, this one included: each
// click ends in one finished add, whether it sent a request or recognised a repeat. The duplicate check hashes on another
// thread and reads its window when the hashes finish, so no fixed number of turns covers it, and a test that ages the
// records or changes the cookies earlier changes what the click finds.
async function clickUntilDecided(h, click) {
  await click();
  const clicks = h.linkClicks();
  await h.waitFor(() => h.addsFinished() >= clicks, 5000);
}

test("the switch clears discoveries and de-duplicates context submissions across a worker restart", async () => {
  const h = backgroundHarness();
  const addLink = () => h.menu("ssdownload-link", { info: { linkUrl: "https://files.example/one.pdf" } });
  await h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: "https://files.example/one.pdf", kind: "file" }] });
  assert.equal((await h.state(7)).items.length, 1);
  await clickUntilDecided(h, addLink);
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 1);
  await clickUntilDecided(h, addLink);
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 1, "a repeated click must not queue the same job twice");
  await popupToggle(h);
  await h.settle();
  assert.equal((await h.state(7)).items.length, 0);
  const restarted = backgroundHarness({ session: h.storage.session });
  assert.equal(restarted.storage.session.downloadTickets.length, 1);
  assert.equal(restarted.storage.session.downloadTickets[0][1].submitted, true);
});

// The records of the right-click adds `ms` older, as if that much time had passed (a negative `ms` puts them in the future,
// as if the clock had gone back).
const ageTickets = (h, ms = 60000) => vm.runInContext(`for (const ticket of tickets.values()) ticket.at -= ${ms}`, h.context);
test("a link added again from the same tab once the site's cookies are allowed or changed is sent, a plain repeat is not", async () => {
  const h = backgroundHarness();
  const link = "https://files.example/one.pdf";
  const adds = () => h.nativeRequests.filter(request => request?.action?.type === "add").map(request => request.action.request);
  const addLink = () => h.menu("ssdownload-link", { info: { linkUrl: link } });
  const jar = value => vm.runInContext(`browser.cookies.getAll = async () => [{ name: "sid", value: "${value}", domain: "files.example", path: "/", storeId: "0", secure: true }]`, h.context);
  await h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: link, kind: "file" }] });
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1);
  assert.equal(adds()[0].session_cookies, undefined, "no consent yet, so no cookies");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1, "a double add without any change is a duplicate");

  await h.menu("ssdownload-session-grant");
  jar("first");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 2);
  assert.deepEqual(plain(adds()[1].session_cookies.map(cookie => [cookie.name, cookie.value])), [["sid", "first"]]);
  assert.notEqual(adds()[1].request_id, adds()[0].request_id, "the app receives it as a new request");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 2, "the same cookies again is a duplicate");

  ageTickets(h);
  jar("second");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 3);
  assert.deepEqual(plain(adds()[2].session_cookies.map(cookie => cookie.value)), ["second"], "a signed-in-again session is another request");
});

test("a second click within seconds is a repeat even when the site's cookies change between the clicks", async () => {
  const h = backgroundHarness();
  const link = "https://files.example/one.pdf";
  const adds = () => h.nativeRequests.filter(request => request?.action?.type === "add").map(request => request.action.request);
  const addLink = () => h.menu("ssdownload-link", { info: { linkUrl: link } });
  const jar = value => vm.runInContext(`browser.cookies.getAll = async () => [{ name: "lb", value: "${value}", domain: "files.example", path: "/", storeId: "0", secure: true }]`, h.context);
  await h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url: link, kind: "file" }] });
  await h.menu("ssdownload-session-grant");
  jar("a");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1);
  for (const value of ["b", "c"]) {
    jar(value);
    await clickUntilDecided(h, addLink);
  }
  assert.equal(adds().length, 1, "cookies that rotate on every response do not make a quick second click another download");
  await clickUntilDecided(h, () => h.menu("ssdownload-link", { info: { linkUrl: "https://files.example/two.pdf" } }));
  assert.equal(adds().length, 2);
  assert.equal(adds()[1].url, "https://files.example/two.pdf", "another link inside the window is its own request");

  ageTickets(h);
  jar("d");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 3);
  assert.deepEqual(plain(adds()[2].session_cookies.map(cookie => cookie.value)), ["d"], "after the window the cookies decide");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 3, "the same cookies again is still a repeat");
});

async function theDoubleClickWindowCountsFromTheAdd(digestDelayMs) {
  const h = backgroundHarness({ digestDelayMs });
  const link = "https://files.example/one.pdf";
  const adds = () => h.nativeRequests.filter(request => request?.action?.type === "add").map(request => request.action.request);
  const addLink = () => h.menu("ssdownload-link", { info: { linkUrl: link } });
  const jar = value => vm.runInContext(`browser.cookies.getAll = async () => [{ name: "lb", value: "${value}", domain: "files.example", path: "/", storeId: "0", secure: true }]`, h.context);
  await h.menu("ssdownload-session-grant");
  jar("a");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1);
  ageTickets(h, 8000);
  jar("b");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1, "8 seconds after the add, the rotated cookie is still a repeat");
  ageTickets(h, 8000);
  jar("c");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 2);
  assert.deepEqual(plain(adds()[1].session_cookies.map(cookie => cookie.value)), ["c"], "16 seconds after the add, the click in between has not extended the window");
}

test("the double-click window counts from the add, not from each click", () => theDoubleClickWindowCountsFromTheAdd(0));

test("the double-click window counts from the add when the hashes of the duplicate check finish late", () => theDoubleClickWindowCountsFromTheAdd(40));

test("an add stamped in the future, the clock having gone back, does not make a changed session a repeat", async () => {
  const h = backgroundHarness();
  const link = "https://files.example/one.pdf";
  const adds = () => h.nativeRequests.filter(request => request?.action?.type === "add").map(request => request.action.request);
  const addLink = () => h.menu("ssdownload-link", { info: { linkUrl: link } });
  const jar = value => vm.runInContext(`browser.cookies.getAll = async () => [{ name: "sid", value: "${value}", domain: "files.example", path: "/", storeId: "0", secure: true }]`, h.context);
  await h.menu("ssdownload-session-grant");
  jar("first");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 1);
  ageTickets(h, -3600000);
  jar("second");
  await clickUntilDecided(h, addLink);
  assert.equal(adds().length, 2);
  assert.deepEqual(plain(adds()[1].session_cookies.map(cookie => cookie.value)), ["second"], "signed in again after the clock went back by an hour");
});

test("native host failures are converted into an actionable browser message", async () => {
  const h = backgroundHarness({ native: async () => { throw new Error("Native messaging host not found"); } });
  await h.menu("ssdownload-app");
  const status = lastNotice(h);
  assert.match(String(status?.message || ""), /uygulaması bu bilgisayarda bulunamadı/i);
  assert.equal(status?.error, true);
});

test("the popup offers the download page only when the app is missing, not when it refuses the extension", async () => {
  const popup = h => new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "state" },
    { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, resolve));
  const missing = backgroundHarness({ native: async () => { throw new Error("Specified native messaging host not found."); } });
  await missing.settle();
  const state = await popup(missing);
  assert.equal(state.appMissing, true);
  assert.match(state.capabilityError, /bulunamadı/);
  const refused = backgroundHarness({ native: async () => { throw new Error("Access to the specified native messaging host is forbidden."); } });
  await refused.settle();
  assert.equal((await popup(refused)).appMissing, false);
});

test("a content script on a page named popup.html cannot speak for the popup", async () => {
  const h = backgroundHarness();
  await h.settle();
  const reply = await new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "state" },
    { id: "test-extension", url: "https://site.example/popup.html", tab: { id: 7 } }, resolve));
  assert.ok(reply.error, "a page sender is refused");
  assert.equal(reply.detectionEnabled, undefined);
});

test("without the app the extension adds no context entries, but a refusing app keeps Open SSDownload", async () => {
  const missing = backgroundHarness({ native: async () => { throw new Error("Specified native messaging host not found."); } });
  await missing.settle();
  assert.deepEqual(missing.menuEntries.map(entry => entry.id), []);
  await missing.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/one.mp4"], active: true }],
    sources: [{ url: "https://cdn.example/one.mp4", contentType: "video/mp4", playerId: "p1" }] });
  assert.equal((await missing.state(7)).videos.length, 1, "the page has a detected source");
  missing.runTimers(250);
  await missing.settle();
  assert.deepEqual(missing.menuEntries.map(entry => entry.id), [], "a detected source does not add a Choose source submenu");
  const refused = backgroundHarness({ native: async () => { throw new Error("Access to the specified native messaging host is forbidden."); } });
  await refused.settle();
  assert.ok(refused.menuEntries.some(entry => entry.id === "ssdownload-app"));
});

test("a refused extension identity is reported as such, never as a missing registration", async () => {
  // Chrome's wording contains "specified native messaging host", the not-found phrase.
  const h = backgroundHarness({ native: async () => { throw new Error("Access to the specified native messaging host is forbidden."); } });
  await h.menu("ssdownload-app");
  const status = lastNotice(h);
  assert.match(String(status?.message || ""), /izin vermiyor/i);
  assert.doesNotMatch(String(status?.message || ""), /bulunamadı/i);
  assert.equal(status?.error, true);
});

function takeoverNative({ completed = () => 0, accept = () => ({ ok: true, message: "Tamam" }) } = {}) {
  return async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { protocol: 2, capability_version: 3, site_entries: true, browser_takeover: true, completed_jobs: completed(),
      usage_modes: { video: true, file: true, audio: true }, onboarding_version: 1, settings_revision: 1, source_refresh_jobs: [] } } }
    : accept(request);
}
const takeoverItem = (extra = {}) => ({ id: 41, url: "https://files.example/get?id=7", finalUrl: "https://files.example/dl/clip.mkv", filename: "",
  state: "in_progress", incognito: false, referrer: "https://site.example/page", ...extra });

test("a link handed over from the menu leaves the file name to the server instead of the address basename", async () => {
  const h = backgroundHarness();
  await h.menu("ssdownload-link", { info: { linkUrl: "https://files.example/download.php?id=7" } });
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "add"));
  const added = h.nativeRequests.find(request => request?.action?.type === "add");
  // The desktop uses a suggested name verbatim and only reads Content-Disposition when none is given.
  assert.equal(added.action.request.filename, null);
  await h.menu("ssdownload-link", { info: { linkUrl: "https://files.example/movie.mp4" } });
  await h.waitFor(() => h.nativeRequests.filter(request => request?.action?.type === "add").length === 2);
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add")[1].action.request.filename, null, "a media suffix is never cut from a plain file");
});

test("download takeover keeps the browser's file name with its extension and erases the browser copy", async () => {
  const h = backgroundHarness({ native: takeoverNative() });
  h.events.download.listeners.at(-1)(takeoverItem({ filename: "C:\\Users\\me\\Downloads\\clip.mkv" }));
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  const added = h.nativeRequests.find(request => request?.action?.type === "add");
  assert.equal(added.action.request.kind, "file");
  assert.equal(added.action.request.filename, "clip.mkv");
  assert.equal(added.action.request.url, "https://files.example/dl/clip.mkv");
  assert.equal(added.action.request.referer, "https://site.example/page");
  assert.deepEqual(h.downloadCalls.map(call => call.method), ["pause", "cancel", "erase"]);
});

test("download takeover without a browser file name lets the desktop read the server's name", async () => {
  const h = backgroundHarness({ native: takeoverNative() });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  assert.equal(h.nativeRequests.find(request => request?.action?.type === "add").action.request.filename, null);
});

test("a refused takeover resumes the browser download", async () => {
  const h = backgroundHarness({ native: takeoverNative({ accept: () => ({ ok: false, message: "SSD-EXT-001 reddedildi" }) }) });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "resume"));
  assert.deepEqual(h.downloadCalls.map(call => call.method), ["pause", "resume"]);
});

// A takeover whose referrer site may have recorded session consent. The browser doubles count
// every cookie-API call, so a test can tell "never touched" from "touched and found nothing".
const plain = value => JSON.parse(JSON.stringify(value));
const cookieFor = (name, extra = {}) => ({ name, value: `${name}-value`, domain: "files.example", path: "/", storeId: "0",
  secure: true, hostOnly: true, httpOnly: true, ...extra });
function consentedTakeoverHarness({ scopes = [{ site: "https://site.example", storeId: "0" }], granted = true, stores, tabs, cookies = [], getAll } = {}) {
  const h = backgroundHarness({ native: takeoverNative(), local: { sessionScopes: scopes } });
  h.storage.granted = granted;
  const calls = { getAll: [], stores: 0 };
  const browser = h.context.browser;
  browser.cookies.getAllCookieStores = stores === null ? undefined : async () => {
    calls.stores += 1;
    return stores ?? [{ id: "0", tabIds: [7] }, { id: "1", tabIds: [9] }];
  };
  browser.tabs.query = tabsQuery(tabs ?? [{ id: 7, incognito: false }, { id: 9, incognito: true }]);
  browser.cookies.getAll = async details => {
    calls.getAll.push({ ...details });
    return getAll ? getAll(details) : cookies;
  };
  return { h, calls };
}
const addRequestOf = h => h.nativeRequests.find(request => request?.action?.type === "add")?.action.request;

test("a takeover from a consented site hands over that site's unpartitioned cookies from the verified store", async () => {
  const { h, calls } = consentedTakeoverHarness({ cookies: [
    cookieFor("sid"),
    cookieFor("pk", { partitionKey: { topLevelSite: "https://site.example" } }),
    cookieFor("other-store", { storeId: "1" }),
    cookieFor("elsewhere", { path: "/private" }),
  ] });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  const request = addRequestOf(h);
  assert.deepEqual(plain(request.session_cookies), [{ name: "sid", value: "sid-value", domain: "files.example", path: "/", secure: true,
    http_only: true, host_only: true, expires: null, store_id: "0", partition_key: null }]);
  assert.deepEqual(plain(request.headers), {}, "no request header of the browser's own download is observed or sent");
  assert.deepEqual([...new Set(calls.getAll.map(call => call.url))].sort(),
    ["https://files.example/dl/clip.mkv", "https://files.example/get?id=7"], "the first and the final address of the chain share an origin");
  assert.ok(calls.getAll.every(call => call.storeId === "0" && !("partitionKey" in call)), "only the verified store, only unpartitioned cookies");
  assert.deepEqual(h.downloadCalls.map(call => call.method), ["pause", "cancel", "erase"]);
});

test("a takeover reads the first address of a redirect chain only when it shares the final address' origin", async () => {
  // The app attaches cookies only to requests on the origin of the address it is given.
  const { h, calls } = consentedTakeoverHarness({ cookies: [cookieFor("sid")] });
  h.events.download.listeners.at(-1)(takeoverItem({ url: "https://redirector.example/get?id=7" }));
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  assert.deepEqual(calls.getAll.map(call => call.url), ["https://files.example/dl/clip.mkv"]);
  assert.deepEqual(plain(addRequestOf(h).session_cookies.map(cookie => cookie.name)), ["sid"]);
});

for (const [label, options] of [
  ["no scope at all", { scopes: [] }],
  ["a scope for another site only", { scopes: [{ site: "https://other.example", storeId: "0" }] }],
  ["a scope without the cookies permission", { granted: false }],
]) test(`a takeover without session consent (${label}) never touches the cookie API`, async () => {
  const { h, calls } = consentedTakeoverHarness({ ...options, cookies: [cookieFor("sid")] });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  assert.equal(addRequestOf(h).session_cookies, undefined);
  assert.deepEqual(calls.getAll, []);
  assert.equal(calls.stores, 0, "no cookie store is resolved for a site without consent");
});

for (const [label, options, expected = {}] of [
  ["several regular stores", { stores: [{ id: "0", tabIds: [7] }, { id: "2", tabIds: [8] }], tabs: [{ id: 7, incognito: false }, { id: 8, incognito: false }] }, { code: "SSD-EXT-001" }],
  ["no regular tab open", { tabs: [{ id: 9, incognito: true }] }, { code: "SSD-EXT-001" }],
  ["no store list", { stores: null }, { code: "SSD-EXT-001" }],
  ["consent recorded for another store", { scopes: [{ site: "https://site.example", storeId: "2" }] }, { code: "SSD-EXT-001" }],
  ["more cookies than the app takes", { cookies: Array.from({ length: 501 }, (_, index) => cookieFor(`c${index}`)) }, { code: "SSD-EXT-001", reads: true }],
  ["a failing cookie read", { getAll: () => { throw new Error("cookie store unavailable"); } }, { reads: true }],
]) test(`a takeover from a consented site whose cookies cannot be verified (${label}) stays in the browser`, async () => {
  const { h, calls } = consentedTakeoverHarness({ cookies: [cookieFor("sid")], ...options });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.settle();
  assert.deepEqual(h.downloadCalls, [], "the browser's download goes on untouched");
  assert.equal(addRequestOf(h), undefined, "nothing is handed to the desktop, not even without cookies");
  if (!expected.reads) assert.deepEqual(calls.getAll, [], "an unverified store is never read");
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  const refused = h.logs.flat().find(event => event.event === "ext.takeover.refused");
  assert.equal(refused?.outcome, "failed");
  assert.equal(refused.code, expected.code);
});

test("the cookie store of a takeover is the one that holds the regular tabs, whatever its id", async () => {
  const { h, calls } = consentedTakeoverHarness({
    scopes: [{ site: "https://site.example", storeId: "profile-main" }],
    stores: [{ id: "profile-incognito", tabIds: [9] }, { id: "profile-main", tabIds: [7] }],
    cookies: [cookieFor("sid", { storeId: "profile-main" }), cookieFor("private", { storeId: "profile-incognito" })] });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
  assert.deepEqual(plain(addRequestOf(h).session_cookies.map(cookie => [cookie.name, cookie.store_id])), [["sid", "profile-main"]]);
  assert.ok(calls.getAll.length > 0 && calls.getAll.every(call => call.storeId === "profile-main"), "the incognito tab's store is never read");
});

test("only the referrer's site can supply the consent of a takeover", async () => {
  const scopes = [{ site: "https://files.example", storeId: "0" }];
  // The page's site has no consent, whatever the download's own host recorded.
  const other = consentedTakeoverHarness({ scopes, cookies: [cookieFor("sid")] });
  other.h.events.download.listeners.at(-1)(takeoverItem());
  await other.h.waitFor(() => other.h.downloadCalls.some(call => call.method === "erase"));
  assert.equal(addRequestOf(other.h).session_cookies, undefined);
  assert.deepEqual(other.calls.getAll, []);
  // A page can suppress its referrer; the download address' site then supplies nothing.
  const bare = consentedTakeoverHarness({ scopes, cookies: [cookieFor("sid")] });
  bare.h.events.download.listeners.at(-1)(takeoverItem({ referrer: "" }));
  await bare.h.waitFor(() => bare.h.downloadCalls.some(call => call.method === "erase"));
  assert.equal(addRequestOf(bare.h).session_cookies, undefined);
  assert.deepEqual(bare.calls.getAll, []);
  assert.equal(bare.calls.stores, 0);
});

// ---- the browser's copy of a taken-over download waits for the desktop's job
//
// A desktop that reports job status (capability add_status) is asked about the handed-over downloads
// in one question; `answer` is the status it gives for one request id and `reply` the whole response
// to a question. The browser doubles are strict: a paused copy can only be resumed, cancelled and
// erased the way Chrome allows it.
const TAKEOVER_ALARM = "ssdownload-takeover-poll";
const statusReply = entries => ({ ok: true, message: "Tamam", result: { add_status: entries } });
const statusReplyFor = (ids, answer) => statusReply(ids.map(id => ({ request_id: id, ...answer(id) })));
const jobStatus = (state, extra = {}) => ({ found: true, state, received: false, ...extra });
const jobNotFound = () => ({ found: false, received: false });
function statusNative({ capability = true, answer = () => jobStatus("queued"), reply, accept, language } = {}) {
  const base = takeoverNative({ accept });
  return async request => {
    if (request?.action?.type === "add_status") return reply ? reply(request.action.request_ids) : statusReplyFor(request.action.request_ids, answer);
    const response = await base(request);
    if (request?.action?.type === "capabilities") {
      if (capability !== "absent") response.result.capabilities.add_status = capability;
      if (language) response.result.capabilities.language = language;
    }
    return response;
  };
}
const statusRequests = h => h.nativeRequests.filter(request => request?.action?.type === "add_status");
const downloadMethods = h => h.downloadCalls.map(call => call.method);
// The polling timers the worker holds: the first after 2 s, then doubling up to 30 s.
const pendingPolls = h => [...h.timers.values()].map(timer => timer.delay).filter(delay => [2000, 4000, 8000, 16000, 30000].includes(delay)).sort((a, b) => a - b);
async function handOver(h, extra = {}) {
  h.events.download.listeners.at(-1)(takeoverItem(extra));
  await h.waitFor(() => h.storage.local.takeovers?.some(entry => entry.downloadId === (extra.id ?? 41)));
  await h.settle();
}
// Fires the pending polling timer and waits until the poll has been answered.
async function poll(h) {
  const [delay] = pendingPolls(h);
  assert.ok(delay, "a polling timer is pending");
  const asked = statusRequests(h).length;
  h.runTimers(delay);
  await h.waitFor(() => statusRequests(h).length > asked);
  await h.settle();
}
const flushedEvents = async h => { await vm.runInContext("SSDownloadEvents.flush()", h.context); return h.logs.flat(); };

for (const [label, capability] of [["absent", "absent"], ["false", false], ["a string", "true"], ["a number", 1]]) {
  test(`a desktop whose capabilities carry no add_status (${label}) still gets its takeover erased at once`, async () => {
    // The released 1.9.0 app reports no such field: nothing may be asked of it, stored or scheduled.
    const h = backgroundHarness({ native: statusNative({ capability }) });
    h.events.download.listeners.at(-1)(takeoverItem());
    await h.waitFor(() => h.downloadCalls.some(call => call.method === "erase"));
    await h.settle();
    h.runTimers();
    await h.settle();
    assert.deepEqual(downloadMethods(h), ["pause", "cancel", "erase"]);
    assert.equal(h.downloadItems.has(41), false);
    assert.deepEqual(statusRequests(h), []);
    assert.equal(h.storage.local.takeovers, undefined);
    assert.equal(h.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).length, 0);
    assert.deepEqual(pendingPolls(h), []);
  });
}

test("a desktop that reports job status keeps the browser copy paused after it accepted the job", async () => {
  const h = backgroundHarness({ native: statusNative() });
  await handOver(h);
  const added = addRequestOf(h);
  assert.match(added.request_id, /^[0-9a-f-]{36}$/);
  assert.deepEqual(downloadMethods(h), ["pause"], "the copy is neither cancelled nor erased");
  assert.deepEqual(plain(h.downloadItems.get(41)), { id: 41, state: "in_progress", paused: true, canResume: true });
  assert.deepEqual(plain(h.storage.local.takeovers), [{ downloadId: 41, requestId: added.request_id, host: "files.example" }]);
  assert.deepEqual(plain(h.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).map(call => call.info)), [{ periodInMinutes: 0.5 }]);
  assert.deepEqual(pendingPolls(h), [2000]);
  assert.deepEqual(statusRequests(h), [], "nothing is asked before the first poll");
});

test("a refused handover resumes the browser copy and tracks nothing", async () => {
  const h = backgroundHarness({ native: statusNative({ accept: () => ({ ok: false, message: "SSD-EXT-001 reddedildi" }) }) });
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.some(call => call.method === "resume"));
  await h.settle();
  assert.deepEqual(downloadMethods(h), ["pause", "resume"]);
  assert.equal(h.storage.local.takeovers, undefined);
  assert.deepEqual(pendingPolls(h), []);
});

for (const [label, reply] of [
  ["bytes have arrived", jobStatus("downloading", { received: true })],
  ["the job completed", jobStatus("completed", { received: true })],
  ["the job completed an empty file", jobStatus("completed")],
]) {
  test(`the browser copy is cancelled and erased once ${label}`, async () => {
    const h = backgroundHarness({ native: statusNative({ answer: () => reply }) });
    await handOver(h);
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause", "cancel", "erase"]);
    assert.equal(h.downloadItems.has(41), false);
    assert.deepEqual(plain(h.storage.local.takeovers), []);
    assert.deepEqual(plain(statusRequests(h)), [{ version: 2, action: { type: "add_status", request_ids: [addRequestOf(h).request_id] } }]);
    assert.deepEqual(pendingPolls(h), [], "nothing is left to poll");
    assert.deepEqual(h.alarmClears, [TAKEOVER_ALARM]);
  });
}

for (const state of ["queued", "scheduled", "connecting", "downloading", "processing", "paused"]) {
  test(`a ${state} job without a byte keeps the browser copy paused`, async () => {
    const h = backgroundHarness({ native: statusNative({ answer: () => jobStatus(state) }) });
    await handOver(h);
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause"]);
    assert.equal(h.downloadItems.get(41).paused, true);
    assert.equal(h.storage.local.takeovers.length, 1);
  });
}

test("a waiting job is polled with a delay that doubles up to 30 seconds", async () => {
  const h = backgroundHarness({ native: statusNative() });
  await handOver(h);
  const delays = [];
  for (let round = 0; round < 7; round += 1) {
    delays.push(pendingPolls(h));
    await poll(h);
  }
  assert.deepEqual(delays, [[2000], [4000], [8000], [16000], [30000], [30000], [30000]]);
  assert.deepEqual(downloadMethods(h), ["pause"], "a job that waits is never given up on");
  assert.equal(h.storage.local.takeovers.length, 1);
  assert.equal(h.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).length, 1, "the alarm is created once, not restarted by each poll");
});

for (const [label, reply, code] of [
  ["failed with a code", jobStatus("failed", { error_code: "SSD-NET-004" }), "SSD-NET-004"],
  ["failed with another code", jobStatus("failed", { error_code: "SSD-STO-001" }), "SSD-STO-001"],
  ["failed without a code", jobStatus("failed"), undefined],
  ["is waiting for a new source address", jobStatus("awaiting_source", { error_code: "SSD-NET-004" }), "SSD-NET-004"],
  ["failed after bytes arrived", jobStatus("failed", { received: true, error_code: "SSD-NET-001" }), "SSD-NET-001"],
  ["is waiting for a new source address after bytes arrived", jobStatus("awaiting_source", { received: true }), undefined],
]) {
  test(`a job that ${label} hands the download back to the browser`, async () => {
    const h = backgroundHarness({ native: statusNative({ answer: () => reply }) });
    await handOver(h);
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause", "resume"]);
    assert.deepEqual(plain(h.downloadItems.get(41)), { id: 41, state: "in_progress", paused: false, canResume: true });
    assert.deepEqual(plain(h.storage.local.takeovers), []);
    const returned = (await flushedEvents(h)).find(event => event.event === "ext.takeover.returned");
    assert.equal(returned?.level, "warn");
    assert.equal(returned.outcome, "failed");
    assert.equal(returned.code, code);
    assert.equal(returned.host, "files.example");
    assert.deepEqual(plain(h.tabMessages.filter(message => message.command === "status")), [{ tabId: 7, channel: "ssdownload-background",
      command: "status", message: "SSDownload bu dosyayı alamadı; indirmeyi tarayıcı sürdürüyor.", error: false, frameId: 0 }]);
  });
}

test("the notice that the browser continues follows the desktop's language", async () => {
  const h = backgroundHarness({ native: statusNative({ answer: () => jobStatus("failed"), language: "de" }) });
  await handOver(h);
  await poll(h);
  assert.deepEqual(h.tabMessages.filter(message => message.command === "status").map(message => message.message),
    ["SSDownload konnte diese Datei nicht empfangen, daher setzt der Browser den Download fort."]);
});

for (const [label, reply] of [["is not found", jobNotFound()], ["was cancelled", jobStatus("cancelled")]]) {
  test(`a job that ${label} in the app leaves the browser copy paused and stops tracking it`, async () => {
    const h = backgroundHarness({ native: statusNative({ answer: () => reply }) });
    await handOver(h);
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause"], "the user may have cancelled on purpose: neither erased nor resumed");
    assert.equal(h.downloadItems.get(41).paused, true);
    assert.deepEqual(plain(h.storage.local.takeovers), []);
    assert.deepEqual(pendingPolls(h), []);
    assert.deepEqual(h.alarmClears, [TAKEOVER_ALARM]);
    assert.deepEqual(h.tabMessages.filter(message => message.command === "status"), []);
  });
}

// A desktop that cannot be asked is polled at the alarm's pace from the first miss on; one that
// answers without a usable status for the copy is only a job that has not got a byte yet.
for (const [label, answer, delay] of [
  ["a desktop that is not running", () => ({ ok: false, message: "SSD-BRG-005 SSDownload uygulamasına ulaşılamadı" }), 30000],
  ["a failing native host", () => { throw new Error("Native host has exited."); }, 30000],
  ["an answer without a list", () => ({ ok: true, message: "Tamam", result: {} }), 30000],
  ["an answer that names another request", () => statusReply([{ request_id: "another", found: true, state: "failed", received: false }]), 4000],
  ["an answer whose status has no found flag", ids => statusReply(ids.map(id => ({ request_id: id, state: "failed", received: false }))), 4000],
]) {
  test(`${label} keeps the browser copy paused and tracked for a later poll`, async () => {
    let reply = answer;
    const h = backgroundHarness({ native: statusNative({ reply: ids => reply(ids) }) });
    await handOver(h);
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause"]);
    assert.equal(h.storage.local.takeovers.length, 1);
    assert.deepEqual(pendingPolls(h), [delay]);
    reply = ids => statusReplyFor(ids, () => jobStatus("downloading", { received: true }));
    await poll(h);
    assert.deepEqual(downloadMethods(h), ["pause", "cancel", "erase"]);
    assert.deepEqual(plain(h.storage.local.takeovers), []);
  });
}

for (const [label, change] of [
  ["erased from the list", items => items.delete(41)],
  ["resumed by the user", items => { items.get(41).paused = false; }],
  ["cancelled by the user", items => Object.assign(items.get(41), { state: "interrupted", canResume: false, error: "USER_CANCELED" })],
  ["completed", items => Object.assign(items.get(41), { state: "complete", paused: false })],
]) {
  test(`a browser copy that was ${label} is not touched and no longer tracked`, async () => {
    const h = backgroundHarness({ native: statusNative({ answer: () => jobStatus("failed") }) });
    await handOver(h);
    change(h.downloadItems);
    h.runTimers(2000);
    await h.waitFor(() => h.storage.local.takeovers.length === 0);
    await h.settle();
    assert.deepEqual(downloadMethods(h), ["pause"], "the extension does not act on a copy the user acted on");
    assert.deepEqual(statusRequests(h), [], "the desktop is not asked about a copy that is not ours any more");
    assert.deepEqual(pendingPolls(h), []);
  });
}

test("a paused copy the server's timeout interrupted is still ours and follows the job", async () => {
  const outcomes = [];
  for (const [reply, expected] of [[jobStatus("failed"), ["pause", "resume"]], [jobStatus("downloading", { received: true }), ["pause", "cancel", "erase"]]]) {
    const h = backgroundHarness({ native: statusNative({ answer: () => reply }) });
    await handOver(h);
    Object.assign(h.downloadItems.get(41), { state: "interrupted", paused: false, canResume: true, error: "NETWORK_TIMEOUT" });
    await poll(h);
    outcomes.push([downloadMethods(h), expected]);
  }
  for (const [actual, expected] of outcomes) assert.deepEqual(actual, expected);
});

test("a restarted worker finds the waiting copy again and finishes the handover", async () => {
  let reply = jobStatus("queued");
  const alarmStore = new Map();
  const downloadItems = new Map();
  const first = backgroundHarness({ native: statusNative({ answer: () => reply }), alarmStore, downloadItems });
  await handOver(first);
  await poll(first);
  assert.deepEqual(downloadMethods(first), ["pause"]);

  // The suspended worker is gone; its storage, the alarm and the browser's download list stay.
  const second = backgroundHarness({ native: statusNative({ answer: () => reply }), alarmStore, downloadItems,
    session: first.storage.session, local: first.storage.local });
  await second.settle();
  assert.equal(statusRequests(second).length, 1, "the new worker asks once on its own");
  assert.deepEqual(pendingPolls(second), [30000], "and keeps to the alarm's pace, not the first poll's");
  assert.equal(second.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).length, 0, "the alarm that is still there is kept");
  reply = jobStatus("downloading", { received: true });
  await poll(second);
  assert.deepEqual(downloadMethods(second), ["cancel", "erase"]);
  assert.equal(downloadItems.has(41), false);
  assert.deepEqual(plain(second.storage.local.takeovers), []);
});

// Chrome 156 (measured headless, same download id afterwards): a normal browser exit cancels a paused
// download for good (interrupted, USER_CANCELED, not resumable, no bytes), a crash leaves it interrupted,
// still paused and resumable (CRASH). The first copy is gone for the app's hand-back, the second is not.
test("after a normal browser exit the cancelled copy is dropped: nothing is asked of the desktop or touched", async () => {
  const downloadItems = new Map();
  const first = backgroundHarness({ native: statusNative({ answer: () => jobStatus("queued") }), downloadItems });
  await handOver(first);
  Object.assign(downloadItems.get(41), { state: "interrupted", paused: false, canResume: false, error: "USER_CANCELED", bytesReceived: 0 });
  const second = backgroundHarness({ native: statusNative({ answer: () => jobStatus("failed", { error_code: "SSD-NET-004" }) }), downloadItems,
    session: {}, local: first.storage.local, alarmStore: new Map() });
  await second.settle();
  assert.deepEqual(second.downloadCalls, [], "a cancelled copy is neither resumed nor erased");
  assert.deepEqual(statusRequests(second), [], "the desktop is not asked about a copy that is gone");
  assert.deepEqual(second.nativeRequests.filter(request => !["capabilities", "log"].includes(request?.action?.type)), [], "the desktop's job is left alone");
  assert.deepEqual(plain(second.storage.local.takeovers), []);
  assert.deepEqual(pendingPolls(second), []);
  assert.deepEqual(second.alarmClears, [TAKEOVER_ALARM]);
  assert.deepEqual(second.tabMessages.filter(message => message.command === "status"), []);
  assert.equal(downloadItems.get(41).error, "USER_CANCELED");
});

test("after a browser crash the copy is found again, the cleared alarm is created again and the copy is resumed once the job failed", async () => {
  const downloadItems = new Map();
  const first = backgroundHarness({ native: statusNative({ answer: () => jobStatus("queued") }), downloadItems });
  await handOver(first);
  Object.assign(downloadItems.get(41), { state: "interrupted", paused: true, canResume: true, error: "CRASH" });
  let reply = jobStatus("queued");
  const second = backgroundHarness({ native: statusNative({ answer: () => reply }), downloadItems,
    session: {}, local: first.storage.local, alarmStore: new Map() });
  await second.settle();
  assert.deepEqual(plain(second.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).map(call => call.info)), [{ periodInMinutes: 0.5 }]);
  assert.equal(statusRequests(second).length, 1, "the new worker asks once on its own");
  assert.deepEqual(second.downloadCalls, []);
  reply = jobStatus("failed", { error_code: "SSD-NET-004" });
  await poll(second);
  assert.deepEqual(downloadMethods(second), ["resume"]);
  assert.equal(downloadItems.get(41).state, "in_progress");
  assert.deepEqual(plain(second.storage.local.takeovers), []);
});

test("the alarm polls the desktop for a worker whose timer never ran", async () => {
  const downloadItems = new Map();
  const alarmStore = new Map();
  let reply = jobStatus("queued");
  const first = backgroundHarness({ native: statusNative({ answer: () => reply }), downloadItems, alarmStore });
  await handOver(first);
  const second = backgroundHarness({ native: statusNative({ answer: () => reply }), downloadItems,
    alarmStore, session: first.storage.session, local: first.storage.local });
  await second.settle();
  const started = statusRequests(second).length;
  // An unrelated alarm asks nothing.
  second.events.alarm.listeners.at(-1)({ name: "unrelated-alarm" });
  await second.settle();
  assert.equal(statusRequests(second).length, started);
  reply = jobStatus("failed", { error_code: "SSD-NET-004" });
  second.events.alarm.listeners.at(-1)({ name: TAKEOVER_ALARM });
  await second.waitFor(() => downloadMethods(second).includes("resume"));
  assert.equal(statusRequests(second).length, started + 1);
  assert.deepEqual(plain(second.storage.local.takeovers), []);
});

test("a worker the alarm starts asks once and an unreachable desktop is not asked again before the alarm", async () => {
  const downloadItems = new Map();
  const alarmStore = new Map();
  const first = backgroundHarness({ native: statusNative(), downloadItems, alarmStore });
  await handOver(first);
  const closed = () => ({ ok: false, message: "SSD-BRG-005 SSDownload uygulamasına ulaşılamadı" });
  const second = backgroundHarness({ native: statusNative({ reply: closed }), downloadItems, alarmStore,
    session: first.storage.session, local: first.storage.local });
  second.events.alarm.listeners.at(-1)({ name: TAKEOVER_ALARM });
  await second.settle();
  assert.equal(statusRequests(second).length, 1, "the alarm's pass and the worker's own start are one pass");
  assert.deepEqual(pendingPolls(second), [30000], "the next question waits for the alarm's period, not 2 seconds");
  assert.equal(second.storage.local.takeovers.length, 1);
});

async function handOverBoth(h) {
  h.events.download.listeners.at(-1)(takeoverItem({ id: 41 }));
  h.events.download.listeners.at(-1)(takeoverItem({ id: 42, finalUrl: "https://files.example/dl/other.mkv" }));
  await h.waitFor(() => h.storage.local.takeovers?.length === 2);
  await h.settle();
  return Object.fromEntries(h.storage.local.takeovers.map(entry => [entry.downloadId, entry.requestId]));
}
const callsOf = (h, id) => h.downloadCalls.filter(call => call.id === id).map(call => call.method);

test("all waiting copies are asked about in one question and each is settled by its own answer", async () => {
  const answers = new Map();
  // The desktop answers in another order than it was asked: the request id says which copy an answer is for.
  const h = backgroundHarness({ native: statusNative({ reply: ids => statusReply([...ids].reverse().map(id => ({ request_id: id, ...answers.get(id) }))) }) });
  const ids = await handOverBoth(h);
  answers.set(ids[41], jobStatus("downloading", { received: true }));
  answers.set(ids[42], jobStatus("queued"));
  await poll(h);
  assert.equal(statusRequests(h).length, 1);
  assert.deepEqual(plain(statusRequests(h)[0].action.request_ids).sort(), [ids[41], ids[42]].sort());
  assert.deepEqual(callsOf(h, 41), ["pause", "cancel", "erase"]);
  assert.deepEqual(callsOf(h, 42), ["pause"]);
  assert.deepEqual(plain(h.storage.local.takeovers), [{ downloadId: 42, requestId: ids[42], host: "files.example" }]);
  assert.deepEqual(pendingPolls(h), [4000]);
});

test("a copy the user resumed is left out of the question", async () => {
  const h = backgroundHarness({ native: statusNative({ answer: () => jobStatus("failed") }) });
  const ids = await handOverBoth(h);
  h.downloadItems.get(42).paused = false;
  await poll(h);
  assert.equal(statusRequests(h).length, 1);
  assert.deepEqual(plain(statusRequests(h)[0].action.request_ids), [ids[41]]);
  assert.deepEqual(callsOf(h, 41), ["pause", "resume"]);
  assert.deepEqual(callsOf(h, 42), ["pause"], "the user's copy is not touched");
  assert.deepEqual(plain(h.storage.local.takeovers), []);
});

test("a copy the answer says nothing about keeps waiting while the others are settled", async () => {
  const h = backgroundHarness({ native: statusNative({ reply: ids => statusReply(ids.slice(0, 1).map(id => ({ request_id: id, ...jobStatus("downloading", { received: true }) }))) }) });
  const ids = await handOverBoth(h);
  await poll(h);
  const [answered] = plain(statusRequests(h)[0].action.request_ids);
  const [left] = [ids[41], ids[42]].filter(id => id !== answered);
  assert.deepEqual(plain(h.storage.local.takeovers).map(entry => entry.requestId), [left]);
  assert.equal(h.downloadCalls.filter(call => call.method === "erase").length, 1);
});

test("a hundred waiting copies are asked about in one question", async () => {
  const downloadItems = new Map();
  const takeovers = [];
  for (let id = 1; id <= 100; id += 1) {
    downloadItems.set(id, { id, state: "in_progress", paused: true, canResume: true });
    takeovers.push({ downloadId: id, requestId: `request-${id}`, host: "files.example" });
  }
  const h = backgroundHarness({ native: statusNative(), downloadItems, local: { takeovers } });
  await h.waitFor(() => statusRequests(h).length > 0);
  await h.settle();
  assert.equal(statusRequests(h).length, 1);
  assert.deepEqual(plain(statusRequests(h)[0].action.request_ids), takeovers.map(entry => entry.requestId));
  assert.equal(h.storage.local.takeovers.length, 100);
});

for (const [label, status, acts] of [
  ["erased", jobStatus("downloading", { received: true }), ["cancel", "erase"]],
  ["resumed", jobStatus("failed"), ["resume"]],
]) {
  test(`the entry of a copy is still remembered while the copy is ${label}`, async () => {
    // A worker that stops between the browser call and dropping the entry must find the entry again.
    const h = backgroundHarness({ native: statusNative({ answer: () => status }) });
    await handOver(h);
    await poll(h);
    const acted = h.trackedAtCall.filter(call => call.method !== "pause");
    assert.deepEqual(acted.map(call => call.method), acts);
    for (const call of acted) assert.deepEqual(call.tracked, [41], `${call.method} came after the entry was dropped`);
    assert.deepEqual(plain(h.storage.local.takeovers), []);
  });
}

test("a failing download search does not make the copy the user's: it stays tracked and the job decides", async () => {
  let reply = jobStatus("queued");
  const h = backgroundHarness({ native: statusNative({ answer: () => reply }) });
  await handOver(h);
  h.failures.search = true;
  await poll(h);
  assert.equal(statusRequests(h).length, 1, "the desktop is still asked");
  assert.equal(h.storage.local.takeovers.length, 1);
  assert.deepEqual(downloadMethods(h), ["pause"]);
  reply = jobStatus("failed", { error_code: "SSD-NET-004" });
  await poll(h);
  assert.equal(statusRequests(h).length, 2);
  assert.deepEqual(downloadMethods(h), ["pause", "resume"]);
  assert.deepEqual(plain(h.storage.local.takeovers), []);
});

test("a copy that cannot be remembered goes on in the browser: the job has not received the file yet", async () => {
  const h = backgroundHarness({ native: statusNative() });
  h.failures.takeoverStore = true;
  h.events.download.listeners.at(-1)(takeoverItem());
  await h.waitFor(() => h.downloadCalls.length > 1);
  await h.settle();
  assert.deepEqual(downloadMethods(h), ["pause", "resume"]);
  assert.equal(h.downloadItems.get(41).paused, false);
  assert.equal(h.storage.local.takeovers, undefined);
  assert.deepEqual(statusRequests(h), []);
  assert.deepEqual(pendingPolls(h), []);
  assert.equal(h.alarmCreates.filter(call => call.name === TAKEOVER_ALARM).length, 0);
});

test("two takeovers at once are both remembered", async () => {
  const h = backgroundHarness({ native: statusNative() });
  h.events.download.listeners.at(-1)(takeoverItem({ id: 41 }));
  h.events.download.listeners.at(-1)(takeoverItem({ id: 42, finalUrl: "https://files.example/dl/other.mkv" }));
  await h.waitFor(() => h.storage.local.takeovers?.length === 2);
  assert.deepEqual(plain(h.storage.local.takeovers.map(entry => entry.downloadId)).sort(), [41, 42]);
  assert.notEqual(h.storage.local.takeovers[0].requestId, h.storage.local.takeovers[1].requestId);
});

test("at most one hundred copies are remembered and the oldest falls off", async () => {
  const h = backgroundHarness({ native: statusNative() });
  await h.settle();
  for (let id = 1; id <= 101; id += 1) await vm.runInContext(`holdBrowserCopy({ id: ${id} }, "request-${id}", "files.example")`, h.context);
  const ids = plain(h.storage.local.takeovers).map(entry => entry.downloadId);
  assert.equal(ids.length, 100);
  assert.equal(ids[0], 2, "the oldest entry is dropped");
  assert.equal(ids.at(-1), 101);
});

test("a download that is handed over again is remembered once", async () => {
  const h = backgroundHarness({ native: statusNative() });
  await h.settle();
  await vm.runInContext(`holdBrowserCopy({ id: 41 }, "first", "files.example")`, h.context);
  await vm.runInContext(`holdBrowserCopy({ id: 41 }, "second", "files.example")`, h.context);
  assert.deepEqual(plain(h.storage.local.takeovers), [{ downloadId: 41, requestId: "second", host: "files.example" }]);
});

test("a download that wakes a cold worker honours the stored OFF switch", async () => {
  // The worker has not read its storage yet when the event arrives: the default must not decide.
  const h = backgroundHarness({ local: { detectionEnabled: false }, native: takeoverNative() });
  h.events.download.listeners.at(-1)(takeoverItem({ filename: "clip.mkv" }));
  await h.settle();
  assert.deepEqual(h.downloadCalls, [], "the browser keeps its download while the switch is off");
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 0);
});

test("a context menu click that wakes a cold worker honours the stored OFF switch", async () => {
  const h = backgroundHarness({ local: { detectionEnabled: false } });
  h.events.menu.listeners.at(-1)(
    { menuItemId: "ssdownload-link", linkUrl: "https://files.example/x.zip", pageUrl: "https://site.example/watch" },
    { id: 7, url: "https://site.example/watch" }
  );
  await h.settle();
  assert.equal(h.nativeRequests.filter(request => request?.action?.type === "add").length, 0);
});

test("completed downloads are still counted after the worker restarted", async () => {
  let completed = 0;
  const alarmStore = new Map();
  const native = takeoverNative({ completed: () => completed });
  const first = backgroundHarness({ native, alarmStore });
  await first.menu("ssdownload-link", { info: { linkUrl: "https://files.example/x.zip" } });
  await first.waitFor(() => first.nativeRequests.some(request => request?.action?.type === "add"));
  assert.equal(first.storage.session.completion.baseline, 0, "the baseline is recorded with the session");
  assert.ok(first.storage.session.completion.handoffAt > 0);
  // Two downloads finish while the suspended worker is gone.
  completed = 2;
  const second = backgroundHarness({ native, alarmStore, session: first.storage.session, local: first.storage.local });
  await second.settle();
  const badge = second.actionCalls.filter(call => call.method === "setBadgeText").at(-1);
  assert.equal(badge.text, "2");
  assert.equal(second.storage.session.completion.pending, 2);
});

test("the completion alarm of a restarted worker still polls the desktop after a recent handoff", async () => {
  let completed = 0;
  const alarmStore = new Map();
  const native = takeoverNative({ completed: () => completed });
  const first = backgroundHarness({ native, alarmStore });
  await first.menu("ssdownload-link", { info: { linkUrl: "https://files.example/x.zip" } });
  await first.waitFor(() => first.nativeRequests.some(request => request?.action?.type === "add"));
  const second = backgroundHarness({ native, alarmStore, session: first.storage.session, local: first.storage.local });
  await second.settle();
  const probes = () => second.nativeRequests.filter(request => request?.action?.type === "capabilities").length;
  const before = probes();
  completed = 1;
  second.events.alarm.listeners.at(-1)({ name: "ssdownload-completion-poll" });
  await second.waitFor(() => probes() === before + 1);
  await second.settle();
  assert.equal(second.actionCalls.filter(call => call.method === "setBadgeText").at(-1).text, "1");
});

test("a worker start keeps the completion alarm that already exists", async () => {
  const alarmStore = new Map();
  const first = backgroundHarness({ alarmStore });
  await first.settle();
  assert.equal(first.alarmCreates.filter(call => call.name === "ssdownload-completion-poll").length, 1);
  // Creating it again would restart its period, so a worker that wakes every few
  // seconds would postpone the poll for as long as it keeps waking.
  const restarted = backgroundHarness({ alarmStore });
  await restarted.settle();
  assert.equal(restarted.alarmCreates.length, 0);
});

test("a capability probe that finds the desktop closed says so and is retried within seconds", async () => {
  let running = false;
  const h = backgroundHarness({ native: async request => request?.action?.type === "capabilities"
    ? (running ? nativeCapabilities : { ok: false, message: "SSD-BRG-005 SSDownload uygulamasına ulaşılamadı" })
    : { ok: true, message: "Tamam" } });
  await h.settle();
  const popup = () => new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "state" },
    { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, resolve));
  const closed = await popup();
  assert.match(closed.capabilityError, /çalışmıyor/);
  assert.doesNotMatch(closed.capabilityError, /protokol/, "a closed desktop is not a protocol mismatch");
  running = true;
  // Well inside the old one-minute cache, past the five-second one.
  vm.runInContext("capabilityState.checkedAt = Date.now() - 6000", h.context);
  assert.equal((await popup()).capabilityError, null);
});

test("the discovery session is written once after a burst and flushed when the worker suspends", async () => {
  const h = backgroundHarness();
  await h.settle();
  delete h.storage.session.discovery;
  const scan = url => h.content({ channel: "ssdownload-content", event: "scan", sources: [{ url, kind: "file" }] });
  const pending = () => [...h.timers.values()].filter(timer => timer.delay === 750).length;
  const drain = async () => { for (let round = 0; round < 4; round += 1) await new Promise(resolve => setImmediate(resolve)); };
  await scan("https://files.example/one.pdf");
  await scan("https://files.example/one.pdf");
  assert.equal(h.storage.session.discovery, undefined, "nothing is written while the burst runs");
  assert.equal(pending(), 1, "one trailing write covers the whole burst");
  h.runTimers(750);
  await drain();
  assert.ok(h.storage.session.discovery, "the trailing write lands");
  delete h.storage.session.discovery;
  await scan("https://files.example/two.pdf");
  assert.equal(h.storage.session.discovery, undefined);
  h.events.suspend.listeners[0]();
  await drain();
  assert.ok(h.storage.session.discovery, "suspension must not lose what the debounce still holds");
  assert.equal(pending(), 0);
});

function popupHarness(reply, { browserLanguage = "tr", local = {} } = {}) {
  const elements = {};
  // Elements keep what was appended to them, and writing textContent empties them like the DOM does.
  const node = extra => {
    let text = "";
    return { ...extra, children: [], checked: false, disabled: false, hidden: false, listeners: {}, attributes: {},
      get textContent() { return text; }, set textContent(value) { text = String(value); this.children.length = 0; },
      addEventListener(name, listener) { this.listeners[name] = listener; }, append(...nodes) { this.children.push(...nodes); },
      getAttribute(name) { return this.attributes[name] ?? null; } };
  };
  const el = id => elements[id] ||= node({ id });
  // The real popup.html says which elements carry a static text; the double finds them there.
  const staticNodes = [...source("popup.html").matchAll(/<[a-z0-9]+\b[^>]*\bdata-i18n="([^"]+)"[^>]*>/g)].map(match => {
    const node = el(/\bid="([^"]+)"/.exec(match[0])?.[1] ?? `static:${match[1]}`);
    node.attributes["data-i18n"] = match[1];
    return node;
  });
  const storage = { local: { ...local } };
  let storageListener = null;
  const created = [];
  let timers = [];
  const document = { getElementById: el, createElement: () => node(), documentElement: { lang: "" },
    querySelectorAll: selector => selector === "[data-i18n]" ? staticNodes : [] };
  const context = vm.createContext({ document,
    browser: { i18n: i18nApi(browserLanguage),
      storage: { local: { async get(defaults) { return { ...defaults, ...storage.local }; } }, onChanged: { addListener(listener) { storageListener = listener; } } },
      runtime: { lastError: null, sendMessage(message, callback) { callback(reply(message)); } },
      tabs: { create(value) { created.push(value); } } }, window: { close() {} }, setTimeout(callback) { timers.push(callback); return timers.length; }, Promise, Object, Array, JSON });
  loadI18n(context);
  vm.runInContext(source("popup.js"), context, { filename: "popup.js" });
  // The service worker stores the app's language; the popup follows storage.onChanged.
  const storeLanguage = value => { storage.local.uiLanguage = value; storageListener({ uiLanguage: { newValue: value } }, "local"); };
  // The time the popup stays open: what it waits for runs, and its answers arrive.
  const wait = async () => { for (const callback of timers.splice(0)) callback(); await new Promise(resolve => setImmediate(resolve)); };
  return { el, document, staticNodes, storeLanguage, created, wait };
}

test("media that appears while the popup is open joins its list, and a message stays readable", async () => {
  const film = { id: "film", label: "Film", kind: "video" }, trailer = { id: "trailer", label: "Trailer", kind: "video" };
  let state = { detectionEnabled: true, host: "site.example", siteHidden: false, media: [], capabilityError: null };
  let failing = false;
  const h = popupHarness(message => message.command === "state" ? state : failing ? { error: "Depolama hatası" } : state);
  await new Promise(resolve => setImmediate(resolve));
  const listed = () => h.el("media").children.map(item => item.children[0].children[0].textContent);
  assert.equal(h.el("empty").hidden, false);
  state = { ...state, media: [film] };
  await h.wait();
  assert.deepEqual(listed(), ["Film"]);
  assert.equal(h.el("empty").hidden, true);
  failing = true;
  await h.el("detection").listeners.change({ target: { checked: false } });
  await h.wait();
  assert.equal(h.el("status").textContent, "Depolama hatası", "an unchanged state leaves the message");
  state = { ...state, media: [film, trailer] };
  await h.wait();
  assert.deepEqual(listed(), ["Film", "Trailer"]);
  assert.equal(h.el("status").textContent, "Depolama hatası", "new media does not take it away either");
  state = { ...state, capabilityError: "SSDownload çalışmıyor." };
  await h.wait();
  assert.equal(h.el("status").textContent, "SSDownload çalışmıyor.");
});

test("the popup keeps its state and says why a switch failed instead of drawing everything off", async () => {
  const state = { detectionEnabled: true, host: "site.example", siteHidden: false, media: [], capabilityError: null };
  let failing = false;
  const h = popupHarness(message => (message.command !== "state" && failing ? { error: "Depolama hatası" } : state));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.el("state").textContent, "AÇIK");
  failing = true;
  await h.el("detection").listeners.change({ target: { checked: false } });
  assert.equal(h.el("detection").checked, true, "a failed switch leaves the real state on screen");
  assert.equal(h.el("state").textContent, "AÇIK");
  assert.equal(h.el("status").textContent, "Depolama hatası");
  await h.el("hide-site").listeners.change({ target: { checked: true } });
  assert.equal(h.el("status").textContent, "Depolama hatası");
});

test("the popup states why the desktop cannot be reached", async () => {
  const message = "SSDownload çalışmıyor. Araç çubuğu penceresindeki \"Uygulamayı aç\" ile başlatın.";
  const h = popupHarness(() => ({ detectionEnabled: false, host: "", siteHidden: false, media: [], capabilityError: message }));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.el("status").textContent, message);
  assert.equal(h.el("state").textContent, "KAPALI");
});

test("a page with detection off stops its periodic scan", async () => {
  const intervalScans = async off => {
    const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
    await new Promise(resolve => setImmediate(resolve));
    if (off) h.storageListener()({ detectionEnabled: { newValue: false } }, "local");
    vm.runInContext('lastScan=""', h.context);
    const before = h.sent.length;
    h.fireTimers();
    return h.sent.length - before;
  };
  assert.ok(await intervalScans(false) > 0, "while detection is on, the interval reports a changed page");
  assert.equal(await intervalScans(true), 0, "while it is off, nothing walks the document or messages the worker");
});

test("scroll events repaint the tiles once per frame, not once per event", async () => {
  let rectCalls = 0;
  const media = {
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO",
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { rectCalls += 1; return { left: 10, top: 20, right: 650, bottom: 380, width: 640, height: 360 }; },
    checkVisibility() { return true; }
  };
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [media] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const before = rectCalls;
  for (let event = 0; event < 5; event += 1) h.window.listeners.scroll({});
  assert.equal(rectCalls, before, "no layout read happens inside the scroll event itself");
  h.fireTimers();
  assert.ok(rectCalls > before, "the deferred repaint still happens");
});

test("HLS URI ancestry groups qualities and audio under one iframe player", async () => {
  const h=backgroundHarness();
  const children=vm.runInContext('hlsChildren(\'#EXTM3U\\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",URI="audio.m3u8"\\n#EXT-X-STREAM-INF:BANDWIDTH=500,AUDIO="a"\\nlow.m3u8\\n#EXT-X-STREAM-INF:BANDWIDTH=900,AUDIO="a"\\nhigh.m3u8\',"https://cdn.example/master.m3u8")',h.context);
  assert.equal(children.length,3);
  vm.runInContext('manifestLinks.set("7\\n2\\nhttps://cdn.example/master.m3u8",["https://cdn.example/audio.m3u8","https://cdn.example/low.m3u8","https://cdn.example/high.m3u8"])',h.context);
  for(const name of ["master","audio","low","high"]) await h.events.headers.listeners[0]({tabId:7,frameId:2,statusCode:200,url:`https://cdn.example/${name}.m3u8`,responseHeaders:[]});
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://frame.example/watch",players:[{id:"p1",title:"Film adı",urls:["https://cdn.example/low.m3u8"],active:true}],sources:[]},7,2);
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].url,"https://cdn.example/master.m3u8");
  assert.equal(state.videos[0].title,"Film adı");
  assert.equal(state.videos[0].frameId,2);
});

test("player replacement, SPA navigation and tab navigation discard stale sources", async () => {
  const committed=event();
  let shown="doc";
  const h=backgroundHarness({navigation:{onCommitted:committed,async getAllFrames(){return [{frameId:0,documentId:shown}];}}});
  const send=(id,path)=>h.content({channel:"ssdownload-content",event:"scan",documentId:"doc",pageUrl:`https://site.example/${path}`,players:[{id,title:path,urls:[`https://cdn.example/${path}.mp4`]}],sources:[{url:`https://cdn.example/${path}.mp4`,contentType:"video/mp4",pageUrl:`https://site.example/${path}`}]});
  await send("1","one"); await send("2","two");
  let state=await h.state(7);
  assert.equal(state.videos.length,1); assert.equal(state.videos[0].title,"two");
  assert.ok(!state.items.some(s=>s.url.includes("one")));
  shown="next";
  await committed.listeners[0]({tabId:7,frameId:0,documentId:shown,url:"https://site.example/new"});
  state=await h.state(7);
  assert.equal(state.videos.length,0);
});

test("multiple players stay distinct and ad classification requires multiple cues", async () => {
  const h=backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://site.example/watch",players:[
    {id:"main",title:"Short film",urls:["https://cdn.example/tiny.mp4"],active:true,adSignals:1},
    {id:"ad",title:"Advert",urls:["https://cdn.example/ad.mp4"],active:true,adSignals:2}
  ],sources:[{url:"https://cdn.example/tiny.mp4",contentType:"video/mp4"},{url:"https://cdn.example/ad.mp4",contentType:"video/mp4"}]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos.find(v=>v.title==="Short film").downloadable,true);
  assert.equal(state.candidates.find(v=>v.title==="Advert").suspectedAd,true);
});

test("a looping muted player without a user gesture is a preview, not a page candidate", async () => {
  const h = backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://site.example/",players:[
    {id:"preview",title:"Kanal tanıtımı",urls:["https://cdn.example/preview.mp4"],active:true,loop:true,muted:true,userActivated:false}
  ],sources:[]});
  const state = await h.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,0);
});

test("the same player stays available after a user gesture", async () => {
  const h = backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://site.example/watch",players:[
    {id:"reel",title:"Kısa video",urls:["https://cdn.example/reel.mp4"],active:true,loop:true,muted:true,userActivated:true}
  ],sources:[]});
  const state = await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].kind,"page");
});

test("captured media of a preview player needs deliberate confirmation", async () => {
  const h = backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://site.example/",players:[
    {id:"preview",title:"Öne çıkanlar",urls:["https://cdn.example/highlight.mp4"],active:true,loop:true,muted:true,userActivated:false}
  ],sources:[{url:"https://cdn.example/highlight.mp4",contentType:"video/mp4"}]});
  const state = await h.state(7);
  assert.equal(state.videos.length,0);
  const candidate = state.candidates.find(item=>item.url==="https://cdn.example/highlight.mp4");
  assert.equal(candidate.requiresConfirmation,true);
  assert.equal(candidate.preview,true);
});

test("technical resources with attachment headers never become visible files", async () => {
  const h=backgroundHarness();
  for(const path of ["poster.jpg","app.webmanifest","segment-001.mp4","init.mp4","chunk.m4s"])
    await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:`https://cdn.example/${path}`,responseHeaders:[{name:"content-disposition",value:`attachment; filename="${path}"`},{name:"content-type",value:"application/octet-stream"}]});
  assert.equal((await h.state(7)).items.length,0);
});

test("identical URLs in two frames remain two player records", async () => {
  const h=backgroundHarness();
  for(const frame of [0,3]) await h.content({channel:"ssdownload-content",event:"scan",documentId:`doc-${frame}`,pageUrl:`https://site.example/frame-${frame}`,
    players:[{id:"p",title:`Frame ${frame}`,urls:["https://cdn.example/same.mp4"]}],sources:[{url:"https://cdn.example/same.mp4",contentType:"video/mp4"}]},7,frame);
  const state=await h.state(7);
  assert.equal(state.items.length,2);assert.equal(state.videos.length,2);
  assert.notEqual(state.videos[0].videoId,state.videos[1].videoId);
});

test("signed URL refresh keeps one player while content ID query parameters remain distinct", async () => {
  const h=backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"play",documentId:"doc",pageUrl:"https://site.example/watch",
    players:[{id:"p",title:"Film",urls:["blob:https://site.example/p"],active:true}],sources:[]});
  for(const signature of ["old","new"]) await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:`https://cdn.example/master.m3u8?id=film&signature=${signature}`,responseHeaders:[]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);assert.ok(state.videos[0].url.endsWith("signature=new"));
  assert.equal(state.videos[0].inferred,true);
  assert.notEqual(vm.runInContext('signedResourceIdentity("https://cdn.example/video?id=1&token=a")',h.context),vm.runInContext('signedResourceIdentity("https://cdn.example/video?id=2&token=a")',h.context));
});

test("empty to blob hydration preserves an already observed manifest and pause keeps it downloadable", async () => {
  const h=backgroundHarness();
  const scan=players=>h.content({channel:"ssdownload-content",event:"scan",documentId:"doc",pageUrl:"https://site.example/watch",players,sources:[]});
  await scan([{id:"p",urls:[],title:"Film"}]);
  await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:"https://cdn.example/master.m3u8",responseHeaders:[]});
  await scan([{id:"p",urls:["blob:https://site.example/movie"],title:"Film",active:false,visible:true}]);
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].url,"https://cdn.example/master.m3u8");
  assert.equal(state.videos[0].downloadable,true);
});

test("consumed HLS metadata groups inaccessible master and variants without choosing a different film", async () => {
  const h=backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"scan",documentId:"doc",pageUrl:"https://site.example/watch",players:[{id:"p",urls:["blob:https://site.example/movie"],title:"Film",played:true}],sources:[]});
  for(const name of ["master","low","high"]) await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:`https://cdn.example/${name}.m3u8`,responseHeaders:[]});
  await h.content({channel:"ssdownload-content",event:"manifest",manifest:{url:"https://cdn.example/master.m3u8",children:["https://cdn.example/low.m3u8","https://cdn.example/high.m3u8"]},sources:[]});
  let state=await h.state(7);
  assert.equal(state.videos[0].url,"https://cdn.example/master.m3u8");
  assert.equal(state.videos[0].downloadable,true);
  await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:"https://cdn.example/another-film.m3u8",responseHeaders:[]});
  state=await h.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,2);
  assert.ok(state.candidates.every(candidate=>candidate.requiresConfirmation));
});

test("duplicate media elements share a record but empty hidden placeholders do not become videos", async () => {
  const h=backgroundHarness();
  await h.content({channel:"ssdownload-content",event:"scan",documentId:"doc",pageUrl:"https://site.example/watch",players:[
    {id:"empty",urls:[],title:"Film",visible:false},
    {id:"a",urls:["https://cdn.example/film.mp4"],title:"Film"},
    {id:"b",urls:["https://cdn.example/film.mp4"],title:"Film"}
  ],sources:[{url:"https://cdn.example/film.mp4",contentType:"video/mp4"}]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.deepEqual([...state.videos[0].aliases],["0:doc:b"]);
});

test("about blank sender uses inherited HTTP document context", async () => {
  const h=backgroundHarness();
  await vm.runInContext('handleContentMessage({channel:"ssdownload-content",event:"scan",documentId:"blank",pageUrl:"https://site.example/watch",players:[{id:"p",urls:["https://cdn.example/film.mp4"],title:"Frame player"}],sources:[{url:"https://cdn.example/film.mp4",contentType:"video/mp4"}]},{id:"test-extension",tab:{id:7,title:"Real film name"},frameId:2,url:"about:blank",origin:"https://site.example"})',h.context);
  const state=await h.state(7);
  assert.equal(state.videos.length,1);assert.equal(state.videos[0].title,"Real film name");
  assert.equal(state.videos[0].downloadable,true);
});

test("new iframe document keeps its early network request and removed frames are pruned", async () => {
  const h=backgroundHarness();
  const send=documentId=>h.content({channel:"ssdownload-content",event:"scan",documentId,pageUrl:"https://frame.example/watch",players:[{id:"p",urls:[`blob:https://frame.example/${documentId}`],title:"Film"}],sources:[]},7,2);
  await send("old");
  await h.events.headers.listeners[0]({tabId:7,frameId:2,documentId:"new",statusCode:200,url:"https://cdn.example/new.m3u8",responseHeaders:[]});
  await send("new");
  let state=await h.state(7);
  assert.equal(state.videos[0].url,"https://cdn.example/new.m3u8");
  assert.equal(state.videos[0].downloadable,true);
  vm.runInContext('browser.webNavigation={async getAllFrames(){return [{frameId:0,documentId:"top"}]}}',h.context);
  state=await h.state(7);
  assert.equal(state.videos.length,0);assert.equal(state.items.length,0);
});

function contentHarness(options = {}) {
  const sent = [];
  const listeners = {};
  const documentEvents = {};
  let timers = [];
  const intervals = new Map();
  const observers = [];
  const storageWrites = [];
  let storageListener = null;
  let lastTimer = 0;
  // Whether the extension behind the script still runs; the element with the keyboard focus; the
  // one the pointer is on; how often the script searched the whole document.
  let alive = true, focused = null, aimed = null, searches = 0;
  // A double keeps its listeners in registration order with the phase each asked for: the
  // shield's whole claim is where in the capture path a handler runs, so a dispatch that
  // ignored the phase could not show that the page's own handler was kept out.
  const listen = (store, name, listener, capture) => {
    if (!store[name]) store[name] = [];
    store[name].push({ listener, capture: capture === true || capture?.capture === true });
  };
  const unlisten = (store, name, listener) => { store[name] = (store[name] || []).filter(entry => entry.listener !== listener); };
  const sourceNode = { src: "https://cdn.example/track.m4a", type: "audio/mp4", closest(){return media;} };
  const media = {
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO",
    getAttribute() { return null; }, querySelectorAll(selector) { return selector === "source[src]" ? [sourceNode] : []; },
    getBoundingClientRect() { return { left: 10, top: 20, right: 650, bottom: 380, width: 640, height: 360 }; },
    checkVisibility() { return true; }
  };
  const anchor = { href: "https://files.example/report.pdf", download: "report.pdf" };
  const above = node => node.parentNode || node.host;
  const isInside = (node, outer) => { for (let at = node; at; at = above(at)) if (at === outer) return true; return false; };
  // The double supplies the element factory Chrome gives every document, including the
  // namespaced SVG one the affordance builds its glyph from. `textContent` follows the
  // DOM: reading returns the descendants' text, writing replaces the children.
  const createNode = (tag) => {
    const children = [];
    let text = "";
    const node = {
      nodeType: 1, tagName: String(tag).toUpperCase(), style: {}, dataset: {}, hidden: false, title: "", listeners: {}, events: {}, parentNode: null, attributes: {},
      // A tile is laid out before it is placed: the double owes the button the size the
      // live overlay carries (147x36 as measured on the embedded player), so a placement
      // pass can weigh the spot its own footprint would cover.
      offsetWidth: 147, offsetHeight: 36, childNodes: children, shadow: null,
      getBoundingClientRect() {
        const left = parseFloat(this.style.left) || 0, top = parseFloat(this.style.top) || 0;
        return { left, top, right: left + this.offsetWidth, bottom: top + this.offsetHeight, width: this.offsetWidth, height: this.offsetHeight };
      },
      get isConnected() { return isInside(this, document.documentElement); },
      // A closed root: what is in it is reached through the root alone, which knows the focused
      // element and the one under the pointer.
      attachShadow({ mode }) {
        const root = Object.assign(createNode("#shadow-root"), { host: this, mode, elementFromPoint: () => aimed && isInside(aimed, root) ? aimed : null });
        Object.defineProperty(root, "activeElement", { get: () => focused && isInside(focused, root) ? focused : null });
        return this.shadow = root;
      },
      contains(other) { return isInside(other, this); },
      matches() { return false; },
      querySelector() { return null; },
      focus() { focused = this; },
      setAttribute(name, value) { this.attributes[name] = String(value); },
      getAttribute(name) { return this.attributes[name] ?? null; },
      appendChild(child) { child.remove?.(); children.push(child); child.parentNode = this; return child; },
      addEventListener(name, listener, capture) { this.listeners[name] = listener; listen(this.events, name, listener, capture); },
      remove() {
        if (!this.parentNode) return;
        this.parentNode.childNodes.splice(this.parentNode.childNodes.indexOf(this), 1);
        this.parentNode = null;
        if (focused && isInside(focused, this)) focused = null;
      }
    };
    Object.defineProperty(node, "textContent", {
      get() { return children.length ? children.map(child => child.textContent).join("") : text; },
      set(value) { children.length = 0; text = String(value); }
    });
    return node;
  };
  const document = {
    baseURI: "https://site.example/watch", documentElement: createNode("html"),
    events: documentEvents,
    // A listener outside a shadow root sees its host in place of what is inside.
    get activeElement() { let seen = focused; for (let at = focused; at; at = above(at)) if (at.host) seen = at.host; return seen; },
    createElement(tag) { return createNode(tag); },
    createElementNS(namespace, tag) { return createNode(tag); },
    querySelector(selector) { searches++; return options.nodes?.[selector]?.[0] ?? null; },
    querySelectorAll(selector) {
      searches++;
      if (options.nodes?.[selector]) return options.nodes[selector];
      if (selector === "video, audio") return [media];
      if (selector === "source[src]") return [sourceNode];
      if (selector.includes("a[download]")) return [anchor];
      return selector.split(",").flatMap(part => options.nodes?.[part.trim()] || []);
    },
    addEventListener(name, listener, capture) { listeners[name] = listener; listen(documentEvents, name, listener, capture); },
    removeEventListener(name, listener) { unlisten(documentEvents, name, listener); }
  };
  // The page's own window, where the shield registers first: a script of the document that
  // registers afterwards stands exactly where a hostile capture handler stands.
  const window = {
    listeners: {}, events: {}, posted: [],
    postMessage(message) { this.posted.push(message); },
    addEventListener(name, listener, capture) { this.listeners[name] = listener; listen(this.events, name, listener, capture); },
    removeEventListener(name, listener) { unlisten(this.events, name, listener); }
  };
  // A gesture as the browser delivers it: the capture path walks from the window down to the
  // target and stops where a listener stops it. `isTrusted` marks the browser's own input, so
  // a page can dispatch neither the phases nor the trust of a real press. A key goes to the
  // focused element, and a mouse press focuses the button it lands on unless that is prevented.
  const gesture = (target, type = "click", init = {}) => {
    const ancestry = [];
    for (let node = target; node; node = above(node)) ancestry.unshift(node);
    const path = [window, document, ...ancestry];
    const event = {
      type, key: init.key, button: init.button ?? 0, detail: init.detail ?? 1, isTrusted: init.isTrusted !== false,
      clientX: init.clientX ?? 0, clientY: init.clientY ?? 0, pointerId: init.pointerId ?? 1,
      defaultPrevented: false, propagationStopped: false, immediateStopped: false,
      preventDefault() { event.defaultPrevented = true; },
      stopPropagation() { event.propagationStopped = true; },
      stopImmediatePropagation() { event.propagationStopped = true; event.immediateStopped = true; }
    };
    const seenFrom = node => { let seen = target; for (let at = target; at && at !== node; at = above(at)) if (at.host && !isInside(node, at)) seen = at.host; return seen; };
    const deliver = (node, capture) => {
      event.target = seenFrom(node);
      event.composedPath = () => { const inside = []; for (let at = seenFrom(node); at; at = above(at)) inside.push(at); return [...inside, document, window]; };
      for (const entry of [...(node.events?.[type] || [])]) {
        if (entry.capture !== capture) continue;
        entry.listener.call(node, event);
        if (event.immediateStopped) return false;
      }
      return !event.propagationStopped;
    };
    aimed = target;
    if (type.startsWith("key")) focused = target;
    let going = path.every(node => deliver(node, true)) && deliver(target, false);
    for (let index = path.length - 2; going && index >= 0; index--) going = deliver(path[index], false);
    if (type === "mousedown" && !event.defaultPrevented) { focused = null; for (let at = target; at; at = at.parentNode) if (at.tagName === "BUTTON" || at.tabIndex === 0) { focused = at; break; } }
    return event;
  };
  // A key on a control: the browser makes the click of a button from it.
  const press = (control, key) => {
    const event = gesture(control, "keydown", { key });
    if (control.tagName === "BUTTON" && ["Enter", " "].includes(key) && !event.defaultPrevented) gesture(control, "click", { detail: 0 });
    return event;
  };
  const drawn = (node = document.documentElement) => [node, ...node.childNodes.flatMap(drawn), ...(node.shadow ? drawn(node.shadow) : [])];
  const shown = node => { for (let at = node; at; at = above(at)) if (at.hidden || at.style.display === "none") return false; return true; };
  // The tiles the user sees, wherever the script keeps them: the button that downloads, the one
  // that opens the tile's menu and the box both move with.
  const tiles = () => drawn().filter(node => node.attributes["aria-haspopup"] === "menu" && shown(node)).map(options => {
    const box = options.parentNode;
    return { options, box, button: box.tagName === "BUTTON" ? box : box.childNodes.find(node => node !== options && node.tagName === "BUTTON") };
  });
  class Observer {
    constructor(callback) { this.callback = callback; this.targets = []; observers.push(this); }
    observe(target) { this.targets.push(target); }
    disconnect() { this.targets = []; }
  }
  const runtimeMessages = event();
  const context = vm.createContext({
    browser: {
      i18n: i18nApi(options.browserLanguage),
      extension: { inIncognitoContext: options.incognito === true },
      runtime: { get id() { return alive ? "test-extension" : undefined; }, sendMessage(value) {
        if (!alive) throw new Error("Extension context invalidated.");
        sent.push(value); const reply = options.reply; return Promise.resolve(typeof reply === "function" ? reply(value) : reply);
      }, onMessage: runtimeMessages },
      // The worker stores the desktop's language next to the switch; `storedLanguage` is what it stored.
      storage: { local: { get() { return Promise.resolve({ detectionEnabled: true, hiddenHosts: options.hiddenHosts ?? [], ...(options.storedLanguage ? { uiLanguage: options.storedLanguage } : {}) }); }, set(value) { storageWrites.push(value); return Promise.resolve(); } }, onChanged: { addListener(listener) { storageListener = listener; } } }
    },
    URL, document, window, location: options.location ?? { href: "https://site.example/watch", origin: "https://site.example", hostname: "site.example" }, innerHeight: 800, innerWidth: 1280,
    MutationObserver: class extends Observer {}, PerformanceObserver: class extends Observer {},
    getComputedStyle: node => ({ position: "static", overflowX: "visible", overflowY: "visible", transform: "none", filter: "none", contain: "none", ...node.computed }),
    setTimeout(callback, delay) { timers.push({ callback, delay, id: ++lastTimer }); return lastTimer; }, clearTimeout(id) { timers = timers.filter(timer => timer.id !== id); },
    setInterval(callback, delay) { intervals.set(++lastTimer, { callback, delay }); return lastTimer; }, clearInterval(id) { intervals.delete(id); },
    JSON, String, Map, Array, Object
  });
  loadI18n(context);
  vm.runInContext(source("content.js"), context, { filename: "content.js" });
  return { context, sent, listeners, runtimeMessages, document, window, gesture, press, tiles, storageWrites, storageListener: () => storageListener, nodes: options.nodes,
    searches: () => searches,
    menu: () => drawn().find(node => node.attributes.role === "menu"),
    // The text of the script's own message on the page, or null.
    status: () => { const node = drawn().find(node => node.dataset.ssdownloadStatus !== undefined); return node ? (node.shadow || node).textContent : null; },
    fireTimers() { for (const timer of [...timers.splice(0), ...intervals.values()]) timer.callback(); },
    // The next frame alone: what waits for it runs, the repeated scan does not.
    frame() { for (const timer of timers.splice(0)) timer.callback(); },
    focused: () => focused,
    // What still runs on its own: the repeated scan and the observers with something to watch.
    running: () => ({ intervals: intervals.size, observers: observers.filter(observer => observer.targets.length).length }),
    // The extension is updated while the page stays open: its API answers this script no more.
    invalidate() { alive = false; },
    // `document.open()` and `document.write()`: another root, and every listener of the document
    // and the window is gone. The document's own observers are told, those of the old root are not.
    rewrite() {
      const old = document.documentElement;
      document.documentElement = createNode("html");
      for (const store of [documentEvents, window.events]) for (const name of Object.keys(store)) delete store[name];
      for (const observer of observers) if (observer.targets.includes(document)) observer.callback([{ type: "childList", addedNodes: [document.documentElement], removedNodes: [old] }]);
    } };
}

// The chevron at the tile's end is the tile's own menu: opening it hands nothing over, and its
// entries withdraw the tile for this video, this page or this site.
async function tileMenuHarness() {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  const trigger = tile.options;
  const open = () => { h.gesture(trigger); return h.menu(); };
  const handoffs = () => h.sent.filter(message => message.event === "download-video" || message.event === "download-page");
  return { h, tile, trigger, open, handoffs };
}

test("the tile's chevron opens the hide choices without downloading", async () => {
  const { h, tile, trigger, open, handoffs } = await tileMenuHarness();
  assert.ok(trigger, "the tile carries its menu trigger");
  assert.equal(tile.button.textContent, "Bu videoyu indir", "the trigger adds no text to the tile's label");
  const menu = open();
  assert.ok(menu, "the trigger opens the menu");
  assert.deepEqual(menu.childNodes.map(item => item.textContent), ["Bu videoda gizle", "Bu sayfada gizle", "Bu sitede gizle"]);
  assert.equal(trigger.attributes["aria-expanded"], "true");
  // The tile stands at 28 px (player top 20 + 8) and is 36 px tall; the menu keeps a 4 px gap.
  assert.equal(menu.style.top, "68px", "the menu opens under the tile");
  assert.deepEqual(handoffs(), [], "opening the menu must not hand anything over");
  h.gesture(trigger);
  assert.equal(h.menu(), undefined, "a second press closes the menu");
  assert.equal(trigger.attributes["aria-expanded"], "false");
});

test("hiding on this video withdraws the tile and hands nothing over", async () => {
  const { h, open, handoffs } = await tileMenuHarness();
  const menu = open();
  h.gesture(menu.childNodes[0]);
  assert.equal(h.menu(), undefined, "choosing an entry closes the menu");
  assert.deepEqual(h.tiles(), [], "the tile is withdrawn on this video");
  await vm.runInContext("updateOverlays()", h.context);
  assert.deepEqual(h.tiles(), [], "a later repaint keeps it withdrawn");
  assert.deepEqual(handoffs(), []);
  assert.deepEqual(h.storageWrites, [], "a video choice stores nothing");
});

test("hiding on this site stores the host next to the popup's list", async () => {
  const { h, open } = await tileMenuHarness();
  h.gesture(open().childNodes[2]);
  await new Promise(resolve => setImmediate(resolve));
  // The write is made in the content script's realm, so it is compared as data.
  assert.deepEqual(JSON.parse(JSON.stringify(h.storageWrites)), [{ hiddenHosts: ["site.example"] }]);
  assert.deepEqual(h.tiles(), [], "the tile goes at once, before the stored list comes back");
});

test("hiding on this site in an incognito tab is left to the worker and stores nothing itself", async () => {
  const ready = hiddenInPrivate => ({ status: "ready", usageModes: { video: true, file: true, audio: true }, tabHost: "site.example", hiddenInPrivate });
  const h = contentHarness({ incognito: true, reply: message => message.event === "usage-modes" ? ready(false) : { ok: true } });
  await new Promise(resolve => setImmediate(resolve));
  h.gesture(h.tiles()[0].options);
  h.gesture(h.menu().childNodes[2]);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(h.tiles(), []);
  assert.deepEqual(h.storageWrites, []);
  assert.equal(h.sent.filter(message => message.event === "hide-site").length, 1);
  const told = value => h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "usage-modes", ...ready(value) });
  told(true);
  assert.deepEqual(h.tiles(), []);
  told(false);
  assert.equal(h.tiles().length, 1, "the popup's switch undoes it without a reload");
});

test("a site hidden in an incognito tab shows no button before the worker has named it", async () => {
  let answer;
  const h = contentHarness({ incognito: true, reply: message => message.event === "usage-modes" ? new Promise(resolve => { answer = resolve; }) : { ok: true } });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(h.tiles(), []);
  answer({ status: "ready", usageModes: { video: true, file: true, audio: true }, tabHost: "site.example", hiddenInPrivate: true });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(h.tiles(), []);
});

test("a site hidden from the tile shows its button again once the popup's switch is turned back", async () => {
  const { h, open } = await tileMenuHarness();
  h.gesture(open().childNodes[2]);
  await new Promise(resolve => setImmediate(resolve));
  h.storageListener()({ hiddenHosts: { newValue: ["site.example"] } }, "local");
  assert.deepEqual(h.tiles(), []);
  h.storageListener()({ hiddenHosts: { newValue: [] } }, "local");
  assert.equal(h.tiles().length, 1, "without a reload, as the entry's own hint promises");
});

test("hiding the button on a site keeps noticing what its player loads", async () => {
  const h = contentHarness({ hiddenHosts: ["site.example"],
    reply: message => message.event === "subtitle" ? { observed: true } : { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  vm.runInContext("globalThis.performance={getEntriesByName:()=>[]}", h.context);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(h.tiles(), []);
  assert.equal(h.window.posted.at(-1).enabled, true, "the page's observer goes on");
  h.window.listeners.message({ source: h.window, data: { channel: "ssdownload-observed-subtitle", url: "https://cdn.example/film.en.vtt" } });
  await new Promise(resolve => setImmediate(resolve));
  h.fireTimers();
  const reported = h.sent.filter(message => message.event === "scan").at(-1);
  assert.deepEqual([...reported.players[0].tracks].map(track => track.url), ["https://cdn.example/film.en.vtt"]);
  h.storageListener()({ detectionEnabled: { newValue: false } }, "local");
  assert.equal(h.window.posted.at(-1).enabled, false, "the Detection switch still ends it");
});

test("hiding a site covers the players other hosts embed in it, chosen in the popup or on the tile", async () => {
  const worker = backgroundHarness();
  // The player's document: the worker answers it for frame 2 of the tab that shows site.example.
  const embedded = async hiddenHosts => {
    const h = contentHarness({ hiddenHosts, location: { href: "https://player.example/embed/1", origin: "https://player.example", hostname: "player.example" },
      reply: message => worker.content(message, 7, 2, "Film", "https://site.example/watch") });
    await vm.runInContext("refreshUsageModes()", h.context);
    return h;
  };
  const hidden = await embedded(["site.example"]);
  assert.deepEqual(hidden.tiles(), [], "the popup's choice for the tab's site");

  const h = await embedded([]);
  const [tile] = h.tiles();
  h.gesture(tile.options);
  h.gesture(h.menu().childNodes[2]);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(JSON.parse(JSON.stringify(h.storageWrites)), [{ hiddenHosts: ["site.example"] }], "the tile stores the host the popup shows");
});

test("an unchanged page reports its players again when it comes back or the worker asks", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await new Promise(resolve => setImmediate(resolve));
  const scans = () => h.sent.filter(message => message.event === "scan").length;
  const before = scans();
  h.window.listeners.pageshow?.({ persisted: false });
  assert.equal(scans(), before, "a page that has just loaded reported itself");
  h.window.listeners.pageshow?.({ persisted: true });
  assert.equal(scans(), before + 1, "a page restored from the back/forward cache");
  h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "report" });
  assert.equal(scans(), before + 2, "a page whose record the worker has dropped");
  assert.equal(h.sent.at(-1).players.length, 1);
});

test("every document ties its observer to a value of its own, so no value is shared between sites", async () => {
  const token = async () => {
    const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true }, observerToken: "one-value-for-every-site" } });
    await new Promise(resolve => setImmediate(resolve));
    const written = h.document.documentElement.attributes["data-ssdownload-observer-token"];
    assert.ok(written);
    assert.equal(h.window.posted.at(-1).token, written, "the page's observer accepts the controls of this document");
    return written;
  };
  assert.notEqual(await token(), await token());
});

test("opening a page puts neither a log line of the page nor a host in the desktop's log", async () => {
  for (const detectionEnabled of [true, false]) {
    const page = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
    await new Promise(resolve => setImmediate(resolve));
    const h = backgroundHarness({ local: { detectionEnabled } });
    for (const message of page.sent) await h.content(message);
    await vm.runInContext("SSDownloadEvents.flush()", h.context);
    assert.deepEqual(h.logs.flat().filter(entry => entry.host || entry.event.startsWith("ext.content")), [], `detection ${detectionEnabled}`);
  }
});

test("a press elsewhere or Escape closes the tile menu, and Enter on the trigger opens it", async () => {
  const { h, trigger, open } = await tileMenuHarness();
  const elsewhere = h.document.createElement("div");
  assert.ok(open());
  h.gesture(elsewhere, "pointerdown");
  assert.equal(h.menu(), undefined, "a press on the page closes the menu");
  assert.ok(open());
  h.gesture(elsewhere, "keydown", { key: "Escape" });
  assert.equal(h.menu(), undefined, "Escape closes the menu");
  h.press(trigger, "Enter");
  assert.ok(h.menu(), "the keyboard opens the menu too");
});

test("the tile's menu is worked with the keyboard and gives the focus back", async () => {
  const { h, tile, trigger } = await tileMenuHarness();
  assert.equal(tile.button.contains(trigger), false, "the download button is announced by its own text alone");
  const pageKeys = [];
  h.document.addEventListener("keydown", event => pageKeys.push(event.key), true);
  h.press(trigger, "Enter");
  const items = [...h.menu().childNodes];
  assert.equal(items.indexOf(h.focused()), 0);
  const after = key => { h.press(h.focused(), key); return items.indexOf(h.focused()); };
  assert.deepEqual(["ArrowDown", "ArrowDown", "ArrowDown", "ArrowUp", "Home", "End"].map(after), [1, 2, 0, 2, 0, 2]);
  h.press(h.focused(), "Escape");
  assert.equal(h.menu(), undefined);
  assert.ok(h.focused() === trigger, "closing the menu returns to the button that opened it");
  assert.deepEqual(pageKeys, [], "the page's hotkeys do not act on the menu's keys");
});

test("pressing the tile with the pointer leaves the keyboard focus on the page", async () => {
  const { h, tile } = await tileMenuHarness();
  const player = h.document.createElement("div");
  player.tabIndex = 0;
  h.document.documentElement.appendChild(player);
  player.focus();
  for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) h.gesture(tile.button, type);
  assert.equal(h.sent.at(-1).event, "download-video");
  assert.ok(h.document.activeElement === player, "the next Space is the player's");
  const pageSaw = [];
  for (const type of ["keypress", "dblclick"]) h.window.addEventListener(type, event => pageSaw.push(event.type), true);
  h.gesture(tile.button, "keypress", { key: " " });
  h.gesture(tile.button, "dblclick");
  assert.deepEqual(pageSaw, [], "no hotkey or double click of the page fires on the tile");
});

// A player element at a place of its own, inside `parentElement` when it has one.
function playerAt(rect, parentElement = null) {
  return {
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO", rect, parentElement,
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { const { left, top, width, height } = this.rect; return { left, top, width, height, right: left + width, bottom: top + height }; },
    checkVisibility() { return true; }
  };
}
const spots = h => h.tiles().map(tile => [parseFloat(tile.box.style.left), parseFloat(tile.box.style.top)]);

test("the tile follows a player that the page's layout moved", async () => {
  const player = playerAt({ left: 10, top: 20, width: 640, height: 360 });
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [player] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  assert.deepEqual(spots(h), [[18, 28]]);
  // Content above the player pushes it down; nothing scrolls and the player itself is the same.
  player.rect = { left: 10, top: 320, width: 640, height: 360 };
  h.fireTimers();
  assert.deepEqual(spots(h), [[18, 328]]);
});

test("a player that a carousel cuts off has a tile only where the tile fits on what is shown", async () => {
  const box = { computed: { overflowX: "hidden", overflowY: "hidden" }, querySelectorAll: () => [], matches: () => false,
    getBoundingClientRect: () => ({ left: 0, top: 0, right: 400, bottom: 170, width: 400, height: 170 }) };
  const players = [0, 300, 600].map(left => playerAt({ left, top: 0, width: 300, height: 170 }, box));
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": players } });
  await vm.runInContext("refreshUsageModes()", h.context);
  // The second player shows 100 px and the third nothing: their tiles would stand on the page beside the carousel.
  assert.deepEqual(spots(h), [[8, 8]]);
  players.forEach((player, index) => { player.rect = { left: index * 300 - 300, top: 0, width: 300, height: 170 }; });
  h.window.listeners.scroll();
  h.frame();
  assert.deepEqual(spots(h), [[8, 8]], "the carousel moved on: now the second player has it");
  assert.equal(h.tiles().length, 1);
});

test("scrolling moves the tiles without searching the document again", async () => {
  const player = playerAt({ left: 10, top: 300, width: 640, height: 360 });
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true }, nodes: { "video, audio": [player] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  h.frame();
  const before = h.searches();
  player.rect = { left: 10, top: 100, width: 640, height: 360 };
  h.window.listeners.scroll();
  h.frame();
  assert.deepEqual(spots(h), [[18, 108]]);
  assert.equal(h.searches(), before);

  const container = playerAt({ left: 40, top: 200, width: 690, height: 388 });
  const page = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true },
    nodes: { "video, audio": [], '[class*="player" i]': [container] } });
  await vm.runInContext("refreshUsageModes()", page.context);
  page.frame();
  const pageBefore = page.searches();
  container.rect = { left: 40, top: 60, width: 690, height: 388 };
  page.window.listeners.scroll();
  page.frame();
  assert.deepEqual(spots(page), [[48, 68]], "the page's own tile moves with its player container");
  assert.equal(page.searches(), pageBefore);
});

test("a page that rewrites its document keeps a tile that works", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [playerAt({ left: 10, top: 20, width: 640, height: 360 })] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  h.nodes["video, audio"] = [playerAt({ left: 0, top: 0, width: 640, height: 360 })];
  h.rewrite();
  h.fireTimers();
  const [tile] = h.tiles();
  assert.ok(tile, "the new document's player has its tile");
  h.gesture(tile.button);
  assert.equal(h.sent.at(-1).event, "download-video");
  const seen = h.window.posted.length;
  h.storageListener()({ detectionEnabled: { newValue: false } }, "local");
  assert.equal(h.window.posted.length, seen + 1);
  assert.equal(h.window.posted.at(-1).token, h.document.documentElement.attributes["data-ssdownload-observer-token"], "the page's observer still accepts the controls");
});

test("after an extension update the script on an open page stops, and its tile says to reload the page", async () => {
  const updated = async () => {
    const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(h.window.posted.at(-1).enabled, true);
    const [tile] = h.tiles();
    h.invalidate();
    return { h, tile };
  };
  const told = h => {
    assert.match(h.status(), /sayfayı yeniden yükleyin/);
    assert.deepEqual(h.tiles(), [], "a tile that can do nothing is gone");
    assert.deepEqual(h.running(), { intervals: 0, observers: 0 });
    assert.equal(h.window.posted.at(-1).enabled, false, "the page has its own functions back");
    h.frame();
    assert.equal(h.status(), null);
  };
  const pressed = await updated();
  pressed.h.gesture(pressed.tile.button);
  await new Promise(resolve => setImmediate(resolve));
  told(pressed.h);

  // Nobody presses the tile: the next scan notices, and the tile waits with its message.
  const idle = await updated();
  idle.h.fireTimers();
  assert.deepEqual(idle.h.running(), { intervals: 0, observers: 0 }, "nothing scans or watches the page any more");
  assert.equal(idle.h.window.posted.at(-1).enabled, false);
  const searches = idle.h.searches();
  idle.h.fireTimers();
  idle.h.listeners.play?.();
  assert.equal(idle.h.searches(), searches);
  assert.equal(idle.h.status(), null);
  idle.h.gesture(idle.tile.options);
  told(idle.h);
});

test("a player scrolled out of view sideways keeps no tile at the viewport edge", async () => {
  const player = (left, right) => ({
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO",
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { return { left, top: 20, right, bottom: 380, width: 640, height: 360 }; },
    checkVisibility() { return true; }
  });
  const tilesOf = async media => {
    const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [media] } });
    await vm.runInContext("refreshUsageModes()", h.context);
    return h.tiles().length;
  };
  assert.equal(await tilesOf(player(10, 650)), 1, "a player in view keeps its tile");
  // The tile's left edge is clamped to the viewport, so without this it would sit at x=0 for a
  // player that a carousel moved entirely off the left side.
  assert.equal(await tilesOf(player(-700, -60)), 0, "a player left of the viewport has no tile");
  assert.equal(await tilesOf(player(1400, 2040)), 0, "a player right of the viewport has no tile");
});

test("a dragged placement keeps the tile on the part of a tall player that is on screen", async () => {
  const tall = {
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO",
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { return { left: 10, top: 60, right: 1110, bottom: 1260, width: 1100, height: 1200 }; },
    checkVisibility() { return true; }
  };
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [tall] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  // Dropped on a player's bottom edge in another tab; this window is 800 px high and the tile 36 px.
  h.storageListener()({ tilePlacement: { newValue: { x: 0, y: 1 } } }, "local");
  assert.deepEqual([parseFloat(tile.box.style.left), parseFloat(tile.box.style.top)], [10, 764]);
});

test("media under visibility: hidden is reported as concealed and gets no tile", async () => {
  const preview = {
    srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: "VIDEO",
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { return { left: 10, top: 20, right: 650, bottom: 380, width: 640, height: 360 }; },
    checkVisibility(options) { return options?.visibilityProperty !== true; }
  };
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [preview] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  assert.equal(JSON.parse(vm.runInContext("JSON.stringify(players())", h.context))[0].concealed, true);
  assert.deepEqual(h.tiles(), []);
});

test("a film the page hides while an advertisement plays in its place keeps its tile, a seek-bar preview gets none", async () => {
  const hidden = rect => Object.assign(playerAt(rect), { currentTime: 0, paused: true, checkVisibility(options) { return options?.visibilityProperty !== true; } });
  const film = hidden({ left: 40, top: 70, width: 780, height: 440 }), preview = hidden({ left: 300, top: 400, width: 160, height: 90 });
  const advert = Object.assign(playerAt({ left: 50, top: 80, width: 760, height: 420 }), { currentSrc: "https://ads.example/one.mp4", currentTime: 2, paused: false,
    getAttribute(name) { return name === "title" ? "Advertisement" : null; } });
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [advert, film, preview] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const concealed = () => JSON.parse(vm.runInContext("JSON.stringify(players())", h.context)).map(player => player.concealed);
  assert.deepEqual(concealed(), [false, false, true]);
  assert.deepEqual(spots(h), [[48, 78]], "the one tile stands on the film");
  h.gesture(h.tiles()[0].button);
  assert.deepEqual([h.sent.at(-1).event, h.sent.at(-1).playerId], ["download-video", vm.runInContext("players()", h.context)[1].id]);
  advert.paused = true;
  assert.deepEqual(concealed(), [false, false, true], "the user paused the advertisement");
  Object.assign(advert, { currentTime: 0 });
  assert.deepEqual(concealed(), [false, true, true], "no advertisement was started");
  Object.assign(advert, { paused: false, getAttribute: () => null });
  assert.deepEqual(concealed(), [false, true, true], "beside a player that is no advertisement");
});

// An element as the walk out of a document needs it: its boxes, and the shadow root's `host` or the `frameElement` around the outermost.
function boxAt(fields, parentElement = null) {
  const outermost = node => { while (node.parentElement) node = node.parentElement; return node; };
  const attribute = (node, name) => name === "id" ? node.id : node.attributes?.[name];
  const fits = (node, part) => { const [, name, how, value] = /^\[([\w-]+)(?:([\^*]?)="([^"]*)"(?: i)?)?\]$/.exec(part), own = attribute(node, name);
    return own !== undefined && (value === undefined || (how === "^" ? own.startsWith(value) : how === "*" ? own.includes(value) : own === value)); };
  return { id: "", className: "", parentElement, querySelectorAll: () => [],
    closest(selector) { for (let at = this; at; at = at.parentElement) if (selector.split(", ").some(part => /^\[/.test(part) && fits(at, part))) return at; return null; },
    getRootNode() { return { host: outermost(this).host }; },
    get ownerDocument() { return { defaultView: { frameElement: outermost(this).frameElement ?? null } }; }, ...fields };
}
// How many tiles a document draws for one player at `currentSrc` inside `parentElement`.
async function tilesFor(currentSrc, { parentElement = null, location, top } = {}) {
  const media = playerAt({ left: 10, top: 20, width: 640, height: 360 });
  Object.defineProperties(media, Object.getOwnPropertyDescriptors(boxAt({ currentSrc }, parentElement)));
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, nodes: { "video, audio": [media] }, ...(location ? { location } : {}) });
  if (top) Object.assign(h.window, { self: h.window, top });
  await vm.runInContext("refreshUsageModes()", h.context);
  return h.tiles().length;
}

test("a player that an ad script writes into frames of its own in the page's ad slot gets no tile", async () => {
  // The player stands in a frame, and the frame in `around` of the document outside.
  const framed = (inner, around) => tilesFor("https://cdn.example/one.mp4", { parentElement: boxAt({ id: inner, frameElement: around }) });
  const slot = boxAt({ id: "sidebar", attributes: { "data-ad-slot": "one" } });
  assert.equal(await framed("vpaid-container", boxAt({ id: "frame" }, slot)), 0);
  assert.equal(await framed("player", boxAt({ id: "vpaidjs-frame" }, slot)), 0);
  assert.equal(await framed("player", boxAt({ id: "frame" }, slot)), 1, "an ad slot alone is one sign");
  assert.equal(await framed("vpaid-container", boxAt({ id: "frame" }, boxAt({ id: "main" }))), 1, "the ad interface alone is one sign");
});

test("a player whose file comes from an ad server gets no tile without any other sign", async () => {
  assert.equal(await tilesFor("https://media.adserver.example/one.mp4"), 0);
  assert.equal(await tilesFor("https://cdn.example/advertisement/one.mp4"), 1, "a word in the path is one sign");
  // The same address in a web component that stands in the page's ad box.
  assert.equal(await tilesFor("https://cdn.example/advertisement/one.mp4", { parentElement: boxAt({ id: "player", host: boxAt({ id: "ad-container" }) }) }), 0);
});

test("a site whose own host holds the name of an ad server keeps its tiles", async () => {
  const at = (host, ancestorOrigins) => ({ href: `https://${host}/watch`, origin: `https://${host}`, hostname: host, ancestorOrigins });
  for (const host of ["www.advertisement.example", "www.adserver.example"]) {
    assert.equal(await tilesFor(`blob:https://${host}/film`, { location: at(host) }), 1, "a blob source of the page");
    assert.equal(await tilesFor(`https://media.${host}/film.mp4`, { location: at(host) }), 1, "a file of the site");
    assert.equal(await tilesFor("blob:https://player.example/film", { location: at("player.example", [`https://${host}`]), top: {} }), 1, "a player in a frame of the site");
  }
});

test("a form around the player whose controls are named like the form's own functions keeps the tile", async () => {
  const control = { tagName: "INPUT" };
  const form = boxAt({ id: "search", matches: control, closest: control, getRootNode: control, ownerDocument: control }, boxAt({ id: "page" }));
  assert.equal(await tilesFor("https://cdn.example/film.mp4", { parentElement: form }), 1);
});

test("a player in a frame of an ad server gets no tile, one in any other frame does", async () => {
  const at = async (origin, ancestorOrigins, referrer = "") => {
    const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } }, location: { href: `${origin}/embed/1`, origin, hostname: new URL(origin).hostname, ancestorOrigins },
      nodes: { "script[src]": [{ src: "https://video.example/player.js" }] } });
    h.document.referrer = referrer;
    h.window.self = h.window;
    h.window.top = { self: {} };
    await vm.runInContext("refreshUsageModes()", h.context);
    return [h.tiles().length, vm.runInContext("collectPlayerSignals().playerScripts", h.context)];
  };
  const ads = "https://creatives.adserver.example", site = "https://site.example", video = "https://video.example";
  assert.deepEqual(await at(video, [ads, site]), [0, false], "the ad server's document holds the player's");
  assert.deepEqual(await at(ads, [site]), [0, false], "the ad server's own document");
  assert.deepEqual(await at(video, undefined, `${ads}/`), [0, false], "a browser that names no ancestors");
  assert.deepEqual(await at(video, [site]), [1, true]);
  assert.deepEqual(await at(video, undefined, `${site}/advertisement/film`), [1, true], "a page is no ad server for a word in its path");
});

test("a document without a media element offers its own page and drops the offer with the page", async () => {
  // The double has no media element at all: only the embed address an iframe names.
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true },
    nodes: { "video, audio": [], "iframe": [{ src: "https://player.example/embed/one" }] } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  assert.equal(tile?.button.textContent, "Sayfayı SSDownload ile indir", "the page candidate is offered with the product's own wording");
  // The tile submits from the shield: the page's gesture is the click the browser delivers,
  // walked from the window down to the tile.
  h.gesture(tile.button);
  const handoff = h.sent.at(-1);
  assert.equal(handoff.event, "download-page", "the page tile must hand the document over");
  assert.equal(handoff.pageUrl, "https://site.example/watch", "the page's own address is the offered source");
});

test("every title the content script reports comes with the names the document declares for its site", async () => {
  const ready = { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true };
  const meta = {
    'meta[property="og:site_name"]': [{ content: " Moviehub " }],
    'meta[name="application-name"]': [{ content: "Moviehub" }]
  };
  // The reports of a document are data of the content script's realm.
  const reported = (h, events) => h.sent.filter(message => events.includes(message.event)).map(message => [message.event, JSON.stringify(message.siteNames)]);
  const player = contentHarness({ reply: ready, nodes: meta });
  await vm.runInContext("refreshUsageModes()", player.context);
  player.gesture(player.tiles()[0].button);
  const video = reported(player, ["scan", "download-video"]);
  assert.ok(video.some(([event]) => event === "scan") && video.some(([event]) => event === "download-video"), "the scan and the tile's own message are reported");
  assert.ok(video.every(([, names]) => names === '["Moviehub"]'), "a name is trimmed and reported once");
  const page = contentHarness({ reply: ready, nodes: { ...meta, "video, audio": [], "iframe": [{ src: "https://player.example/embed/one" }] } });
  await vm.runInContext("refreshUsageModes()", page.context);
  page.gesture(page.tiles()[0].button);
  assert.deepEqual(reported(page, ["download-page"]), [["download-page", '["Moviehub"]']]);
  const bare = contentHarness({ reply: ready });
  assert.deepEqual(reported(bare, ["scan"]).at(0), ["scan", "[]"], "a document that declares none reports none");
});

test("the page tile is drawn only while the desktop offers site entries", async () => {
  const ready = (extra = {}) => ({ status: "ready", usageModes: { video: true, file: true, audio: true }, ...extra });
  // A document with no media element of its own: the player markup is all it reports, which
  // is exactly the document the page tile exists for.
  const signals = { nodes: { "video, audio": [], "iframe": [{ src: "https://player.example/embed/one" }] } };
  const drawn = async extra => {
    const h = contentHarness({ reply: ready(extra), ...signals });
    await vm.runInContext("refreshUsageModes()", h.context);
    return h;
  };
  const labels = h => h.tiles().map(tile => tile.button.textContent);

  assert.deepEqual(labels(await drawn({ siteEntries: false })), [], "a desktop that does not offer site entries draws no page tile");
  assert.deepEqual(labels(await drawn()), [], "a missing flag means off");

  const h = await drawn({ siteEntries: true });
  assert.deepEqual(labels(h), ["Sayfayı SSDownload ile indir"], "the offered page tile keeps the product's own wording");
  // The refresh that follows a capability change reaches the open page: the tile is
  // withdrawn and restored without a reload.
  h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "usage-modes", ...ready({ siteEntries: false }) });
  assert.deepEqual(labels(h), [], "the tile must be withdrawn when the desktop stops offering site entries");
  h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "usage-modes", ...ready({ siteEntries: true }) });
  assert.equal(labels(h).length, 1, "and restored when the desktop offers them again");
});

test("one page offer per tab: a frame document keeps its media tile only", async () => {
  const ready = { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true };
  const frames = [{ src: "https://player.example/embed/one" }, { src: "https://player.example/embed/two" }];
  const nested = { "video, audio": [], "iframe": frames, "iframe, frame, embed, object": frames };

  // The tab's own document: player markup, no media element, nested player frames.
  const top = contentHarness({ reply: ready, nodes: nested });
  await vm.runInContext("refreshUsageModes()", top.context);
  const topPages = top.tiles().filter(tile => tile.button.textContent === "Sayfayı SSDownload ile indir");
  assert.equal(topPages.length, 1, "a page with nested player frames keeps exactly one page offer");

  // The same document standing in a frame: it is not the tab the page offer belongs to, and
  // the manifest injects this script into every frame, so this is where the second offer came from.
  const frame = contentHarness({ reply: ready, nodes: nested });
  frame.window.self = frame.window;
  frame.window.top = { self: {} };
  await vm.runInContext("refreshUsageModes()", frame.context);
  assert.equal(frame.tiles().length, 0, "a frame document draws no page offer of its own");

  // A frame that renders a media element of its own keeps that player's affordance.
  const player = contentHarness({ reply: ready });
  player.window.self = player.window;
  player.window.top = { self: {} };
  await vm.runInContext("refreshUsageModes()", player.context);
  assert.deepEqual(player.tiles().map(tile => tile.button.textContent), ["Bu videoyu indir"], "the in-player affordance still stands in the frame");
});

test("the page markup capture is bounded, leaves our own controls out, and answers nothing it cannot read", () => {
  const h = contentHarness();
  const ask = () => {
    const answers = [];
    h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "page-html" }, {}, value => answers.push(value));
    return JSON.stringify(answers.at(-1));
  };
  // A page the extension cannot read reports nothing rather than an empty page.
  assert.equal(ask(), "{}", "a document that cannot serialize itself answers with nothing");
  const removed = [];
  const capture = copy => { h.document.implementation = { createHTMLDocument: () => ({ importNode: () => copy }) }; };
  capture({
    querySelectorAll: selector => selector.includes("[data-ssdownload-tile]") ? [{ remove() { removed.push("tile"); } }] : [],
    outerHTML: "<html><body>sayfa</body></html>"
  });
  vm.runInContext('location.href="about:blank"', h.context);
  assert.equal(ask(), "{}", "about:blank has no page markup to report");
  vm.runInContext('globalThis.performance={getEntriesByType:()=>[{responseStatus:503}]}', h.context);
  vm.runInContext('location.href="https://site.example/watch"', h.context);
  assert.equal(ask(), "{}", "a document that answered with an error has no page markup to report");
  vm.runInContext('globalThis.performance={getEntriesByType:()=>[]}', h.context);
  assert.equal(ask(), JSON.stringify({ html: "<html><body>sayfa</body></html>" }), "the document's own markup is the report");
  assert.deepEqual(removed, ["tile"], "the extension's own affordances are never part of the page's markup");
  // An oversized page is cut at the bound, between two characters, with the marker stating it.
  capture({ querySelectorAll: () => [], outerHTML: "ş".repeat(200000) });
  const truncated = JSON.parse(ask()).html;
  assert.equal(typeof truncated, "string");
  assert.equal(truncated.endsWith("<!-- ssdownload:page-html-truncated -->"), true, "a cut capture states the cut");
  assert.ok(Buffer.byteLength(truncated, "utf8") <= 192 * 1024, "the capture never exceeds the bound");
  assert.equal(/[\uD800-\uDFFF]/.test(truncated), false, "the cut lands between two characters");
});

test("the links of a document are collected once each, resolved, with a readable label", () => {
  const link = (href, { text = "", base = "https://site.example/list/index.html", image = null, ...attributes } = {}) => ({ baseURI: base, textContent: text,
    getAttribute: name => name === "href" ? href : attributes[name] ?? null,
    querySelector: selector => selector === "img[alt]" && image ? { getAttribute: () => image } : null });
  const selector = "a[href], area[href]";
  const root = { nodeType: 11, querySelectorAll: wanted => wanted === selector ? [link("https://cdn.example/inside.zip", { text: "In a component" })] : [], addEventListener() {} };
  // A form with two controls named shadowRoot answers with their list.
  const form = { shadowRoot: [{}, {}] };
  const nodes = { "*": [form, { shadowRoot: root }], [selector]: [
    link("https://me:secret@site.example/private.zip", { text: "With a password" }), link(`/${"x".repeat(16384)}.zip`, { text: "Too long" }),
    link("../files/a.zip", { text: "  First\n   part " }), link("/files/a.zip#copy", { text: "again" }),
    link("ftp://ftp.example/b.iso", { title: "Disc image" }), link("c.zip", { image: "Cover" }),
    link("d.zip"), link("https://site.example/list/d.zip", { text: "Named later" }),
    link("#top", { text: "Up" , base: "https://site.example/watch" }), link("javascript:void 0", { text: "Script" }), link("http://[bad", { text: "Broken" }), link("mailto:me@site.example")
  ] };
  const h = contentHarness({ nodes });
  const ask = limit => {
    const answers = [];
    h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "page-links", limit }, {}, value => answers.push(value));
    return JSON.parse(JSON.stringify(answers[0]));
  };
  assert.deepEqual(ask(2000), { truncated: false, links: [
    { url: "https://site.example/files/a.zip", label: "First part" }, { url: "ftp://ftp.example/b.iso", label: "Disc image" },
    { url: "https://site.example/list/c.zip", label: "Cover" }, { url: "https://site.example/list/d.zip", label: "Named later" },
    { url: "https://cdn.example/inside.zip", label: "In a component" }
  ] });
  assert.equal(ask(5).truncated, false, "addresses the desktop refuses take no place");
  const cut = ask(2);
  assert.deepEqual([cut.links.length, cut.truncated], [2, true]);
});

test("the page markup capture starts nothing in the page", () => {
  const h = contentHarness();
  // A copy made in the live document plays: its video loads, its custom elements are constructed.
  const started = [];
  const copy = { querySelectorAll: () => [], outerHTML: "<html><body>sayfa</body></html>" };
  h.document.documentElement.cloneNode = () => { started.push("live copy"); return copy; };
  h.document.importNode = h.document.documentElement.cloneNode;
  h.document.implementation = { createHTMLDocument: () => ({ importNode: (node, deep) => node === h.document.documentElement && deep ? copy : null }) };
  const answers = [];
  h.runtimeMessages.listeners[0]({ channel: "ssdownload-background", command: "page-html" }, {}, value => answers.push(value));
  assert.equal(answers[0].html, "<html><body>sayfa</body></html>");
  assert.deepEqual(started, []);
});

test("a page offer keeps off the embedded player's own corner", async () => {
  const ready = { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true };
  // The wrapper the container selector matches starts on the embed's own top-left corner,
  // as the live reproduction measured the pair (iframe 690x388 at 152.5,339): the anchored
  // tile would land on the corner the embedded document's own content script stands its
  // tile on, and this document's tile is painted above the frame it covers.
  const onPlayer = { left: 152.5, top: 339, right: 842.5, bottom: 727, width: 690, height: 388 };
  const embed = rect => ({ src: "https://player.example/embed/one", title: "", getBoundingClientRect: () => rect, checkVisibility: () => true });
  const wrapper = rect => ({ tagName: "DIV", getBoundingClientRect: () => rect, checkVisibility: () => true });
  const tileFor = async fixture => {
    const h = contentHarness({ reply: ready, nodes: { "video, audio": [], "iframe": [fixture.embed], "iframe, frame, embed, object": [fixture.embed], '[class*="player" i]': [fixture.wrapper] } });
    await vm.runInContext("refreshUsageModes()", h.context);
    return h.tiles()[0];
  };
  const covered = await tileFor({ embed: embed(onPlayer), wrapper: wrapper(onPlayer) });
  assert.equal(covered?.button.textContent, "Sayfayı SSDownload ile indir", "a covered corner moves the offer, it never withdraws it");
  assert.equal(covered.box.style.left, "auto", "the offer must not anchor onto the embedded player");
  assert.equal(covered.box.style.right, "8px", "the offer stands on the viewport corner instead");
  assert.equal(covered.box.style.top, "8px", "the corner placement keeps its own margin");
  // A container of this document's own keeps the anchored offer, frame or not.
  const own = await tileFor({ embed: embed({ left: 900, top: 60, right: 1200, bottom: 400, width: 300, height: 340 }),
    wrapper: wrapper({ left: 40, top: 200, right: 730, bottom: 588, width: 690, height: 388 }) });
  assert.equal(own.box.style.right, "auto", "a container this document renders keeps the tile on itself");
  assert.equal(own.box.style.left, "48px", "the tile stands on the container's corner");
  assert.equal(own.box.style.top, "208px", "the tile stands on the container's corner");
});

test("a rejected in-page action is stated on the page's own status surface and expires", async () => {
  const message = "Bu oynatıcının medya isteği henüz yakalanamadı";
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true }, error: message } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  assert.ok(tile, "the ready state must publish one affordance");
  h.gesture(tile.button);
  // The refusal is the reply to the submission the gesture made, so it is stated once the
  // promise the tile holds has settled.
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(h.status(), message, "the failure must be stated on the page, not on the action label");
  assert.equal(tile.button.textContent, "Bu videoyu indir", "the affordance must keep the action label it acts on");
  h.fireTimers();
  assert.equal(h.status(), null, "the message must clean itself up when its window ends");
});

test("a page's own capture handler cannot take the tile's gesture", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  assert.ok(tile, "the ready state must publish one affordance");
  // A script of the document registers after the content script, exactly where a player's
  // own pop-under handler stands: on the window and on the document, in the capture phase,
  // and it consumes whatever it is handed.
  const pageSaw = [];
  const popunders = [];
  const consume = event => { pageSaw.push(event.type); popunders.push("pop-under"); event.stopImmediatePropagation(); };
  h.window.addEventListener("click", consume, true);
  h.window.addEventListener("pointerdown", consume, true);
  h.document.addEventListener("click", consume, true);
  h.document.addEventListener("click", consume);
  for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) {
    const event = h.gesture(tile.button, type);
    assert.equal(event.defaultPrevented, type === "mousedown", `${type}: only the press's own default, taking the keyboard focus, is cancelled`);
  }
  assert.deepEqual(pageSaw, [], "the page's handlers must never see the tile's gesture");
  assert.deepEqual(popunders, [], "no pop-under can be opened out of the tile's click");
  const handoff = h.sent.at(-1);
  assert.equal(handoff.event, "download-video", "the tile still hands its candidate over");
  const scan = h.sent.find(message => message.event === "scan");
  assert.equal(handoff.playerId, scan.players[0].id, "the submission is the player this tile stands on");
});

test("a tile dragged off the player's corner stays where it was dropped on every player", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  const at = () => [parseFloat(tile.box.style.left), parseFloat(tile.box.style.top)];
  const downloads = () => h.sent.filter(message => message.event === "download-video").length;
  // The player spans 10..650 x 20..380; the tile (147x36) starts 8 px inside its corner.
  assert.deepEqual(at(), [18, 28]);

  h.gesture(tile.button, "pointerdown", { clientX: 20, clientY: 30 });
  h.gesture(tile.button, "pointermove", { clientX: 320, clientY: 230 });
  assert.deepEqual(at(), [318, 228], "the tile follows the pointer");
  // A second finger, or input a page script dispatches, neither moves nor drops the tile.
  const before = h.storageWrites.length;
  h.gesture(tile.button, "pointermove", { clientX: 600, clientY: 300, pointerId: 2 });
  h.gesture(tile.button, "pointerup", { clientX: 600, clientY: 300, pointerId: 2 });
  h.gesture(tile.button, "pointermove", { clientX: 600, clientY: 300, isTrusted: false });
  h.gesture(tile.button, "pointerup", { clientX: 600, clientY: 300, isTrusted: false });
  assert.deepEqual(at(), [318, 228]);
  assert.equal(h.storageWrites.length, before);
  h.gesture(tile.button, "pointerup", { clientX: 320, clientY: 230 });
  h.gesture(tile.button, "click", { clientX: 320, clientY: 230 });
  assert.equal(downloads(), 0, "releasing a drag does not start a download");
  const saved = h.storageWrites.at(-1).tilePlacement;
  assert.ok(Math.abs(saved.x - 308 / 493) < 1e-9 && Math.abs(saved.y - 208 / 324) < 1e-9, JSON.stringify(saved));
  vm.runInContext("updateOverlays()", h.context);
  assert.deepEqual(at(), [318, 228], "a later layout pass keeps the dropped spot");

  // A press that moves less than 5 px is still a click.
  h.gesture(tile.button, "pointerdown", { clientX: 320, clientY: 230 });
  h.gesture(tile.button, "pointermove", { clientX: 323, clientY: 232 });
  h.gesture(tile.button, "pointerup", { clientX: 323, clientY: 232 });
  h.gesture(tile.button, "click", { clientX: 323, clientY: 232 });
  assert.equal(downloads(), 1);
  assert.deepEqual(at(), [318, 228]);

  // The placement is shared through storage: another tab's drop to the far corner moves this tile.
  h.storageListener()({ tilePlacement: { newValue: { x: 1, y: 1 } } }, "local");
  assert.deepEqual(at(), [503, 344]);

  // A drag the browser cancels (a touch taken for scrolling) saves nothing and puts the tile back.
  const writes = h.storageWrites.length;
  h.gesture(tile.button, "pointerdown", { clientX: 510, clientY: 350 });
  h.gesture(tile.button, "pointermove", { clientX: 410, clientY: 250 });
  h.gesture(tile.button, "pointercancel", { clientX: 410, clientY: 250 });
  assert.equal(h.storageWrites.length, writes);
  assert.deepEqual(at(), [503, 344]);
  h.gesture(tile.button, "pointerdown", { clientX: 510, clientY: 350 });
  h.gesture(tile.button, "pointerup", { clientX: 510, clientY: 350 });
  h.gesture(tile.button, "click", { clientX: 510, clientY: 350 });
  assert.equal(downloads(), 2, "the next press still activates the tile");
});

test("the shield leaves the page's own controls and phases alone", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  const control = h.document.createElement("button");
  h.document.documentElement.appendChild(control);
  const pageSaw = [];
  const controlSaw = [];
  h.window.addEventListener("click", event => pageSaw.push(`window:${event.target === control}`), true);
  h.document.addEventListener("click", () => pageSaw.push("document"), true);
  control.addEventListener("pointerdown", () => controlSaw.push("pointerdown"));
  control.addEventListener("click", () => controlSaw.push("click"));
  h.gesture(control, "pointerdown");
  h.gesture(control, "click");
  assert.deepEqual(controlSaw, ["pointerdown", "click"], "a page control keeps its own phases");
  assert.deepEqual(pageSaw, ["window:true", "document"], "the page keeps its own capture handlers");
  assert.equal(h.sent.some(message => message.event === "download-video"), false, "another node's click is not the tile's");
  // Only the keys a tile acts on are the tile's; every other key stays the page's event.
  const pageKeys = [];
  h.window.addEventListener("keydown", () => pageKeys.push("window"), true);
  h.gesture(tile.button, "keydown", { key: "a" });
  h.gesture(tile.button, "keydown", { key: "Enter" });
  assert.deepEqual(pageKeys, ["window"], "typing over the tile still reaches the page");
});

test("one tile gesture submits once and still paints the tile's own states", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  const submissions = () => h.sent.filter(message => message.event === "download-video").length;
  const face = () => tile.box.style.background;
  h.gesture(tile.button, "pointerenter");
  h.gesture(tile.button, "pointerleave");
  const idle = face();
  h.gesture(tile.button, "pointerenter");
  const hover = face();
  assert.notEqual(hover, idle, "the pointer must still paint the tile on entry");
  h.gesture(tile.button, "pointerdown");
  const pressed = face();
  assert.notEqual(pressed, hover, "the press must still paint the pressed face");
  h.gesture(tile.button, "pointerup");
  assert.equal(face(), hover, "the release must keep the tile in its hover face");
  h.gesture(tile.button, "pointerleave");
  assert.equal(face(), idle, "leaving the tile must drop it back to its idle face");
  h.gesture(tile.button, "keydown", { key: " " });
  assert.notEqual(face(), idle, "the keyboard must still press the tile");
  h.gesture(tile.button, "keyup", { key: " " });
  assert.equal(face(), idle, "releasing the key must drop the pressed face");
  // The browser turns the gesture into one click; the tile submits from it, never beside it.
  h.gesture(tile.button, "click");
  assert.equal(submissions(), 1, "one gesture must submit exactly once");
  h.gesture(tile.button, "pointerdown");
  h.gesture(tile.options, "click");
  assert.equal(submissions(), 1);
  assert.equal(h.menu(), undefined, "a press that ends on another control activates neither");
  h.document.documentElement.focus();
  h.gesture(tile.button, "click", { detail: 0 });
  assert.equal(submissions(), 2, "a screen reader's click, which moves no focus and has no place, submits once too");
  h.gesture(tile.button, "click", { isTrusted: false });
  h.gesture(tile.button, "click", { isTrusted: false, detail: 0 });
  assert.equal(submissions(), 2, "a page-forged click is never the user's gesture");
});

test("a withdrawn or disabled tile submits nothing", async () => {
  const h = contentHarness({ reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", h.context);
  const [tile] = h.tiles();
  const submissions = () => h.sent.filter(message => message.event === "download-video").length;
  h.gesture(tile.button);
  assert.equal(submissions(), 1, "a visible tile is the offer");
  // The toolbar switch withdraws the affordance without removing it from the page.
  h.storageListener()({ detectionEnabled: { newValue: false } }, "local");
  assert.deepEqual(h.tiles(), [], "the switch must withdraw the affordance");
  h.gesture(tile.button);
  assert.equal(submissions(), 1, "a withdrawn tile is not an offer");
  h.storageListener()({ detectionEnabled: { newValue: true } }, "local");
  const [restored] = h.tiles();
  assert.ok(restored, "the switch must restore the affordance");
  restored.button.disabled = true;
  h.gesture(restored.button);
  assert.equal(submissions(), 1, "a disabled tile is not an offer");
});

test("switching discovery back on reports the page again", async () => {
  const h = contentHarness();
  await new Promise(resolve => setTimeout(resolve, 0));
  const before = h.sent.length;
  h.storageListener()({ detectionEnabled: { newValue: false } }, "local");
  assert.equal(h.sent.length, before, "disabling must not add a report");
  h.storageListener()({ detectionEnabled: { newValue: true } }, "local");
  assert.equal(h.sent.at(-1)?.event, "scan", "a fresh scan must make the page's sources available again");
});

test("page collector normalizes media, reports download links, and avoids duplicate scans", () => {
  const h = contentHarness();
  const collected = vm.runInContext("collectSources()", h.context);
  assert.deepEqual(collected.map(item => item.url).sort(), ["https://cdn.example/track.m4a", "https://files.example/report.pdf", "https://site.example/movie.mp4"]);
  assert.equal(collected.find(item => item.kind === "file").filename, "report.pdf");
  const afterInitial = h.sent.length;
  vm.runInContext('report("scan")', h.context);
  assert.equal(h.sent.length, afterInitial);
  h.listeners.play();
  assert.equal(h.sent.at(-1).event, "play");
});

// The page's scan carries the markup facts a player-less document still exposes; the
// double supplies exactly the nodes the collector asks for.
function scanSignals(nodes) {
  const h = contentHarness(nodes ? { nodes } : {});
  const scan = h.sent.filter(message => message.event === "scan").at(-1);
  return JSON.parse(JSON.stringify(scan.playerSignals));
}

test("a page scan reports player markup and keeps only resolvable embed addresses", () => {
  const signals = scanSignals({
    "iframe": [
      { src: "https://player.example/embed/one", title: "Bölüm 1" },
      { src: "https://player.example/embed/one", title: "yinelenen" },
      { title: "", getAttribute: name => ({ "data-lazy-src": "/embed/two" })[name] ?? null },
      { src: "about:blank", title: "boş yer tutucu" },
      { src: "blob:https://site.example/main", title: "blob" },
      { src: "https://ads.example/frame.html", title: "reklam" }
    ],
    "script[src]": [{ src: "https://cdn.example/js/hls.min.js" }],
    '[class*="video" i]': [{ tagName: "DIV" }]
  });
  assert.deepEqual(signals, {
    embeds: [
      { url: "https://player.example/embed/one", title: "Bölüm 1" },
      { url: "https://site.example/embed/two", title: "" }
    ],
    hiddenEmbeds: [],
    containers: true,
    playerScripts: true
  });
});

test("embed signals stay bounded to four addresses with a clipped title", () => {
  const signals = scanSignals({
    "iframe": Array.from({ length: 6 }, (_, index) => ({
      src: `https://player.example/embed/${index}`, title: "x".repeat(300)
    }))
  });
  assert.equal(signals.embeds.length, 4);
  assert.equal(signals.embeds[0].title.length, 120);
  assert.deepEqual(signals.embeds.map(embed => embed.url), [
    "https://player.example/embed/0", "https://player.example/embed/1",
    "https://player.example/embed/2", "https://player.example/embed/3"
  ]);
  // A page carrying no player markup at all reports an empty, false signal set.
  assert.deepEqual(scanSignals(), { embeds: [], hiddenEmbeds: [], containers: false, playerScripts: false });
});

test("an MSE player without captured media stays downloadable through the page address",async()=>{
  const h=backgroundHarness();
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://www.youtube.com/watch?v=abc',players:[
    {id:'movie_player',urls:['blob:https://www.youtube.com/0000'],visible:true,played:true}
  ],sources:[]});
  const state=await h.state(7);
  const candidate=state.videos[0];
  assert.equal(candidate.kind,'page');
  assert.equal(candidate.url,'https://www.youtube.com/watch?v=abc');
  assert.equal(candidate.downloadable,true);
  assert.equal(candidate.selectable,true);
  assert.match(candidate.note,/sayfa adresi/);
});

test("a player document without any media element keeps one selectable page candidate",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://watch.example/film/sample?source=main';
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl,pageTitle:'Beastly (2011)',players:[],
    playerSignals:{embeds:[],containers:true,playerScripts:true},sources:[]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.candidates.length,0);
  const candidate=state.videos[0];
  assert.equal(candidate.kind,'page');
  assert.equal(candidate.url,pageUrl);
  assert.equal(candidate.frameId,0);
  assert.equal(candidate.title,'Beastly (2011)');
  assert.equal(candidate.downloadable,true);
  assert.equal(candidate.selectable,true);
  assert.equal(candidate.ambiguous,false);
  assert.match(candidate.note,/uygulamada çözümlenerek/);
});

test("an embed iframe address becomes its own page candidate beside the document one",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://watch.example/film/sample';
  const embedUrl='https://player.example/embed/sample';
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl,pageTitle:'Beastly',players:[],
    playerSignals:{embeds:[{url:embedUrl,title:'Beastly 2011 Full HD'}],containers:false,playerScripts:true},sources:[]});
  let state=await h.state(7);
  assert.equal(state.videos.length,2);
  assert.ok(state.videos.some(item=>item.url===pageUrl&&item.kind==='page'));
  let embed=state.videos.find(item=>item.url===embedUrl);
  assert.equal(embed.kind,'page');
  assert.equal(embed.downloadable,true);
  assert.equal(embed.selectable,true);
  assert.equal(embed.ambiguous,false);
  assert.equal(embed.frameId,0);
  assert.equal(embed.pageUrl,pageUrl);
  assert.equal(embed.title,'Beastly 2011 Full HD');
  assert.match(embed.note,/uygulamada/);
  // A discovered item that already covers the address stays the only record for it.
  await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:embedUrl,responseHeaders:[{name:'content-type',value:'application/vnd.apple.mpegurl'}]});
  state=await h.state(7);
  const covering=state.videos.filter(item=>item.url===embedUrl);
  assert.equal(covering.length,1);
  assert.equal(covering[0].kind,'hls');
});

// The file name suggested for an embed the page lists, and the record the picker's menus show.
async function embedHandoff(title, siteNames = []) {
  const h = backgroundHarness();
  const pageUrl = "https://watch.example/film/sample", embedUrl = "https://player.example/embed/sample";
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, pageTitle: "Beastly", siteNames, players: [],
    playerSignals: { embeds: [{ url: embedUrl, title }], containers: false, playerScripts: true }, sources: [] });
  await h.menu("ssdownload-video", { info: { srcUrl: embedUrl } });
  await h.waitFor(() => h.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const request = h.nativeRequests.find(handoff => handoff?.action?.type === "browser_media").action.request;
  assert.equal(request.url, embedUrl);
  return { filename: request.filename, record: (await h.state(7)).videos.find(item => item.url === embedUrl) };
}

test("an embed's title is a suggested file name only when it names content", async () => {
  const named = await embedHandoff("Beastly 2011 Full HD");
  assert.equal(named.filename, "Beastly 2011 Full HD");
  assert.equal(named.record.title, "Beastly 2011 Full HD");
  assert.equal(named.record.titleSource, "element");
  for (const [title, siteNames, why] of [
    ["Video Player", [], "the title names a player"],
    ["HTML5 player", [], "a player by its technology"],
    ["example", [], "a label of the embed's host name"],
    ["Moviehub", ["Moviehub"], "the name the page declares for its site"],
    ["(3) Moviehub", ["Moviehub"], "the same with an unread count"]
  ]) {
    const generic = await embedHandoff(title, siteNames);
    assert.equal(generic.filename, null, why);
    assert.equal(generic.record.titleSource, "generic", why);
    assert.equal(generic.record.title, "player.example", `${why}: the list shows the embed's host`);
  }
});

test("a frame without player signals keeps producing nothing",async()=>{
  const h=backgroundHarness();
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://news.example/article',pageTitle:'Haber',players:[],
    playerSignals:{embeds:[],containers:false,playerScripts:false},sources:[]});
  let state=await h.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,0);
  // A document that reports no signal at all is unchanged as well.
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d2',pageUrl:'https://news.example/other',pageTitle:'Haber 2',players:[],sources:[]});
  state=await h.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,0);
});

test("a blocked document with only player signals stays a non-downloadable candidate",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://frame.example/iframe';
  await h.events.headers.listeners[0]({tabId:7,frameId:0,type:'main_frame',documentId:'d',statusCode:403,url:pageUrl,responseHeaders:[]});
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl,pageTitle:'Service',players:[],
    playerSignals:{embeds:[],containers:true,playerScripts:true},sources:[]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].downloadable,false);
  assert.equal(state.videos[0].selectable,false);
  assert.match(state.videos[0].note,/HTTP 403/);
  // The page affordance cannot hand the blocked document over either.
  const refused=await h.content({channel:'ssdownload-content',event:'download-page',mediaKind:'video',documentId:'d',pageUrl,players:[],
    playerSignals:{embeds:[],containers:true,playerScripts:true},sources:[]});
  assert.equal(h.nativeRequests.filter(request=>request?.action?.type==='browser_media').length,0,'a blocked page must not reach the picker');
  assert.match(String(refused.error),/HTTP 403/);
});

test("a gesture report without the markup facts keeps the document page candidate",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://site.example/watch';
  const placeholder={id:'empty',urls:[],title:'Film',visible:false};
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl,pageTitle:'Film',players:[placeholder],
    playerSignals:{embeds:[],containers:true,playerScripts:false},sources:[]});
  assert.equal((await h.state(7)).videos.length,1);
  await h.content({channel:'ssdownload-content',event:'download-video',mediaKind:'video',playerId:'empty',documentId:'d',pageUrl,
    players:[placeholder],sources:[]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].kind,'page');
  assert.equal(state.videos[0].url,pageUrl);
});

test("a preview-only document keeps reporting nothing even with player markup",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://site.example/';
  await h.content({channel:'ssdownload-content',event:'play',documentId:'d',pageUrl,pageTitle:'Öne çıkanlar',players:[
    {id:'preview',title:'Tanıtım',urls:[],active:true,loop:true,muted:true,userActivated:false}],
    playerSignals:{embeds:[],containers:true,playerScripts:false},sources:[]});
  const state=await h.state(7);
  assert.equal(state.videos.length,0);
  assert.equal(state.candidates.length,0);
});

test("a signaled player with its observed manifest keeps one record and adds no page candidate",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://site.example/watch';
  const manifest='https://cdn.example/master.m3u8';
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl,pageTitle:'Film',players:[{id:'p',title:'Film',urls:[manifest],active:true}],
    playerSignals:{embeds:[],containers:true,playerScripts:true},sources:[{url:manifest,contentType:'application/vnd.apple.mpegurl'}]});
  const state=await h.state(7);
  assert.equal(state.videos.length,1);
  assert.equal(state.videos[0].url,manifest);
  assert.equal(state.videos[0].kind,'hls');
  assert.equal(state.videos[0].downloadable,true);
});

test("the page affordance hands over only this document's verified page candidate",async()=>{
  const h=backgroundHarness();
  const pageUrl='https://watch.example/film/sample';
  const message={channel:'ssdownload-content',documentId:'d',pageUrl,pageTitle:'Beastly (2011)',players:[],sources:[],
    playerSignals:{embeds:[],containers:true,playerScripts:true}};
  await h.content({...message,event:'scan'});
  const reply=await h.content({...message,event:'download-page',mediaKind:'video'});
  const handoff=h.nativeRequests.find(request=>request?.action?.type==='browser_media');
  assert.ok(handoff,'the page affordance must reach the native picker');
  assert.equal(handoff.action.request.url,pageUrl);
  assert.equal(handoff.action.request.page_url,pageUrl);
  assert.equal(reply?.ok,true);
  // A page discovery never confirmed a player for has no verified candidate to hand over.
  const bare=backgroundHarness();
  const bareUrl='https://news.example/article';
  await bare.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:bareUrl,pageTitle:'Haber',players:[],sources:[]});
  const refused=await bare.content({channel:'ssdownload-content',event:'download-page',mediaKind:'video',documentId:'d',pageUrl:bareUrl,players:[],sources:[]});
  assert.equal(bare.nativeRequests.filter(request=>request?.action?.type==='browser_media').length,0,'a page without verified player evidence must not be handed over');
  assert.match(String(refused.error),/doğrulanamadı/);
});

test("direct players cannot block MSE inference or lend it their own manifest",async()=>{
  const h=backgroundHarness();
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://site.example/watch',players:[
    {id:'direct',urls:['https://cdn.example/related.mp4'],visible:true},
    {id:'blob',urls:['blob:https://site.example/main'],visible:true}
  ],sources:[{url:'https://cdn.example/related.mp4',contentType:'video/mp4'}]});
  await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:'https://cdn.example/main.m3u8',responseHeaders:[]});
  let state=await h.state(7);
  assert.equal(state.videos.find(v=>v.videoId.endsWith(':blob')).url,'https://cdn.example/main.m3u8');
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://site.example/watch',players:[
    {id:'direct',urls:['https://cdn.example/main.m3u8'],visible:true},
    {id:'blob',urls:['blob:https://site.example/main'],visible:true}
  ],sources:[{url:'https://cdn.example/main.m3u8',contentType:'application/vnd.apple.mpegurl'}]});
  state=await h.state(7);
  // The blob player must not borrow the direct player's manifest. It stays usable through the
  // page address, which the application resolves with its own media engine.
  const blob=state.videos.find(v=>v.videoId.endsWith(':blob'));
  assert.equal(blob.url,'https://site.example/watch');
  assert.equal(blob.kind,'page');
  assert.equal(blob.downloadable,true);
});

test("a concealed seek preview neither offers itself nor makes the shown blob player ambiguous",async()=>{
  const h=backgroundHarness();
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://site.example/watch',players:[
    {id:'main',urls:['blob:https://site.example/main'],visible:true,active:true},
    {id:'scrub',urls:['blob:https://site.example/scrub'],visible:true,concealed:true,played:true,loop:true,muted:true}
  ],sources:[]});
  await h.events.headers.listeners[0]({tabId:7,frameId:0,statusCode:200,url:'https://cdn.example/main.m3u8',responseHeaders:[]});
  const state=await h.state(7);
  assert.deepEqual(state.videos.map(v=>[v.videoId.split(':').pop(),v.url]),[['main','https://cdn.example/main.m3u8']]);
});

// An embedded player that asks two servers for the manifest of its film. `answers` lists
// what came back: `empty` from the first server, `master` and its `variant` from the second.
async function playerWithAnswers(answers) {
  const pageUrl='https://embed.example/player/x1.html?video=v1&mute=true';
  const master='https://director.example/cdn/manifest/video/v1.m3u8?sec=token-1';
  const variant='https://vod.example/sec2(token-2)/video/1/2/3_mp4_h264_aac.m3u8#cell=cf3';
  const h=backgroundHarness({fetch:async url=>url===master
    ?new Response(`#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=460560,RESOLUTION=512x288\n${variant}\n`):new Response(null,{status:204})});
  const report={channel:'ssdownload-content',documentId:'d',pageUrl,pageTitle:'Film',
    players:[{id:'1',urls:['blob:https://embed.example/film'],visible:true,active:true,played:true}]};
  await h.content({...report,event:'scan',sources:[]},7,3);
  const urls={empty:'https://start.example/cdn/manifest/video/v1.m3u8?af=2%2C7&vv=1%2C2&mm=video%2Fmp4',master,variant};
  for(const [index,[name,statusCode]] of answers.entries()) {
    const request={tabId:7,frameId:3,documentId:'d',documentUrl:pageUrl,type:'xmlhttprequest',method:'GET',requestId:String(index),url:urls[name]};
    await h.events.beforeHeaders.listeners[0]({...request,requestHeaders:[]});
    await h.events.headers.listeners[0]({...request,statusCode,responseHeaders:name==='empty'?[]:[{name:'content-type',value:'application/vnd.apple.mpegurl'}]});
    // The browser lists every finished request to the page, also one without content.
    await h.content({channel:'ssdownload-content',event:'resource',documentId:'d',pageUrl,sources:[{url:urls[name],contentType:'',kind:'url',pageUrl}]},7,3);
  }
  const state=await h.state(7);
  const reply=await h.content({...report,event:'download-video',mediaKind:'video',playerId:'1',sources:[]},7,3);
  return {pageUrl,master,state,reply,handoff:h.nativeRequests.find(request=>request?.action?.type==='browser_media')?.action.request};
}

for(const status of [204,205]) {
  test(`an answer without content (${status}) does not make the player ambiguous`,async()=>{
    for(const answers of [[['empty',status],['master',200],['variant',200]],[['master',200],['variant',200],['empty',status]]]) {
      const {master,state,reply,handoff}=await playerWithAnswers(answers);
      assert.deepEqual(state.candidates.map(v=>v.url),[],'nothing is left to choose between');
      assert.deepEqual(state.videos.map(v=>v.url),[master]);
      assert.equal(reply?.ok,true,reply?.error);
      assert.equal(handoff.url,master,'the button hands over the stream that has content');
    }
  });

  test(`a player whose only answer had no content (${status}) is offered through its page`,async()=>{
    const {pageUrl,state,reply,handoff}=await playerWithAnswers([['empty',status]]);
    assert.deepEqual(state.videos.map(v=>[v.kind,v.url]),[['page',pageUrl]]);
    assert.equal(reply?.ok,true,reply?.error);
    assert.equal(handoff.url,pageUrl);
  });
}

test('a preflight answered without content does not hide the request it was sent for',async()=>{
  const h=backgroundHarness();
  const pageUrl='https://embed.example/player',url='https://api.example/stream/v1';
  const report={channel:'ssdownload-content',documentId:'d',pageUrl,pageTitle:'Film',
    players:[{id:'1',urls:['blob:https://embed.example/film'],visible:true,active:true}]};
  await h.content({...report,event:'scan',sources:[]});
  const request={tabId:7,frameId:0,documentId:'d',documentUrl:pageUrl,type:'xmlhttprequest',url};
  const headers=h.events.headers.listeners[0];
  await h.events.beforeHeaders.listeners[0]({...request,method:'GET',requestId:'get',requestHeaders:[{name:'Referer',value:pageUrl}]});
  await headers({...request,method:'OPTIONS',requestId:'preflight',statusCode:204,responseHeaders:[]});
  await headers({...request,method:'GET',requestId:'get',statusCode:200,responseHeaders:[{name:'content-type',value:'text/plain'}]});
  await h.content({channel:'ssdownload-content',event:'manifest',documentId:'d',pageUrl,manifest:{url,kind:'hls',relations:[],children:[]},
    sources:[{url,contentType:'application/vnd.apple.mpegurl',pageUrl}]});
  const state=await h.state(7);
  assert.deepEqual(state.videos.map(v=>[v.kind,v.url,v.requestHeaders.referer]),[['hls',url,pageUrl]]);
});

test("a 403 player document cannot promote its Service video as a verified episode",async()=>{
  const h=backgroundHarness();
  await h.events.headers.listeners[0]({tabId:7,frameId:2,type:'sub_frame',documentId:'d',statusCode:403,url:'https://frame.example/iframe',responseHeaders:[]});
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'d',pageUrl:'https://frame.example/iframe',pageTitle:'Service',players:[{id:'p',title:'Service',urls:['https://frame.example/master.m3u8']}],sources:[{url:'https://frame.example/master.m3u8',contentType:'application/vnd.apple.mpegurl'}]},7,2);
  const state=await h.state(7);
  assert.equal(state.videos[0].downloadable,false);assert.match(state.videos[0].note,/HTTP 403/);
  await h.events.headers.listeners[0]({tabId:7,frameId:2,type:'xmlhttprequest',documentId:'d',statusCode:200,url:'https://frame.example/master.m3u8',responseHeaders:[]});
  const verified=await h.state(7);
  assert.equal(verified.videos[0].downloadable,true);
});

test("committed navigation prunes the previous iframe without any controller page",async()=>{
  const committed=event();
  const h=backgroundHarness({navigation:{onCommitted:committed,async getAllFrames(){return [{frameId:2,documentId:'new'}];}}});
  await h.content({channel:'ssdownload-content',event:'scan',documentId:'old',pageUrl:'https://site.example/old',players:[{id:'old-player',urls:['https://cdn.example/old.mp4']}]},7,2);
  await h.events.headers.listeners[0]({tabId:7,frameId:2,documentId:'new',statusCode:200,url:'https://cdn.example/new.m3u8',responseHeaders:[]});
  committed.listeners[0]({tabId:7,frameId:2});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(vm.runInContext('frames.size',h.context),0);
  assert.deepEqual(JSON.parse(vm.runInContext('JSON.stringify([...mediaByTab.get(7).values()].map(v=>v.url))',h.context)),['https://cdn.example/new.m3u8']);
});


test("iframe player branding yields to the film page but explicit video titles remain",async()=>{
  const h=backgroundHarness();
  const message={channel:'ssdownload-content',event:'scan',documentId:'frame',pageUrl:'https://player.example/embed',pageTitle:'MobiPlayer',players:[{id:'p',urls:['https://cdn.example/movie.m3u8'],title:'MobiPlayer'}],sources:[{url:'https://cdn.example/movie.m3u8',contentType:'application/vnd.apple.mpegurl'}]};
  const send=async()=>{
    h.events.message.listeners.at(-1)(message,{id:"test-extension",url:message.pageUrl,tab:{id:7,title:'Sevimsiz (2011)'},frameId:2},()=>{});
    await new Promise(resolve=>setImmediate(resolve));
    return h.state(7);
  };
  assert.equal((await send()).videos[0].title,'Sevimsiz (2011)');
  message.pageTitle='"'+':7275'+'" video player';
  assert.equal((await send()).videos[0].title,'Sevimsiz (2011)');
  message.pageTitle='1917';
  assert.equal((await send()).videos[0].title,'1917');
  message.players[0].explicitTitle=true;message.players[0].title='Player';
  assert.equal((await send()).videos[0].title,'Player');
});


test("late text/plain HLS discovery retains only the exact document request context",async()=>{
  const h=backgroundHarness();
  await h.state(7);
  const url='https://cdn.example/list/opaque';
  const capture=(id,frameId,documentId,accept)=>h.events.beforeHeaders.listeners[0]({tabId:7,requestId:id,frameId,documentId,url,requestHeaders:[{name:'Accept',value:accept},{name:'Referer',value:'https://player.example/watch'},{name:'Cookie',value:'private'},{name:'Authorization',value:'private'}]});
  capture('right',2,'doc','*/*');
  await h.events.headers.listeners[0]({tabId:7,requestId:'right',frameId:2,documentId:'doc',url,statusCode:200,responseHeaders:[{name:'Content-Type',value:'text/plain'}]});
  capture('wrong-frame',3,'other','wrong');capture('old-doc',2,'old','wrong');
  const message={channel:'ssdownload-content',event:'manifest',documentId:'local',pageUrl:'https://player.example/watch',sources:[{url,contentType:'application/vnd.apple.mpegurl',pageUrl:'https://player.example/watch'}],manifest:{url,children:[]}};
  h.events.message.listeners.at(-1)(message,{id:"test-extension",tab:{id:7},frameId:2,documentId:'doc',url:message.pageUrl},()=>{});
  await new Promise(resolve=>setImmediate(resolve));
  const item=(await h.state(7)).items[0];
  assert.deepEqual(JSON.parse(JSON.stringify(item.requestHeaders)),{accept:'*/*',referer:message.pageUrl});
  assert.equal(item.networkStatus,200);

  h.events.message.listeners.at(-1)({...message,sources:[{url:url+'/different',contentType:'application/vnd.apple.mpegurl'}]},{id:"test-extension",tab:{id:7},frameId:2,documentId:'doc',url:message.pageUrl},()=>{});
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal((await h.state(7)).items.some(i=>i.url.endsWith('/different')),false);
});

test("the extension event queue keeps fifty events and drops the oldest", async () => {
  const h = backgroundHarness();
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  h.logs.length = 0;
  const relay = (name, fields) => vm.runInContext(`SSDownloadEvents.log(${JSON.stringify(name)},${JSON.stringify(fields)})`, h.context);
  for (let index = 0; index < 60; index += 1) {
    relay("ext.capture", { level: "info", outcome: "ok", host: "cdn.example", code: "SSD-EXT-007", detail: `event-${index}` });
  }
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  const delivered = h.logs.flat();
  assert.equal(delivered.length, 50);
  assert.equal(delivered[0].detail, "event-10");
  assert.equal(delivered.at(-1).detail, "event-59");
  assert.equal(h.logs.every(batch => batch.length <= 20), true);
});

test("a native log request never exceeds eight kilobytes and flushes at twenty events", async () => {
  const h = backgroundHarness();
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  h.logs.length = 0;
  const relay = (name, fields) => vm.runInContext(`SSDownloadEvents.log(${JSON.stringify(name)},${JSON.stringify(fields)})`, h.context);
  for (let index = 0; index < 20; index += 1) relay("ext.popup.open", { level: "info", outcome: "ok", host: "site.example", detail: `open-${index}` });
  // The twenty-event threshold flushes on its own: the five-second timer is replaced.
  assert.equal(h.timers.size, 0);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.logs.length, 1);
  assert.equal(h.logs[0].length, 20);
  h.logs.length = 0;
  for (let index = 0; index < 45; index += 1) relay("ext.capture", { level: "info", outcome: "ok", host: "media.example", job: "j".repeat(64), detail: "d".repeat(200) });
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  assert.ok(h.logs.length > 1);
  assert.equal(h.logs.every(batch => batch.length <= 20), true);
  assert.equal(h.logs.every(batch => JSON.stringify(batch).length <= 8192), true);
  assert.equal(h.logs.flat().length, 45);
});

test("relayed events keep only a bounded host, a known code and a single-line detail", async () => {
  const h = backgroundHarness();
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  h.logs.length = 0;
  const relay = (name, fields) => vm.runInContext(`SSDownloadEvents.log(${JSON.stringify(name)},${JSON.stringify(fields)})`, h.context);
  relay("ext.capture", { level: "info", outcome: "ok", host: "https://www.youtube.com/watch?v=abc&token=secret",
    code: "SSD-NOPE-999", detail: "x".repeat(500), cookie: "session=secret", job: null });
  relay("ext.capture", { level: "info", outcome: "ok", host: "session=abc123; Path=/private" });
  relay("ext.inspect.fail", { level: "warn", outcome: "failed", code: "SSD-EXT-010", host: "cdn.example",
    detail: "inspect failed https://media.example/private/movie.mp4?token=1\nsession=abc123" });
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  const delivered = h.logs.flat();
  assert.equal(delivered.length, 3);
  const [full, cookie, known] = delivered;
  assert.equal(full.host, "www.youtube.com");
  assert.equal("code" in full, false);
  assert.equal("cookie" in full, false);
  assert.equal("job" in full, false);
  assert.ok(full.detail.length <= 200);
  assert.equal(Object.keys(full).every(key => ["event", "level", "outcome", "code", "host", "job", "detail"].includes(key)), true);
  assert.equal("host" in cookie, false);
  assert.equal(known.code, "SSD-EXT-010");
  assert.equal(known.detail.includes("\n"), false);
  assert.equal(known.detail, "inspect failed https://media.example [redacted]", "an address keeps the form the desktop hides host names in");
  assert.equal(delivered.every(entry => JSON.stringify(entry).length <= 8192), true);
});

// The desktop refuses a whole batch for one field it does not take.
test("a job, a host or a detail that the desktop refuses does not leave the extension", async () => {
  const h = backgroundHarness();
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  h.logs.length = 0;
  const relay = fields => vm.runInContext(`SSDownloadEvents.log("ext.capture",${JSON.stringify(fields)})`, h.context);
  const refused = ["a b", "a\tb", "a\u0001b", "a\u007fb", "a\u0085b", "a\u00a0b"];
  for (const text of refused) relay({ job: text, host: `${text}.example` });
  relay({ job: "\u0131".repeat(33), host: `${"\u0131".repeat(92)}.example` });
  relay({ job: " 4f1c-7a ", host: " cdn.example " });
  for (const letter of ["\u0639", "\u7f51", "\u{1f600}"]) relay({ detail: letter.repeat(200) });
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  const delivered = plain(h.logs.flat());
  const bare = { event: "ext.capture", level: "info" };
  assert.deepEqual(delivered.slice(0, -4), Array(refused.length + 1).fill(bare));
  assert.deepEqual(delivered.at(-4), { ...bare, host: "cdn.example", job: "4f1c-7a" });
  assert.deepEqual(delivered.slice(-3).map(event => event.detail), ["\u0639".repeat(150), "\u7f51".repeat(100), "\u{1f600}".repeat(75)], "at most 300 bytes, in whole letters");
});

test("content log messages are accepted only from extension senders", async () => {
  const h = backgroundHarness();
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  h.logs.length = 0;
  await h.content({ channel: "ssdownload-content", event: "log", events: [{ event: "ext.observe.limit", level: "warn", outcome: "failed", host: "player.example" }] });
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  assert.deepEqual(plain(h.logs.flat()), [{ event: "ext.observe.limit", level: "warn", outcome: "failed" }], "the page's host is left out");
  h.logs.length = 0;
  const listener = h.events.message.listeners.at(-1);
  let contentReply = null;
  listener({ channel: "ssdownload-content", event: "log", events: [{ event: "ext.observe.limit" }] },
    { id: "other-extension", url: "https://evil.example/page", tab: { id: 9 }, frameId: 0 }, value => { contentReply = value; });
  assert.match(contentReply.error, /Geçersiz içerik göndericisi/);
  await new Promise(resolve => setImmediate(resolve));
  await vm.runInContext("SSDownloadEvents.flush()", h.context);
  assert.equal(h.logs.flat().length, 0);
});

// ----------------------------------------------------------------- interface language
// The extension speaks the desktop app's language: the capabilities reply names it, the worker
// stores it, and the popup, the page tiles, the menus and the badge follow. Until the app has
// said anything, the browser's UI language decides.
const capabilitiesIn = language => ({ ok: true, result: { capabilities: { ...nativeCapabilities.result.capabilities, ...(language === undefined ? {} : { language }) } } });
const popupState = h => new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "state" },
  { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, resolve));
const lastAction = (h, method) => h.actionCalls.filter(call => call.method === method).at(-1);
const probeNow = async h => { vm.runInContext("capabilityState.checkedAt = 0", h.context); await vm.runInContext("refreshCapabilities()", h.context); await h.settle(); };

test("the desktop's language switches the context menus and the badge title, and back", async () => {
  let language = "en";
  const h = backgroundHarness({ native: async request => request?.action?.type === "capabilities" ? capabilitiesIn(language) : { ok: true, message: "ok" } });
  await h.settle();
  const titles = () => h.menuEntries.map(entry => entry.title);
  assert.ok(titles().includes("Download link with SSDownload"), "the link entry is English once the desktop says so");
  assert.ok(titles().includes("Download video with SSDownload"));
  assert.ok(titles().includes("Download page with SSDownload"));
  assert.ok(titles().includes("Download audio with SSDownload"));
  assert.ok(titles().includes("Open the download picker…"));
  assert.ok(titles().includes("Allow session cookies for this site"));
  assert.ok(titles().includes("Remove site session permission"));
  assert.ok(titles().includes("Open SSDownload"));
  assert.ok(!titles().some(title => /SSDownload ile|indir/.test(title)), "no Turkish title is left in an English menu");
  assert.equal(h.storage.local.uiLanguage, "en", "the worker stores the language for the popup and the pages");
  assert.equal(lastAction(h, "setBadgeText").text, "ON");
  assert.equal(lastAction(h, "setTitle").title, "SSDownload: on - click for settings");

  language = "tr";
  await probeNow(h);
  assert.ok(titles().includes("Bağlantıyı SSDownload ile indir"), "the menus are rebuilt in Turkish");
  assert.ok(titles().includes("Videoyu SSDownload ile indir"));
  assert.ok(titles().includes("SSDownload uygulamasını aç"));
  assert.ok(!titles().some(title => /\b(?:Download|Open|Allow|Remove|Choose)\b/.test(title)), "no English title is left in a Turkish menu");
  assert.equal(h.storage.local.uiLanguage, "tr");
  assert.equal(lastAction(h, "setBadgeText").text, "AÇIK");
  assert.match(lastAction(h, "setTitle").title, /açık - ayarlar için tıklayın/);

  language = "en";
  await probeNow(h);
  assert.ok(titles().includes("Download link with SSDownload"));
  assert.equal(lastAction(h, "setBadgeText").text, "ON");
});

test("the candidate submenu, completed-download title and refusals follow the desktop's language", async () => {
  const h = backgroundHarness({ local: { uiLanguage: "en" }, native: async request => request?.action?.type === "capabilities" ? capabilitiesIn("en") : { ok: true, message: "ok" } });
  const players = [{ id: "a", title: "Film", urls: ["https://cdn.example/a.mp4"], active: true }, { id: "b", title: "Clip", urls: ["https://cdn.example/b.mp4"], active: true, adSignals: ["player-identity", "request-host"] }];
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch", players,
    sources: players.map(player => ({ url: player.urls[0], contentType: "video/mp4", playerId: player.id })) });
  h.runTimers(250);
  await h.settle();
  assert.ok(h.menuEntries.some(entry => entry.id === "ssdownload-candidates" && entry.title === "Choose source (2)…"));
  assert.ok(h.menuEntries.some(entry => entry.id === candidateEntry(h, 1) && /· suspected ad$/.test(entry.title)), "the candidate flags are English too");
  vm.runInContext("noteCompletedJobs(0); noteCompletedJobs(1)", h.context);
  await h.settle();
  assert.equal(lastAction(h, "setTitle").title, "SSDownload: 1 download completed");
  vm.runInContext("noteCompletedJobs(3)", h.context);
  await h.settle();
  assert.equal(lastAction(h, "setTitle").title, "SSDownload: 3 downloads completed");
  await popupToggle(h);
  const refused = await new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-content", event: "download-video", mediaKind: "video", playerId: "a", documentId: "d", pageUrl: "https://site.example/watch" },
    { id: "test-extension", url: "https://site.example/watch", tab: { id: 7 }, frameId: 0 }, resolve));
  assert.equal(refused.error, "SSDownload is off. Click the toolbar icon to turn it on.");
});

test("a missing app is described in the language the app last reported, else in the browser's", async () => {
  const missing = async () => { throw new Error("Native messaging host not found"); };
  const cases = [
    { stored: "en", browser: "tr", expected: /app was not found on this computer/, appMissing: true },
    { stored: "tr", browser: "en", expected: /uygulaması bu bilgisayarda bulunamadı/, appMissing: true },
    { stored: undefined, browser: "en", expected: /app was not found on this computer/, appMissing: true },
    { stored: undefined, browser: "tr", expected: /uygulaması bu bilgisayarda bulunamadı/, appMissing: true },
    { stored: undefined, browser: "en-GB", expected: /app was not found on this computer/, appMissing: true },
    { stored: undefined, browser: "tr-TR", expected: /uygulaması bu bilgisayarda bulunamadı/, appMissing: true },
    { stored: undefined, browser: "de", expected: /SSDownload-App wurde auf diesem Computer nicht gefunden/, appMissing: true },
    { stored: "de", browser: "tr", expected: /SSDownload-App wurde auf diesem Computer nicht gefunden/, appMissing: true },
    { stored: undefined, browser: "ja", expected: /app was not found on this computer/, appMissing: true }
  ];
  for (const { stored, browser, expected, appMissing } of cases) {
    const h = backgroundHarness({ native: missing, browserLanguage: browser, local: stored ? { uiLanguage: stored } : {} });
    await h.settle();
    const state = await popupState(h);
    assert.match(state.capabilityError, expected, JSON.stringify({ stored, browser }));
    assert.equal(state.appMissing, appMissing);
    await h.menu("ssdownload-app");
    const status = lastNotice(h);
    assert.match(String(status?.message), expected);
  }
  const english = backgroundHarness({ native: missing, local: { uiLanguage: "en" } });
  await english.settle();
  const refused = backgroundHarness({ native: async () => { throw new Error("Access to the specified native messaging host is forbidden."); }, local: { uiLanguage: "en" } });
  await refused.settle();
  assert.match((await popupState(refused)).capabilityError, /does not allow this extension/);
  assert.doesNotMatch((await popupState(refused)).capabilityError, /was not found/);
  const closed = backgroundHarness({ native: async request => request?.action?.type === "capabilities" ? { ok: false, message: "SSD-BRG-005 SSDownload uygulamasına ulaşılamadı" } : { ok: true }, local: { uiLanguage: "en" } });
  await closed.settle();
  assert.match((await popupState(closed)).capabilityError, /SSDownload is not running\. Start it with "Open the app" in the toolbar popup\./);
});

test("an app that reports no valid language leaves the stored one alone, also across a worker restart", async () => {
  let reply = capabilitiesIn("en");
  const native = async request => request?.action?.type === "capabilities" ? reply : { ok: true, message: "ok" };
  const first = backgroundHarness({ native });
  await first.settle();
  assert.equal(first.storage.local.uiLanguage, "en");
  for (const unknown of [undefined, "xx", null, 5]) {
    reply = capabilitiesIn(unknown);
    await probeNow(first);
    assert.equal(first.storage.local.uiLanguage, "en", "an old app, or garbage, never resets the language: " + String(unknown));
    assert.ok(first.menuEntries.some(entry => entry.title === "Download link with SSDownload"));
  }
  // A restarted worker reads the stored language before the desktop has answered.
  const gone = async () => { throw new Error("Native messaging host not found"); };
  const restarted = backgroundHarness({ native: gone, local: first.storage.local, session: first.storage.session });
  await restarted.settle();
  assert.match((await popupState(restarted)).capabilityError, /was not found on this computer/);
});

test("the language reaches the popup: texts, state reading, buttons and the source kinds", async () => {
  const media = [{ id: "film", label: "Film", kind: "video" }, { id: "song", label: "Song", kind: "audio" }];
  let state = { detectionEnabled: true, host: "site.example", siteHidden: false, media, capabilityError: null, appMissing: false };
  const h = popupHarness(() => state, { local: { uiLanguage: "en" } });
  await new Promise(resolve => setImmediate(resolve));
  const texts = () => Object.fromEntries(h.staticNodes.map(node => [node.id, node.textContent]));
  assert.equal(h.document.documentElement.lang, "en");
  assert.equal(h.el("state").textContent, "ON");
  assert.equal(h.el("site-label").textContent, "Hide the button on site.example");
  assert.equal(h.el("open-app").textContent, "Open the app");
  assert.equal(h.el("close").textContent, "Close");
  assert.equal(h.el("empty").textContent, "No selectable media found on this page. Play the video and open this again.");
  assert.ok(Object.values(texts()).includes("Detection") && Object.values(texts()).includes("Media on this page"));
  assert.deepEqual(h.el("media").children.map(item => item.children[0].children[1].textContent), ["video", "audio"]);
  assert.ok(h.staticNodes.every(node => node.textContent !== ""), "every data-i18n element received a text");

  // The worker stores another language: the popup redraws everything, including what the worker words.
  state = { ...state, detectionEnabled: false, appMissing: true, capabilityError: "Uygulama bulunamadı" };
  h.storeLanguage("tr");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.document.documentElement.lang, "tr");
  assert.equal(h.el("state").textContent, "", "no on/off reading without the app");
  assert.equal(h.el("site-label").textContent, "site.example için düğmeyi gösterme");
  assert.equal(h.el("open-app").textContent, "Uygulamayı aç");
  assert.equal(h.el("setup-download").textContent, "Uygulamayı indir");
  assert.equal(h.el("close").textContent, "Kapat");
  assert.equal(h.el("empty").textContent, "Bu sayfada seçilebilir medya bulunamadı. Videoyu oynatıp tekrar açın.");
  assert.deepEqual(h.el("media").children.map(item => item.children[0].children[1].textContent), ["video", "ses"]);
  assert.equal(h.el("status").textContent, "Uygulama bulunamadı");
  state = { ...state, host: "", appMissing: false };
  h.storeLanguage("en");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.el("site-label").textContent, "Hide the button on this site");
  assert.equal(h.el("open-app").textContent, "Open the app");
  assert.equal(h.document.documentElement.dir, "ltr");

  // Arabic is written right to left: the page turns its direction with its texts.
  h.storeLanguage("ar");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.document.documentElement.lang, "ar");
  assert.equal(h.document.documentElement.dir, "rtl");
  assert.equal(h.el("close").textContent, "إغلاق");
  h.storeLanguage("en");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.document.documentElement.dir, "ltr");
});

test("without the desktop app the popup shows only the setup view, whose button opens the download page", async () => {
  const state = { detectionEnabled: true, host: "site.example", siteHidden: false, media: [], capabilityError: "The SSDownload app was not found on this computer.", appMissing: true };
  const h = popupHarness(() => state, { local: { uiLanguage: "en" } });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.el("setup").hidden, false);
  assert.equal(h.el("main").hidden, true, "the switches, the media list and the status line are out of the way");
  assert.equal(h.el("state").textContent, "");
  const texts = Object.fromEntries(h.staticNodes.map(node => [node.attributes["data-i18n"], node.textContent]));
  assert.equal(texts.setupRequiredTitle, "The SSDownload app is required");
  assert.match(texts.setupText, /free SSDownload app for Windows 10 and 11/);
  assert.equal(h.el("setup-download").textContent, "Download the app");
  h.el("setup-download").listeners.click();
  assert.deepEqual(h.created.map(value => value.url), ["https://ssdownload.isolmaz.com/download"]);

  // Once the app answers, the normal popup is back.
  Object.assign(state, { appMissing: false, capabilityError: null });
  h.storeLanguage("tr");
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(h.el("setup").hidden, true);
  assert.equal(h.el("main").hidden, false);
  assert.equal(h.el("state").textContent, "AÇIK");
});

test("a fresh install without the desktop app opens the welcome page once", async () => {
  const install = async (native, reason) => {
    const h = backgroundHarness(native ? { native } : {});
    await h.settle();
    for (const listener of h.events.installed.listeners) listener({ reason });
    await h.settle();
    return h.tabCreates.map(value => value.url);
  };
  const missing = async () => { throw new Error("Specified native messaging host not found."); };
  assert.deepEqual(await install(missing, "install"), ["chrome-extension://test-extension/welcome.html"]);
  assert.deepEqual(await install(missing, "update"), [], "an update never opens it");
  assert.deepEqual(await install(null, "install"), [], "an install next to the app skips it");
  const refused = async () => { throw new Error("Access to the specified native messaging host is forbidden."); };
  assert.deepEqual(await install(refused, "install"), [], "an app that refuses this copy is installed: no welcome");
});

test("the welcome page fills every text from the catalog in the stored language", async () => {
  const nodes = [...source("welcome.html").matchAll(/data-i18n="([^"]+)"/g)].map(match => ({ attributes: { "data-i18n": match[1] }, textContent: "",
    getAttribute(name) { return this.attributes[name] ?? null; } }));
  const document = { documentElement: { lang: "" }, querySelectorAll: selector => selector === "[data-i18n]" ? nodes : [] };
  const context = vm.createContext({ document, browser: { i18n: i18nApi("en"),
    storage: { local: { async get(defaults) { return { ...defaults, uiLanguage: "tr" }; } }, onChanged: { addListener() {} } } }, Promise, Object, Array });
  loadI18n(context);
  vm.runInContext(source("welcome.js"), context, { filename: "welcome.js" });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(document.documentElement.lang, "tr");
  const texts = Object.fromEntries(nodes.map(node => [node.attributes["data-i18n"], node.textContent]));
  assert.equal(texts.welcomeTitle, "SSDownload'u kurduğunuz için teşekkürler");
  assert.equal(texts.welcomeDownload, "Windows uygulamasını indir - ücretsiz");
  assert.ok(nodes.every(node => node.textContent !== ""), "every data-i18n element received a text");
  assert.match(source("welcome.html"), /href="https:\/\/ssdownload\.isolmaz\.com\/download"/);
});

test("the popup's missing-app status, picker progress and failure texts are English for an English app", async () => {
  const worker = backgroundHarness({ native: async () => { throw new Error("Specified native messaging host not found."); }, local: { uiLanguage: "en" } });
  await worker.settle();
  const ask = message => new Promise(resolve => worker.events.message.listeners.at(-1)({ channel: "ssdownload-popup", ...message },
    { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, resolve));
  const reply = await ask({ command: "state" });
  assert.equal(reply.appMissing, true);
  assert.match(reply.capabilityError, /free SSDownload app for Windows: install it with "Download the app"/);
  assert.match(reply.capabilityError, /Tools → Browser setup/);
  const unknown = await ask({ command: "no-such-command" });
  assert.equal(unknown.error, "Unknown command");
  const stranger = await new Promise(resolve => worker.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "state" }, { id: "other" }, resolve));
  assert.equal(stranger.error, "Invalid sender");
  const failing = popupHarness(message => message.command === "state" ? { detectionEnabled: true, host: "", siteHidden: false, media: [{ id: "film", label: "Film", kind: "video" }] } : { error: "No active tab was found." }, { local: { uiLanguage: "en" } });
  await new Promise(resolve => setImmediate(resolve));
  const click = failing.el("media").children[0].children[0].listeners.click;
  const pending = click();
  assert.equal(failing.el("status").textContent, "Opening the desktop picker…");
  await pending;
  assert.equal(failing.el("status").textContent, "No active tab was found.");
  const silent = popupHarness(() => undefined, { local: { uiLanguage: "en" } });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(silent.el("status").textContent, "The extension background did not respond.");
});

test("the in-page tiles follow the stored language live and fall back to the browser's", async () => {
  const ready = { status: "ready", usageModes: { video: true, file: true, audio: true }, siteEntries: true };
  const media = tag => ({ srcObject: null, currentSrc: "/movie.mp4", src: "/movie.mp4", tagName: tag, getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { return { left: 10, top: 20, right: 650, bottom: 380, width: 640, height: 360 }; }, checkVisibility() { return true; } });
  const labels = h => h.tiles().map(tile => tile.button.textContent);
  const draw = async options => { const h = contentHarness({ reply: ready, ...options }); await vm.runInContext("refreshUsageModes()", h.context); await new Promise(resolve => setImmediate(resolve)); return h; };

  const video = await draw({ storedLanguage: "en", nodes: { "video, audio": [media("VIDEO")] } });
  assert.deepEqual(labels(video), ["Download this video"]);
  video.storageListener()({ uiLanguage: { newValue: "tr" } }, "local");
  assert.deepEqual(labels(video), ["Bu videoyu indir"], "a language written to storage repaints the tile at once");
  video.storageListener()({ uiLanguage: { newValue: "en" } }, "local");
  assert.deepEqual(labels(video), ["Download this video"]);
  assert.equal(video.tiles()[0].box.style.direction, "ltr");
  video.storageListener()({ uiLanguage: { newValue: "ar" } }, "local");
  assert.deepEqual(labels(video), ["تنزيل هذا الفيديو"]);
  assert.equal(video.tiles()[0].box.style.direction, "rtl", "an Arabic tile is laid out right to left");
  video.storageListener()({ uiLanguage: { newValue: "en" } }, "local");
  assert.equal(video.tiles()[0].box.style.direction, "ltr", "and turns back with the language");

  const audio = await draw({ storedLanguage: "en", nodes: { "video, audio": [media("AUDIO")] } });
  assert.deepEqual(labels(audio), ["Download this audio"]);
  audio.storageListener()({ uiLanguage: { newValue: "tr" } }, "local");
  assert.deepEqual(labels(audio), ["Bu sesi indir"]);

  const page = await draw({ storedLanguage: "en", nodes: { "video, audio": [], iframe: [{ src: "https://player.example/embed/one" }] } });
  assert.deepEqual(labels(page), ["Download page with SSDownload"]);
  page.storageListener()({ uiLanguage: { newValue: "tr" } }, "local");
  assert.deepEqual(labels(page), ["Sayfayı SSDownload ile indir"]);

  // No stored language: the browser's decides.
  assert.deepEqual(labels(await draw({ browserLanguage: "en-US", nodes: { "video, audio": [media("VIDEO")] } })), ["Download this video"]);
  assert.deepEqual(labels(await draw({ browserLanguage: "tr", nodes: { "video, audio": [media("VIDEO")] } })), ["Bu videoyu indir"]);
  assert.deepEqual(labels(await draw({ browserLanguage: "tr", storedLanguage: "en", nodes: { "video, audio": [media("VIDEO")] } })), ["Download this video"], "the app's language beats the browser's");

  // The page's own status line and the tile title are what the worker words; the tile only
  // adds the text of the one case the worker has not answered yet.
  const unverified = contentHarness({ reply: new Promise(() => {}), storedLanguage: "en" });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(vm.runInContext("usageModeTitle()", unverified.context), "Desktop capabilities have not been verified yet.");
  unverified.storageListener()({ uiLanguage: { newValue: "tr" } }, "local");
  assert.equal(vm.runInContext("usageModeTitle()", unverified.context), "Masaüstü özellikleri henüz doğrulanmadı.");
});

test("a player in a blob: or data: frame is discovered, one the extension's own pages made is not", async () => {
  const tree = { 3: { url: "data:text/html,<video>", parentFrameId: 0 }, 0: { url: "https://site.example/watch", parentFrameId: -1 } };
  const h = backgroundHarness({ navigation: { async getFrame({ frameId }) { return tree[frameId] ?? null; } } });
  const report = (frameId, url, sender) => new Promise(resolve => h.events.message.listeners.at(-1)({
    channel: "ssdownload-content", event: "scan", documentId: `doc-${frameId}`, pageUrl: "",
    players: [{ id: "p", urls: [url] }], sources: [{ url, contentType: "video/mp4", playerId: "p" }] },
  { id: "test-extension", tab: { id: 7, title: "Site" }, frameId, ...sender }, resolve));
  const blob = await report(2, "https://cdn.example/blob-frame.mp4", { url: "blob:https://site.example/7b1c", origin: "https://site.example" });
  const data = await report(3, "https://cdn.example/data-frame.mp4", { url: "data:text/html,<video>", origin: "null" });
  const own = await report(4, "https://cdn.example/own.mp4", { url: "blob:chrome-extension://test-extension/9f2a", origin: "chrome-extension://test-extension" });
  assert.equal(blob.error, undefined);
  assert.equal(data.error, undefined);
  assert.match(String(own.error), /Geçersiz içerik göndericisi/);
  assert.deepEqual((await h.state(7)).items.map(item => item.url).sort(), ["https://cdn.example/blob-frame.mp4", "https://cdn.example/data-frame.mp4"]);
});

test("a refusal for a player in a frame reaches only that frame", async () => {
  const topUrl = "https://site.example/watch", frameUrl = "https://player.example/embed/1", blob = "blob:https://player.example/inner";
  const h = backgroundHarness({ native: async request => request?.action?.type === "capabilities" ? nativeCapabilities
    : request?.action?.type === "browser_media" ? { ok: false, message: "SSD-MED-002 Bu sayfada tek bir video yok" } : { ok: true, message: "Tamam" } });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "df", pageUrl: frameUrl,
    players: [{ id: "inner", title: "", urls: [blob], active: true }], sources: [] }, 7, 2);
  await h.menu("ssdownload-video", { tab: { id: 7, url: topUrl }, info: { srcUrl: blob, frameUrl, pageUrl: topUrl, frameId: 2 } });
  await h.waitFor(() => h.tabMessages.some(message => message.command === "status"));
  assert.deepEqual(h.tabMessages.filter(message => message.command === "status").map(message => message.frameId), [2]);
});

test("the tile of a small audio control hands its source to the picker", async () => {
  const audio = { srcObject: null, currentSrc: "https://cdn.example/song.mp3", src: "https://cdn.example/song.mp3", tagName: "AUDIO",
    paused: true, currentTime: 0, readyState: 1, duration: 180, loop: false, muted: false, volume: 1, poster: "",
    getAttribute() { return null; }, querySelectorAll() { return []; },
    getBoundingClientRect() { return { left: 10, top: 20, right: 310, bottom: 74, width: 300, height: 54 }; },
    checkVisibility() { return true; } };
  const page = contentHarness({ nodes: { "video, audio": [audio] }, reply: { status: "ready", usageModes: { video: true, file: true, audio: true } } });
  await vm.runInContext("refreshUsageModes()", page.context);
  const [tile] = page.tiles();
  assert.ok(tile, "the control carries its tile");
  page.gesture(tile.button);
  const gesture = page.sent.find(message => message.event === "download-video");
  const h = backgroundHarness();
  const reply = await h.content(gesture);
  assert.equal(reply?.error, undefined);
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff?.action.request.url, "https://cdn.example/song.mp3");
  assert.equal(handoff.action.request.kind, "audio");
});

test("the picker entry works in every mode that registers it", async () => {
  const modes = usage => async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { ...nativeCapabilities.result.capabilities, usage_modes: usage } } } : { ok: true, message: "Tamam" };
  const audioOnly = backgroundHarness({ native: modes({ video: false, file: true, audio: true }) });
  await audioOnly.waitFor(() => audioOnly.menuEntries.some(entry => entry.id === "ssdownload-media"));
  await audioOnly.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl: "https://site.example/watch",
    players: [{ id: "p1", title: "Film", urls: ["https://cdn.example/movie.mp4"], active: true }],
    sources: [{ url: "https://cdn.example/movie.mp4", contentType: "video/mp4", playerId: "p1" }] });
  await audioOnly.menu("ssdownload-media", { info: { srcUrl: "https://cdn.example/movie.mp4" } });
  await audioOnly.waitFor(() => audioOnly.nativeRequests.some(request => request?.action?.type === "browser_media"));
  const handoff = audioOnly.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff.action.request.url, "https://cdn.example/movie.mp4");
  assert.equal(handoff.action.request.kind, "audio");

  const fileOnly = backgroundHarness({ native: modes({ video: false, file: true, audio: false }) });
  await fileOnly.waitFor(() => fileOnly.menuEntries.some(entry => entry.id === "ssdownload-link"));
  assert.equal(fileOnly.menuEntries.some(entry => entry.id === "ssdownload-media"), false);
});

test("page-level candidates are offered only while the desktop offers site entries", async () => {
  const pageUrl = "https://watch.example/film";
  const capability = siteEntries => async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { ...nativeCapabilities.result.capabilities, site_entries: siteEntries } } } : { ok: true, message: "Tamam" };
  const offered = async siteEntries => {
    const h = backgroundHarness({ native: capability(siteEntries) });
    await h.settle();
    await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, pageTitle: "Film", players: [], sources: [],
      playerSignals: { embeds: [{ url: "https://player.example/embed/1", title: "Film" }], containers: true, playerScripts: true } });
    h.runTimers(250);
    await h.settle();
    const popup = (await popupState(h)).media.length;
    const submenu = h.menuEntries.filter(entry => entry.parentId === "ssdownload-candidates").length;
    const handoffs = () => h.nativeRequests.filter(request => request?.action?.type === "browser_media").length;
    await h.menu("ssdownload-media", { tab: { id: 7, url: pageUrl } });
    await h.waitFor(() => handoffs() > 0 || h.tabMessages.some(message => message.command === "status"));
    return { popup, submenu, handoffs: handoffs() };
  };
  assert.deepEqual(await offered(false), { popup: 0, submenu: 0, handoffs: 0 });
  assert.deepEqual(await offered(true), { popup: 2, submenu: 2, handoffs: 1 });
});

test("a page candidate of a tab without media records survives a worker restart", async () => {
  const pageUrl = "https://watch.example/film";
  const h = backgroundHarness();
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "d", pageUrl, pageTitle: "Film", players: [], sources: [],
    playerSignals: { embeds: [], containers: true, playerScripts: true } });
  await h.settle();
  const restarted = backgroundHarness({ session: h.storage.session });
  assert.deepEqual((await restarted.state(7)).videos.map(item => [item.kind, item.url]), [["page", pageUrl]]);
});

test("a request context of a tab without media records survives a worker restart", async () => {
  const url = "https://cdn.example/list/opaque", pageUrl = "https://player.example/watch";
  const h = backgroundHarness();
  await h.events.beforeHeaders.listeners[0]({ tabId: 7, requestId: "r", frameId: 2, documentId: "doc", url,
    requestHeaders: [{ name: "Accept", value: "*/*" }, { name: "Referer", value: pageUrl }] });
  await h.settle();
  const restarted = backgroundHarness({ session: h.storage.session });
  const message = { channel: "ssdownload-content", event: "manifest", documentId: "local", pageUrl,
    sources: [{ url, contentType: "application/vnd.apple.mpegurl", pageUrl }], manifest: { url, children: [] } };
  await new Promise(resolve => restarted.events.message.listeners.at(-1)(message,
    { id: "test-extension", tab: { id: 7 }, frameId: 2, documentId: "doc", url: pageUrl }, resolve));
  const item = (await restarted.state(7)).items[0];
  assert.deepEqual(JSON.parse(JSON.stringify(item?.requestHeaders ?? null)), { accept: "*/*", referer: pageUrl });
});

test("a capability mismatch is reported as such, not as a connection error", async () => {
  const h = backgroundHarness({ local: { uiLanguage: "en" }, native: async request => request?.action?.type === "capabilities"
    ? { ok: true, result: { capabilities: { ...nativeCapabilities.result.capabilities, capability_version: 2 } } } : { ok: true, message: "Tamam" } });
  await h.settle();
  assert.equal((await popupState(h)).capabilityError, "The desktop app's capability protocol is incompatible. Update the SSDownload desktop app.");
});

test("same-document blob URL swap preserves freshly captured manifests instead of falling back to the page", async () => {
  const h = backgroundHarness();
  const frameUrl = "https://player.example/embed/1";
  const manifestUrl = "https://cdn.example/film/master.m3u8";
  // 1. Initial scan with blob A.
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl: frameUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://player.example/blob-a"], active: true }], sources: [] }, 7, 2);
  // 2. Network observes HLS manifest for this frame.
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 2, documentId: "doc-1", documentUrl: frameUrl, type: "xmlhttprequest",
    url: manifestUrl, requestId: "hls-1", statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }] });
  // 3. A periodic scan lands before the player swaps its blob URL, pushing previous.updatedAt ahead of manifest.lastSeen.
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl: frameUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://player.example/blob-a"], active: true }], sources: [] }, 7, 2);
  vm.runInContext('frames.get("7\\n2").updatedAt = Date.now() + 50;', h.context);
  // 4. Player recreates its MediaSource blob URL (blob A -> blob B) on the same document and URL.
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl: frameUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://player.example/blob-b"], active: true }], sources: [] }, 7, 2);
  const state = await h.state(7);
  assert.equal(state.videos.length, 1);
  assert.equal(state.videos[0].url, manifestUrl, "manifest survives same-document blob swap");
  assert.equal(state.videos[0].kind, "hls");
});

test("a listed source of a frame that never reported its page is handed over with an address the app can read", async () => {
  const h = backgroundHarness({ tabUrl: "https://clips.example/watch/7" });
  const stream = "https://media.example/live/master.m3u8";
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 3, statusCode: 200, url: stream, responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  const { media } = await popupState(h);
  assert.equal(media.length, 1);
  const reply = await new Promise(resolve => h.events.message.listeners.at(-1)({ channel: "ssdownload-popup", command: "open-media", id: media[0].id },
    { id: "test-extension", url: "chrome-extension://test-extension/popup.html" }, resolve));
  assert.equal(reply.error, undefined);
  const { request } = h.nativeRequests.find(sent => sent?.action?.type === "browser_media").action;
  assert.equal(request.url, stream);
  assert.equal(request.source_identity.page_url, "", "the app's source identity takes a text, never null");
});

test("top_page_url ignores suspected ads, muted previews and non-downloadable records in other frames", async () => {
  const top = "https://clips.example/watch/7";
  // A suspected ad in the top document does not suppress top_page_url for the embedded player.
  const withAd = await framePlayerHandoff({
    others: [[0, { documentId: "dt", pageUrl: top, players: [{ id: "ad", title: "Ad", urls: ["https://ads.example/ad.mp4"], active: true, adSignals: ["player-identity", "skip-control"] }] }]],
    observed: [[0, "https://ads.example/ad.mp4"]]
  });
  assert.equal(withAd.top_page_url, top);

  // A muted looping unactivated preview in the top document does not suppress top_page_url.
  const withPreview = await framePlayerHandoff({
    others: [[0, { documentId: "dt", pageUrl: top, players: [{ id: "prev", title: "Preview", urls: ["https://cdn.example/prev.mp4"], active: true, loop: true, muted: true, userActivated: false }] }]],
    observed: [[0, "https://cdn.example/prev.mp4"]]
  });
  assert.equal(withPreview.top_page_url, top);

  // A blocked (403, non-downloadable) player in another frame does not suppress top_page_url.
  const h = backgroundHarness({ tabUrl: top });
  const frameUrl = "https://player.example/embed/frame.html";
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 3, documentId: "db", type: "sub_frame", url: "https://blocked.example/embed", statusCode: 403, responseHeaders: [] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "db", pageUrl: "https://blocked.example/embed",
    players: [{ id: "b", title: "Blocked", urls: ["blob:https://blocked.example/b"], active: true }], sources: [] }, 7, 3);
  const message = { channel: "ssdownload-content", documentId: "df", pageUrl: frameUrl, pageTitle: "",
    players: [{ id: "inner", title: "", urls: ["blob:https://player.example/inner"], active: true }], sources: [] };
  await h.content({ ...message, event: "scan" }, 7, 2);
  await h.content({ ...message, event: "download-video", mediaKind: "video", playerId: "inner" }, 7, 2);
  const handoff = h.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff?.action?.request?.top_page_url, top);
});

test("non-manifest MIME types at a .m3u8 URL are ignored on network and resource reports while audio/mpegurl is HLS", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const xmlUrl = "https://ads.example/manifest/video.m3u8?ad=1";
  const hlsUrl = "https://cdn.example/live/stream";
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://site.example/player"], active: true }], sources: [] });
  await h.events.beforeHeaders.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url: xmlUrl, requestId: "r-xml", requestHeaders: [] });
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url: xmlUrl, requestId: "r-xml", statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/xml" }] });
  // PerformanceObserver reports the same URL without Content-Type; the observed XML MIME must still block it.
  await h.content({ channel: "ssdownload-content", event: "resource", documentId: "doc-1", pageUrl, sources: [{ url: xmlUrl, contentType: "", kind: "url", pageUrl }] });
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url: hlsUrl, requestId: "r-hls", statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "audio/mpegurl" }] });
  const state = await h.state(7);
  assert.equal(state.candidates.length, 0);
  assert.deepEqual(state.videos.map(item => [item.kind, item.url, item.inferred]), [["hls", hlsUrl, true]]);
});

test("a disguised-extension manifest verified by the page observer is kept as HLS while plain images stay ignored", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const manifestUrl = "https://cdn.example/master.png";
  const imageUrl = "https://cdn.example/poster.png";
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://site.example/player"], active: true }], sources: [] });
  for (const [id, url] of [["r-m", manifestUrl], ["r-i", imageUrl]]) {
    await h.events.beforeHeaders.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url, requestId: id, requestHeaders: [] });
    await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url, requestId: id, statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "image/png" }] });
  }
  await h.content({ channel: "ssdownload-content", event: "manifest", documentId: "doc-1", pageUrl,
    manifest: { url: manifestUrl, kind: "hls", relations: [] },
    sources: [{ url: manifestUrl, contentType: "application/vnd.apple.mpegurl", pageUrl }] });
  const state = await h.state(7);
  assert.deepEqual(state.videos.map(item => [item.kind, item.url, item.inferred]), [["hls", manifestUrl, true]]);
  assert.ok(!state.items.some(item => item.url === imageUrl));
});

test("manifest parent-child links still collapse when variant URLs carry a fragment", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const master = "https://cdn.example/master.m3u8";
  const variant = "https://cdn.example/hd.m3u8";
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: ["blob:https://site.example/player"], active: true }], sources: [] });
  for (const [id, url] of [["r-1", master], ["r-2", variant]]) {
    await h.events.headers.listeners[0]({ tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url, requestId: id, statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }] });
  }
  await h.content({ channel: "ssdownload-content", event: "manifest", documentId: "doc-1", pageUrl,
    manifest: { url: master, kind: "hls", relations: [{ url: `${variant}#cell=cf3`, role: "variant" }] }, sources: [] });
  const state = await h.state(7);
  assert.equal(state.candidates.length, 0);
  assert.deepEqual(state.videos.map(item => [item.url, item.inferred]), [[master, true]]);
});

test("generic branded player frame titles fall back to the tab title even beside ad players", async () => {
  const top = "https://site.example/watch/42";
  const h = backgroundHarness({ tabUrl: top });
  const frameUrl = "https://player.example/shell.html";
  const manifestUrl = "https://cdn.example/film.m3u8";
  await h.events.headers.listeners[0]({ tabId: 7, frameId: 2, documentId: "df", documentUrl: frameUrl, type: "xmlhttprequest", url: manifestUrl, requestId: "r-1", statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "df", pageUrl: frameUrl, pageTitle: "Brand Video Player",
    players: [
      { id: "main", title: "Brand Video Player", urls: ["blob:https://player.example/main"], active: true },
      { id: "ad", title: "Advertisement", explicitTitle: true, urls: ["https://ads.example/ad.mp4"], active: false, played: true, adSignals: ["player-identity", "ad-title"] }
    ], sources: [] }, 7, 2, "Actual Film Title");
  const state = await h.state(7);
  assert.equal(state.videos.length, 1);
  assert.equal(state.videos[0].url, manifestUrl);
  assert.equal(state.videos[0].title, "Actual Film Title");
  assert.equal(state.videos[0].titleSource, "tab");
});

test("segments labelled with the media type of their manifest are no streams of their own", async () => {
  for (const [manifest, type, segment] of [
    ["https://cdn.example/film.m3u8", "application/vnd.apple.mpegurl", "https://cdn.example/part-900.ts"],
    ["https://cdn.example/film.mpd", "application/dash+xml", "https://cdn.example/part-900.m4s"]
  ]) {
    const h = backgroundHarness();
    const pageUrl = "https://site.example/watch";
    await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
      players: [{ id: "p1", title: "Film", urls: ["blob:https://site.example/player"], active: true }], sources: [] });
    for (const [requestId, url] of [["r-1", manifest], ["r-2", segment]]) {
      const request = { tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url, requestId };
      await h.events.beforeHeaders.listeners[0]({ ...request, requestHeaders: [] });
      await h.events.headers.listeners[0]({ ...request, statusCode: 200, responseHeaders: [{ name: "Content-Type", value: type }] });
      await h.content({ channel: "ssdownload-content", event: "resource", documentId: "doc-1", pageUrl, sources: [{ url, contentType: "", kind: "url", pageUrl }] });
    }
    const { videos } = await h.state(7);
    assert.deepEqual(videos.map(item => [item.url, item.ambiguous]), [[manifest, false]]);
  }
});

test("a video address with a fragment is handed over with the headers of its request", async () => {
  const h = backgroundHarness();
  const pageUrl = "https://site.example/watch";
  const url = "https://cdn.example/film.mp4";
  const request = { tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "media", url, requestId: "r-1" };
  await h.events.beforeHeaders.listeners[0]({ ...request, requestHeaders: [{ name: "Referer", value: pageUrl }] });
  await h.events.headers.listeners[0]({ ...request, statusCode: 206, responseHeaders: [{ name: "Content-Type", value: "video/mp4" }] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
    players: [{ id: "p1", title: "Film", urls: [`${url}#t=10`], active: true }],
    sources: [{ url: `${url}#t=10`, contentType: "video/mp4", kind: "url", playerId: "p1", pageUrl }] });
  const { videos } = await h.state(7);
  await h.menu(`ssdownload-candidate:${videos.find(item => item.playerId === "p1").videoId}`, { tab: { id: 7, url: pageUrl } });
  const { request: handed } = h.nativeRequests.find(entry => entry?.action?.type === "browser_media").action;
  assert.equal(handed.referer, pageUrl);
});

test("ad elements known only by their title leave the film its name and are marked as ads", async () => {
  const h = backgroundHarness();
  const film = "https://cdn.example/film.mp4";
  const ad = id => ({ id, title: "Advertisement", explicitTitle: true, urls: [`https://cdn.example/${id}.mp4`], active: false, played: true, adSignals: ["ad-title"] });
  await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl: "https://site.example/watch", pageTitle: "Dog digs a snow fort",
    players: [{ id: "main", title: "", urls: [film], active: true }, ad("ad-1"), ad("ad-2")], sources: [{ url: film, contentType: "video/mp4", kind: "url", playerId: "main" }] });
  const { videos } = await h.state(7);
  assert.deepEqual(videos.filter(item => !item.suspectedAd).map(item => [item.url, item.title]), [[film, "Dog digs a snow fort"]]);
});

test("a page answered at a .m3u8 address hides it unless the request was refused or a player owns the address", async () => {
  const pageUrl = "https://site.example/watch";
  const url = "https://cdn.example/film.m3u8";
  const offered = async ({ statusCode, owned }) => {
    const h = backgroundHarness();
    const request = { tabId: 7, frameId: 0, documentId: "doc-1", documentUrl: pageUrl, type: "xmlhttprequest", url, requestId: "r-1" };
    await h.events.beforeHeaders.listeners[0]({ ...request, requestHeaders: [] });
    await h.events.headers.listeners[0]({ ...request, statusCode, responseHeaders: [{ name: "Content-Type", value: "text/html" }] });
    await h.content({ channel: "ssdownload-content", event: "scan", documentId: "doc-1", pageUrl, pageTitle: "Film",
      players: [{ id: "p1", title: "Film", urls: [owned ? url : "blob:https://site.example/player"], active: true }],
      sources: [{ url, contentType: "", kind: "url", pageUrl, ...(owned ? { playerId: "p1" } : {}) }] });
    return (await h.state(7)).videos.map(item => [item.kind, item.url]);
  };
  assert.deepEqual(await offered({ statusCode: 200, owned: false }), [["page", pageUrl]]);
  assert.deepEqual(await offered({ statusCode: 404, owned: false }), [["page", pageUrl]]);
  // The page of a refused request describes the refusal, not the address.
  assert.deepEqual(await offered({ statusCode: 401, owned: false }), [["hls", url]]);
  assert.deepEqual(await offered({ statusCode: 403, owned: false }), [["hls", url]]);
  assert.deepEqual(await offered({ statusCode: 200, owned: true }), [["hls", url]]);
});

test("a hidden second embed withholds top_page_url without being offered", async () => {
  const top = "https://site.example/watch/99";
  const shown = "https://player.example/player/shell.html";
  const hidden = "https://other.example/player/second.html";
  const handedOver = async hiddenEmbeds => {
    const h = backgroundHarness({ tabUrl: top });
    await h.content({ channel: "ssdownload-content", event: "scan", documentId: "dt", pageUrl: top, pageTitle: "Film", players: [], sources: [],
      playerSignals: { embeds: [{ url: shown, title: "One" }], hiddenEmbeds, containers: false, playerScripts: false } });
    const videos = (await h.state(7)).videos;
    assert.ok(!videos.some(item => item.url === hidden));
    await h.menu(`ssdownload-candidate:${videos.find(item => item.url === shown).videoId}`, { tab: { id: 7, url: top } });
    return h.nativeRequests.find(request => request?.action?.type === "browser_media").action.request.top_page_url;
  };
  assert.equal(await handedOver([]), top);
  assert.equal(await handedOver([shown]), top);
  assert.equal(await handedOver([hidden]), undefined);
});

test("a lone embed candidate receives top_page_url fallback while multiple embeds do not", async () => {
  const top = "https://site.example/watch/99";
  const embedOne = "https://player.example/player/shell.html";
  const embedTwo = "https://other.example/player/second.html";
  const single = backgroundHarness({ tabUrl: top });
  await single.content({ channel: "ssdownload-content", event: "scan", documentId: "dt", pageUrl: top, pageTitle: "Film", players: [], sources: [],
    playerSignals: { embeds: [{ url: embedOne, title: "Brand Video Player" }], containers: true, playerScripts: false } });
  await single.content({ channel: "ssdownload-content", event: "scan", documentId: "df", pageUrl: embedOne, pageTitle: "Brand Video Player",
    players: [{ id: "p1", title: "Brand Video Player", urls: ["blob:https://player.example/p1"], active: true }], sources: [] }, 7, 2);
  const embedRecord = (await single.state(7)).videos.find(item => String(item.videoId).includes(":embed:"));
  assert.ok(embedRecord);
  await single.menu(`ssdownload-candidate:${embedRecord.videoId}`, { tab: { id: 7, url: top } });
  const handoff = single.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(handoff?.action?.request?.url, embedOne);
  assert.equal(handoff?.action?.request?.top_page_url, top);

  const multi = backgroundHarness({ tabUrl: top });
  await multi.content({ channel: "ssdownload-content", event: "scan", documentId: "dt", pageUrl: top, pageTitle: "Film", players: [], sources: [],
    playerSignals: { embeds: [{ url: embedOne, title: "One" }, { url: embedTwo, title: "Two" }], containers: true, playerScripts: false } });
  const firstEmbed = (await multi.state(7)).videos.find(item => String(item.videoId).includes(":embed:") && item.url === embedOne);
  await multi.menu(`ssdownload-candidate:${firstEmbed.videoId}`, { tab: { id: 7, url: top } });
  const multiHandoff = multi.nativeRequests.find(request => request?.action?.type === "browser_media");
  assert.equal(multiHandoff?.action?.request?.top_page_url, undefined);
});
