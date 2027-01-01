"use strict";

// Shared by the node:test files (not a test file itself): the browser the extension's worker runs in,
// for tests that look only at what the product ships - the popup, the context menu, the page's messages
// and what reaches the desktop. The browser outlives the worker: `restart` is an idle stop followed by
// an event that wakes a new worker on the same tabs, menus, storage and downloads.
const assert = require("node:assert/strict");
const { createHash, webcrypto } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { extensionDir, i18nApi, loadI18n, tabsQuery } = require("./i18n-harness");

const firefoxDir = path.resolve(__dirname, "..", "firefox");
const WORKER_FILES = ["codes.js", "events.js", "background.js", "relay-background.js"];
const EXTENSION_ID = "test-extension";
const plain = value => value === undefined ? undefined : JSON.parse(JSON.stringify(value));

function event() {
  const listeners = [];
  return { listeners, addListener(listener) { listeners.push(listener); }, fire(...args) { for (const listener of listeners) listener(...args); } };
}
// A webRequest event delivers only the request types its listener asked for.
function requestEvent() {
  const listeners = [];
  return { addListener(listener, filter) { listeners.push({ listener, types: filter.types }); },
    fire(details) { for (const { listener, types } of listeners) if (types.includes(details.type)) listener(details); } };
}

async function settle() {
  for (let round = 0; round < 6; round += 1) await new Promise(resolve => setImmediate(resolve));
}

// The worker's clock: time passes only in `advance`, which runs the timers that fall due on the way.
function fakeClock() {
  const timers = new Map();
  let now = Date.UTC(2026, 0, 1), nextTimer = 0;
  class Clock extends Date {
    constructor(...args) { super(...(args.length ? args : [now])); }
    static now() { return now; }
  }
  return {
    Date: Clock, now: () => now,
    setTimeout(callback, delay = 0) { nextTimer += 1; timers.set(nextTimer, { callback, at: now + delay }); return nextTimer; },
    clearTimeout(id) { timers.delete(id); },
    clear() { timers.clear(); },
    async advance(ms) {
      const end = now + ms;
      for (;;) {
        const [due] = [...timers].filter(([, timer]) => timer.at <= end).sort((left, right) => left[1].at - right[1].at);
        if (!due) break;
        timers.delete(due[0]);
        now = Math.max(now, due[1].at);
        due[1].callback();
        await settle();
      }
      now = end;
      await settle();
    }
  };
}

// The browser's download list. `server` says how the file's server answers a second request: `ranges`
// for one that continues, `repeatable` for one that asks again from the start.
//
// Chrome keeps the connection of a paused download and gives every download an ID for good. Firefox
// (DownloadCore.sys.mjs, ext-downloads.js) pauses by cancelling, resumes only what has received bytes, by
// a new request that starts over without ranges, and numbers its downloads from 1 in every session.
function downloadsDouble({ firefox, clock, onCreated }) {
  let items = new Map(), nextId = 0;
  const calls = [];
  const view = ({ server, ...item }) => ({ ...item });
  const find = id => {
    const item = items.get(id);
    if (!item) throw new Error(firefox ? `Invalid download id ${id}` : "Invalid downloadId");
    return item;
  };
  return {
    calls,
    list: () => [...items.values()].map(view),
    // Announces a download the user started.
    async start({ server = {}, ...fields }) {
      nextId += 1;
      const item = { id: nextId, state: "in_progress", paused: false, canResume: false, bytesReceived: 0, filename: "", mime: "", incognito: false,
        startTime: new Date(clock.now()).toISOString(), server: { ranges: true, repeatable: true, ...server },
        ...(firefox ? { cookieStoreId: "firefox-default" } : { finalUrl: fields.url }), ...fields };
      items.set(item.id, item);
      onCreated(view(item));
      await settle();
      return item.id;
    },
    change(id, fields) { Object.assign(find(id), fields); },
    remove(id) { items.delete(id); },
    newSession() {
      if (!firefox) return;
      const kept = [...items.values()];
      items = new Map();
      nextId = 0;
      for (const item of kept) { nextId += 1; items.set(nextId, Object.assign(item, { id: nextId })); }
    },
    api: {
      async pause(id) {
        calls.push(["pause", id]);
        const item = find(id);
        if (item.state !== "in_progress") throw new Error("Download must be in progress");
        if (!firefox) { Object.assign(item, { paused: true, canResume: true }); return; }
        const partial = item.bytesReceived > 0;
        Object.assign(item, { state: "interrupted", error: "USER_CANCELED", paused: partial, canResume: partial });
      },
      async resume(id) {
        calls.push(["resume", id]);
        const item = find(id);
        if (!item.canResume) throw new Error(`Download ${id} cannot be resumed`);
        Object.assign(item, { state: "in_progress", paused: false });
        if (!firefox || item.server.ranges) return;
        item.bytesReceived = 0;
        if (!item.server.repeatable) Object.assign(item, { state: "interrupted", canResume: false, error: "SERVER_FORBIDDEN" });
      },
      async cancel(id) {
        calls.push(["cancel", id]);
        const item = find(id);
        if (item.state === "complete") throw new Error(`Download ${id} is already complete`);
        Object.assign(item, { state: "interrupted", canResume: false, error: "USER_CANCELED" });
      },
      async erase({ id }) {
        calls.push(["erase", id]);
        return items.delete(id) ? [id] : [];
      },
      async search({ id }) { return [...items.values()].filter(item => id === undefined || item.id === id).map(view); }
    }
  };
}

const originOf = url => { try { return new URL(url).origin; } catch (_) { return "null"; } };
// The site of a fixture address: its last two labels, as the public suffix list gives for *.example,
// or three below pages.example, which gives every customer a site.
const siteName = url => { const { protocol, hostname } = new URL(url); return `${protocol}//${hostname.split(".").slice(hostname.endsWith(".pages.example") ? -3 : -2).join(".")}`; };

async function openBrowser({ firefox = false, running = true, language = "en", fetch: answer, technicalData = true, permissionsKnown = null,
  tabs = [{ id: 7, url: "https://site.example/watch", title: "Film" }] } = {}) {
  const clock = fakeClock();
  const directory = firefox ? firefoxDir : extensionDir;
  const read = name => fs.readFileSync(path.join(directory, name), "utf8");
  const getURL = (resource = "") => `${firefox ? "moz" : "chrome"}-extension://test/${resource}`;
  const tabList = new Map(), alarms = new Map(), menus = [];
  const storage = { local: {}, session: {} };
  const nativeCalls = [], tabMessages = [], fetches = [], cookies = [];
  // What a test makes the browser refuse: the write that remembers a taken-over copy.
  const failures = { takeoverStore: false };
  let focusedWindow = 1, documents = 0, requests = 0, cookiesGranted = false, clicking = false, events = null;
  // The desktop's answers; a test replaces one to make it refuse, fail or finish a job.
  // `capabilities` is what it reports beside the fields every app since 1.6.1 has.
  const desktop = { running, capabilities: {}, refreshJobs: [], add: () => ({ ok: true, message: "OK" }), media: () => ({ ok: true, message: "OK" }),
    status: () => ({ found: true, state: "queued", received: false }) };

  function addTab({ id, url, title = "", active = true, windowId = 1, incognito = false, cookieStoreId, frames = [] }) {
    const tree = new Map([[0, { frameId: 0, parentFrameId: -1, url, documentId: `doc-${id}` }]]);
    for (const frame of frames) tree.set(frame.frameId, { parentFrameId: 0, documentId: `doc-${id}-${frame.frameId}`, ...frame });
    const store = cookieStoreId ?? (firefox ? "firefox-default" : undefined);
    tabList.set(id, { id, title, active, windowId, incognito, frames: tree, reports: new Map(), links: new Map(), ...(store ? { cookieStoreId: store } : {}) });
  }
  for (const tab of tabs) addTab(tab);
  const frameOf = (tab, frame) => tabList.get(tab).frames.get(frame);
  const tabInfo = ({ frames, reports, links, ...tab }) => ({ ...tab, url: frames.get(0).url });
  // A `sandboxed` frame has an opaque origin; another about:blank or about:srcdoc frame has its parent's.
  const frameOrigin = (tab, { url, parentFrameId, sandboxed }) => sandboxed ? "null"
    : /^about:/.test(url) && parentFrameId >= 0 ? frameOrigin(tab, frameOf(tab, parentFrameId)) : originOf(url);
  // The address behind that origin, which Firefox names; none for an opaque one.
  const principalAddress = (tab, { url, parentFrameId, sandboxed }) => sandboxed || originOf(url) === "null" && parentFrameId < 0 ? undefined
    : /^about:/.test(url) ? principalAddress(tab, frameOf(tab, parentFrameId)) : originOf(url) === "null" ? undefined : url;

  const downloads = downloadsDouble({ firefox, clock, onCreated: item => events.download.fire(item) });

  function area(name) {
    const store = storage[name];
    return {
      async get(keys) {
        if (Array.isArray(keys)) return Object.fromEntries(keys.filter(key => key in store).map(key => [key, plain(store[key])]));
        return { ...keys, ...plain(store) };
      },
      async set(values) {
        if (failures.takeoverStore && "takeovers" in values) throw new Error("QUOTA_BYTES quota exceeded");
        for (const [key, value] of Object.entries(values)) store[key] = plain(value);
      }
    };
  }

  function native(action) {
    nativeCalls.push(action);
    if (!desktop.running) return { ok: false, message: "SSD-BRG-005 SSDownload could not be reached" };
    switch (action.type) {
      case "capabilities": return { ok: true, result: { capabilities: { protocol: 2, capability_version: 3, site_entries: true, browser_takeover: true,
        add_status: true, usage_modes: { video: true, file: true, audio: true }, language, onboarding_version: 1, settings_revision: 1,
        source_refresh_jobs: desktop.refreshJobs, ...desktop.capabilities } } };
      case "add": return desktop.add(action.request);
      case "browser_media": return desktop.media(action.request);
      case "add_status": return { ok: true, message: "OK", result: { add_status: action.request_ids.map(id => ({ request_id: id, ...desktop.status(id) })) } };
      default: return { ok: true, message: "OK" };
    }
  }

  // Chrome's partition of a frame: the top document's site and whether an ancestor is on another one.
  function partitionKey({ tabId, frameId }) {
    const top = siteName(frameOf(tabId, 0).url);
    let crossSite = false;
    for (let frame = frameOf(tabId, frameId); frame; frame = frameOf(tabId, frame.parentFrameId)) {
      const origin = frameOrigin(tabId, frame);
      crossSite ||= origin === "null" || siteName(origin) !== top;
    }
    return { topLevelSite: top, hasCrossSiteAncestor: crossSite };
  }

  function dispatch(message, sender) {
    return new Promise(resolve => {
      const answers = events.message.listeners.map(listener => listener(message, sender, resolve));
      if (!answers.includes(true)) resolve(undefined);
    });
  }

  // The message content.js builds from a document as it is now.
  function reportMessage(tabId, frameId, { event: name = "scan", players = [], sources = [], signals, title = "", ...fields }) {
    const frame = frameOf(tabId, frameId);
    return { channel: "ssdownload-content", event: name, documentId: frame.documentId, pageUrl: frame.url, pageTitle: title, siteNames: [], players, sources,
      playerSignals: signals ?? { embeds: [], containers: false, playerScripts: false }, ...fields };
  }
  function send(message, tabId = 7, frameId = 0) {
    const frame = frameOf(tabId, frameId);
    return dispatch(plain(message), { id: EXTENSION_ID, url: frame.url, origin: frameOrigin(tabId, frame), frameId, documentId: frame.documentId, tab: tabInfo(tabList.get(tabId)) });
  }

  function start() {
    clock.clear();
    events = { message: event(), installed: event(), startup: event(), suspend: event(), updated: event(), removed: event(), activated: event(),
      permitted: event(), refused: event(), committed: event(), history: event(), fragment: event(), focus: event(), alarm: event(), menu: event(), download: event(), storage: event(),
      beforeSendHeaders: requestEvent(), beforeRedirect: requestEvent(), headersReceived: requestEvent() };
    const browser = {
      i18n: i18nApi(language),
      runtime: { id: EXTENSION_ID, lastError: null, getURL, getManifest: () => ({ version: "1.0.0" }),
        async sendNativeMessage(_host, request) { return plain(await native(plain(request.action))); },
        connectNative() { throw new Error("This test has no browser transfer"); },
        onMessage: events.message, onInstalled: events.installed, onStartup: events.startup, onSuspend: events.suspend },
      storage: { local: area("local"), session: area("session"), onChanged: events.storage },
      alarms: { async create(name, info) { alarms.set(name, info); }, async get(name) { return alarms.has(name) ? { name, ...alarms.get(name) } : undefined; },
        async clear(name) { return alarms.delete(name); }, onAlarm: events.alarm },
      webRequest: { onBeforeSendHeaders: events.beforeSendHeaders, onBeforeRedirect: events.beforeRedirect, onHeadersReceived: events.headersReceived },
      webNavigation: { onCommitted: events.committed, onHistoryStateUpdated: events.history, onReferenceFragmentUpdated: events.fragment,
        async getFrame({ tabId, frameId }) { return plain(tabList.get(tabId)?.frames.get(frameId)) ?? null; },
        async getAllFrames({ tabId }) { return tabList.has(tabId) ? plain([...tabList.get(tabId).frames.values()]) : null; } },
      windows: { onFocusChanged: events.focus },
      downloads: { ...downloads.api, onCreated: events.download },
      permissions: { async contains() { return cookiesGranted; },
        // Firefox takes the question only from the click's own handler, not after a wait in it.
        async request() {
          if (firefox && !clicking) throw new Error("permissions.request may only be called from a user input handler");
          cookiesGranted = true;
          return true;
        },
        // Tells what was allowed when it was asked, however late the answer arrives.
        async getAll() {
          const granted = { permissions: [], origins: [], ...(firefox ? { data_collection: technicalData ? ["technicalAndInteraction"] : [] } : {}) };
          await permissionsKnown;
          return granted;
        },
        onAdded: events.permitted, onRemoved: events.refused },
      cookies: {
        async getAllCookieStores() {
          const stores = new Map();
          for (const tab of tabList.values()) {
            const id = tab.cookieStoreId ?? (tab.incognito ? "1" : "0");
            stores.set(id, [...(stores.get(id) || []), tab.id]);
          }
          return [...stores].map(([id, tabIds]) => ({ id, tabIds }));
        },
        async getAll(details) {
          // Firefox refuses a key without a cross-site ancestor for an address cross-site to its top site.
          if (firefox && details.partitionKey?.hasCrossSiteAncestor === false && siteName(details.url) !== siteName(details.partitionKey.topLevelSite)) {
            throw new Error("Invalid value for 'partitionKey' attribute");
          }
          return cookies.filter(cookie => cookie.storeId === details.storeId && !!cookie.partitionKey === !!details.partitionKey).map(plain);
        },
        ...(firefox ? {} : { async getPartitionKey(details) { return { partitionKey: partitionKey(details) }; } })
      },
      tabs: { onUpdated: events.updated, onRemoved: events.removed, onActivated: events.activated,
        async get(id) { if (!tabList.has(id)) throw new Error(`No tab with id: ${id}.`); return tabInfo(tabList.get(id)); },
        async query(info) {
          const focused = tab => tab.windowId === focusedWindow;
          return tabsQuery([...tabList.values()].map(tab => ({ ...tabInfo(tab), currentWindow: focused(tab), lastFocusedWindow: focused(tab) })))(info);
        },
        async create() { return { id: 99 }; },
        // A document answers `report` as content.js does: with what it holds now.
        async sendMessage(tabId, message, options) {
          const tab = tabList.get(tabId);
          if (!tab) throw new Error("Could not establish connection. Receiving end does not exist.");
          tabMessages.push({ tabId, ...plain(message), ...(options ?? {}) });
          if (message.command === "page-links") {
            const links = tab.links.get(options.frameId);
            if (!links) throw new Error("Could not establish connection. Receiving end does not exist.");
            return plain({ links, truncated: false });
          }
          if (message.command !== "report") return undefined;
          for (const [frameId, fields] of tab.reports) {
            if (options?.frameId === undefined || options.frameId === frameId) await send(reportMessage(tabId, frameId, { ...fields, event: "scan" }), tabId, frameId);
          }
          return undefined;
        } },
      action: { async setBadgeText() {}, async setBadgeBackgroundColor() {}, async setTitle() {} },
      contextMenus: { onClicked: events.menu, async removeAll() { menus.length = 0; }, create(entry) { menus.push(plain(entry)); } }
    };
    const context = vm.createContext({ browser, URL, TextEncoder, TextDecoder, AbortController, queueMicrotask,
      Date: clock.Date, setTimeout: clock.setTimeout, clearTimeout: clock.clearTimeout,
      // Hashed in place, so nothing the worker waits for depends on another thread's timing.
      crypto: { randomUUID: () => webcrypto.randomUUID(), getRandomValues: array => webcrypto.getRandomValues(array),
        subtle: { async digest(_algorithm, bytes) { return createHash("sha256").update(bytes).digest(); } } },
      async fetch(url) { fetches.push(url); return answer ? answer(url) : { ok: false, body: null }; } });
    loadI18n(context);
    for (const name of WORKER_FILES) vm.runInContext(read(name), context, { filename: name });
  }

  // The real popup.js against the worker, with the few elements it draws into.
  async function openPopup() {
    const node = () => {
      let text = "";
      return { children: [], listeners: {}, hidden: false, checked: false, disabled: false,
        get textContent() { return text; }, set textContent(value) { text = String(value); this.children.length = 0; },
        append(...nodes) { this.children.push(...nodes); }, addEventListener(name, listener) { this.listeners[name] = listener; }, getAttribute() { return null; } };
    };
    const elements = new Map();
    const element = id => { if (!elements.has(id)) elements.set(id, node()); return elements.get(id); };
    const context = vm.createContext({
      document: { documentElement: {}, getElementById: element, createElement: node, querySelectorAll: () => [] }, window: { close() {} }, setTimeout: () => 0,
      browser: { i18n: i18nApi(language), storage: { local: area("local"), onChanged: event() }, tabs: { async create() {} },
        runtime: { lastError: null, getURL, sendMessage(message, callback) {
          const reply = dispatch(plain(message), { id: EXTENSION_ID, url: getURL("popup.html") }).then(plain);
          if (!callback) return reply;
          reply.then(callback);
          return undefined;
        } } } });
    loadI18n(context);
    vm.runInContext(read("popup.js"), context, { filename: "popup.js" });
    await settle();
    const buttons = () => element("media").children.map(item => item.children[0]);
    return {
      labels: () => buttons().map(button => button.children[0].textContent),
      status: () => element("status").textContent,
      offersPageLinks: () => element("page-links").hidden === false,
      async pageLinks() { await element("page-links").listeners.click(); await settle(); },
      siteHidden: () => element("hide-site").checked,
      async hideSite(value) { await element("hide-site").listeners.change({ target: { checked: value } }); await settle(); },
      async click(index) { await buttons()[index].listeners.click(); await settle(); }
    };
  }

  const h = {
    storage, desktop, cookies, failures, fetches, downloads, tabMessages, settle, openPopup, send,
    advance: ms => clock.advance(ms),
    // The user's switch for technical data in the add-on's settings.
    async allowTechnicalData(value) {
      technicalData = value;
      (value ? events.permitted : events.refused).fire({ permissions: [], origins: [], data_collection: ["technicalAndInteraction"] });
      await settle();
    },
    nativeCalls: () => nativeCalls,
    calls: type => nativeCalls.filter(action => action.type === type),
    handoffs: () => nativeCalls.filter(action => action.type === "browser_media").map(action => action.request),
    adds: () => nativeCalls.filter(action => action.type === "add").map(action => action.request),
    notices: () => tabMessages.filter(message => message.command === "status").map(message => message.message),
    // An idle stop writes the session and forgets everything else; the new worker is not waited for.
    async restart() { await clock.advance(1000); start(); },
    async restartBrowser() {
      await clock.advance(1000);
      storage.session = {};
      alarms.clear();
      downloads.newSession();
      start();
      await settle();
    },
    // A page message as content.js sends it; the document keeps it for the tile and for `report`.
    async scan({ tab = 7, frame = 0, ...fields } = {}) {
      tabList.get(tab).reports.set(frame, fields);
      const reply = await send(reportMessage(tab, frame, fields), tab, frame);
      await settle();
      return reply;
    },
    // The links content.js finds in a document; one without them has no content script.
    links(links, { tab = 7, frame = 0 } = {}) { tabList.get(tab).links.set(frame, links); },
    // The click on a player's tile, whose message names no page title.
    async tile(playerId, { tab = 7, frame = 0, mediaKind = "video" } = {}) {
      const fields = tabList.get(tab).reports.get(frame);
      const reply = await send(reportMessage(tab, frame, { ...fields, event: "download-video", mediaKind, playerId, pageTitle: undefined }), tab, frame);
      await settle();
      return plain(reply);
    },
    // One request and its answer. The document in the frame `by` asked for it, or nobody's when the user
    // `typed` the address. Chrome tells the origin that asked, "null" for an opaque one, and leaves it out
    // where the extension may not read it (`unreadable`). Firefox tells the address of the document that
    // asked and of the one the answer is for, neither for an opaque origin, and a navigation of the tab is
    // for none. A navigation names no document ID: it has none yet. `meanwhile` runs before the answer,
    // which comes from the address `redirect` when the server sends the browser there.
    async network({ tab = 7, frame = 0, by = frame, url, type = "xmlhttprequest", method = "GET", status = 200, mime = "", headers = {}, disposition, typed = false, unreadable = false, redirect, meanwhile }) {
      const asker = frameOf(tab, by), origin = frameOrigin(tab, asker);
      const originUrl = typed ? undefined : principalAddress(tab, asker);
      const documentUrl = type === "main_frame" ? undefined : principalAddress(tab, type === "sub_frame" ? frameOf(tab, asker.parentFrameId) : asker);
      const site = typed ? "none" : origin === originOf(url) ? "same-origin" : origin !== "null" && siteName(origin) === siteName(url) ? "same-site" : "cross-site";
      requests += 1;
      const details = { tabId: tab, frameId: frame, requestId: String(requests), url, type, method,
        ...(firefox ? { originUrl, documentUrl } : typed || unreadable ? {} : { initiator: origin }),
        ...(type === "main_frame" || type === "sub_frame" ? {} : { documentId: asker.documentId }) };
      events.beforeSendHeaders.fire({ ...details, requestHeaders: Object.entries({ ...headers, ...(url.startsWith("https:") ? { "Sec-Fetch-Site": site } : {}) }).map(([name, value]) => ({ name, value })) });
      if (redirect) {
        events.beforeRedirect.fire({ ...details, redirectUrl: redirect, statusCode: 302 });
        details.url = redirect;
        events.beforeSendHeaders.fire({ ...details, requestHeaders: [] });
      }
      await meanwhile?.();
      events.headersReceived.fire({ ...details, statusCode: status, responseHeaders: [{ name: "Content-Type", value: mime },
        ...(disposition ? [{ name: "Content-Disposition", value: disposition }] : [])] });
      await settle();
    },
    // A new document in a frame. Chrome reports `loading` for the tab whichever frame it is.
    async navigate(url, { tab = 7, frame = 0, documentId, frames = [] } = {}) {
      const state = tabList.get(tab);
      const parentFrameId = state.frames.get(frame)?.parentFrameId ?? (frame === 0 ? -1 : 0);
      documents += 1;
      if (frame === 0) { state.frames.clear(); state.reports.clear(); }
      state.reports.delete(frame);
      const shown = { frameId: frame, parentFrameId, url, documentId: documentId ?? `new-doc-${documents}` };
      state.frames.set(frame, shown);
      for (const child of frames) state.frames.set(child.frameId, { parentFrameId: 0, documentId: `new-doc-${documents}-${child.frameId}`, ...child });
      events.updated.fire(tab, { status: "loading", ...(frame === 0 ? { url } : {}) }, tabInfo(state));
      events.committed.fire({ tabId: tab, frameId: frame, documentId: shown.documentId, url, timeStamp: clock.now() });
      await settle();
    },
    // The document was served with `Content-Security-Policy: sandbox`.
    sandbox({ tab = 7, frame = 0 } = {}) { frameOf(tab, frame).sandboxed = true; },
    // pushState, replaceState and hash links: the document stays, and Chrome still reports `loading`.
    async sameDocument(url, { tab = 7, hash = false } = {}) {
      const state = tabList.get(tab), shown = state.frames.get(0), moved = shown.url !== url;
      shown.url = url;
      events.updated.fire(tab, { status: "loading" }, tabInfo(state));
      if (moved) events.updated.fire(tab, { url }, tabInfo(state));
      (hash ? events.fragment : events.history).fire({ tabId: tab, frameId: 0, documentId: shown.documentId, url, timeStamp: clock.now() });
      events.updated.fire(tab, { status: "complete" }, tabInfo(state));
      await settle();
    },
    async focusWindow(windowId) { focusedWindow = windowId; events.focus.fire(windowId); await settle(); },
    entry: title => menus.find(entry => typeof title === "string" ? entry.title === title : title.test(entry.title ?? "")),
    // The entries a right-click offers. Firefox reports a click inside a frame as `frame`, and as `page`
    // only when nothing else applies; Chrome counts the empty area of a frame as `page` as well.
    menuFor({ frame = false, link = false, media = null } = {}) {
      const contexts = [...(link ? ["link"] : []), ...(media ? [media] : []), ...(frame ? ["frame"] : []), ...(!link && !media && !(frame && firefox) ? ["page"] : [])];
      return menus.filter(entry => entry.contexts.some(context => contexts.includes(context))).map(entry => entry.title);
    },
    async click(entry, { tab = 7, ...info } = {}) {
      assert.ok(entry, "the context menu has the entry");
      const state = tabInfo(tabList.get(tab));
      clicking = true;
      events.menu.fire({ menuItemId: entry.id, pageUrl: state.url, frameId: 0, ...info }, state);
      clicking = false;
      await settle();
    }
  };
  start();
  await settle();
  return h;
}

module.exports = { openBrowser, plain, settle };
