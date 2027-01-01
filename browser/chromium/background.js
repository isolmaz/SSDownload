"use strict";

const api = globalThis.browser || chrome;
const isPromiseApi = typeof globalThis.browser !== "undefined";
// Firefox serves extension pages from moz-extension:, Chrome from chrome-extension:.
// The namespace alone cannot tell them apart in tests or in Chromium forks.
const isFirefoxRuntime = (() => {
  try { return api.runtime.getURL("").startsWith("moz-extension://"); } catch (_) { return false; }
})();
// Every user-visible text goes through i18n.js (loaded first by service-worker.js); the
// language is the desktop app's, learned from its capabilities reply.
const { t } = SSDownloadI18n;
const HOST = "com.ssdownload.desktop";
const MAX_MEDIA_PER_TAB = 200;
const REQUEST_CONTEXT_MAX_AGE = 120000;
const CAPABILITY_CACHE_AGE = 60000;
const CAPABILITY_ERROR_AGE = 5000;
const CAPABILITY_MISMATCH = "SSD-BRG-006";
const SESSION_SAVE_DELAY = 750;
const MANIFEST_READ_DELAY = 1500;
const DUPLICATE_ADD_WINDOW = 10000;
// How many links of a page one hand-over may carry, and how many bytes: the native message that
// takes them to the desktop holds 1 MiB. The desktop refuses more links than this.
const MAX_PAGE_LINKS = 2000;
const PAGE_LINKS_BYTES = 768 * 1024;
// The page markup a handoff may carry for the error report, bounded in bytes: a truncated
// capture says so in place, and neither side of the wire ever sees more than the bound.
const PAGE_HTML_LIMIT = 192 * 1024;
const PAGE_HTML_TRUNCATION = "<!-- ssdownload:page-html-truncated -->";
const mediaByTab = new Map();
// Tab ID -> the sign of DRM its page gave, "license" or "eme", which the popup tells the user.
const drmCues = new Map();
const tickets = new Map();
// launch key -> { id, tabId, url, at }; persisted so a service-worker restart
// reuses the desktop launch the user is still looking at instead of re-analysing.
const launches = new Map();
const frames = new Map();
const requestContexts = new Map();
const frameResponses = new Map();
const manifestLinks = new Map();
const manifestTasks = new Map();
const observationLimits = new Set();
// Addresses a page sent a form to, newest last (see `takeoverCandidate`).
const postedAddresses = new Set();
let manifestActive = 0;
let detectionEnabled = true;
let capabilityState = { status:"unknown", usageModes:null, sourceRefreshJobs:[], checkedAt:0, error:t("capabilitiesNotVerified") };
let capabilityTask = null;
// The desktop's lists for the download takeover as it last sent them: the file types it takes over,
// null for an older app, which has none and gets TAKEOVER_EXTENSIONS, and the sites whose downloads
// stay in the browser. The local store keeps them for a worker that starts without the app.
let takeoverRules = { extensions: null, hosts: [] };
// Signature of the last capability state broadcast to the tabs; a refresh that
// computes the same signature changes nothing for them and is not re-broadcast.
let capabilitySignature = null;
// Observation capabilities per frame key, held while the frame has no record: the page
// world sends them once per document, and this copy restores them with the next report.
const pendingCapabilities = new Map();
// Tabs that lost the record of a frame with a player to the limit below. An unchanged page
// reports nothing, so such a tab is asked for its players once the user turns to it: asking
// at once would only push out the next tab's record.
const evictedTabs = new Set();
const MAX_FRAMES = 50;

// A frame without a player or a player signal has nothing to offer and goes first, then the
// frame that reported longest ago.
function evictOldestFrames() {
  while (frames.size > MAX_FRAMES) {
    const all = [...frames], idle = all.filter(([, frame]) => !frame.players.length && !frame.playerSignals);
    const [key, frame] = (idle.length ? idle : all).reduce((oldest, entry) => entry[1].updatedAt < oldest[1].updatedAt ? entry : oldest);
    frames.delete(key);
    if (frame.observationCapabilities) holdCapabilities(key, frame.documentId, frame.observationCapabilities);
    if (!idle.length) evictedTabs.add(frame.tabId);
  }
}
function holdCapabilities(key, documentId, capabilities) {
  pendingCapabilities.set(key, { documentId, capabilities });
  while (pendingCapabilities.size > 200) pendingCapabilities.delete(pendingCapabilities.keys().next().value);
}
// The documents answer with an ordinary report before this resolves; a page too busy to
// answer holds up what the user opened for half a second at most.
async function recoverFrames(tabId) {
  if (!evictedTabs.delete(tabId)) return;
  const asked = invoke(api.tabs, "sendMessage", tabId, { channel: "ssdownload-background", command: "report" }).catch(() => {});
  await Promise.race([asked, new Promise(resolve => setTimeout(resolve, 500))]);
}

function invoke(target, method, ...args) {
  if (isPromiseApi) return target[method](...args);
  return new Promise((resolve, reject) => {
    target[method](...args, (value) => {
      const error = api.runtime.lastError;
      if (error) reject(new Error(error.message));
      else resolve(value);
    });
  });
}

// The toolbar action opens popup.html, where the global switch is flipped; the badge
// and tooltip are the always-visible reading of that switch.
function toggleState() {
  return detectionEnabled
    ? { text: t("stateOn"), color: "#16803a", title: t("actionTitleOn") }
    : { text: t("stateOff"), color: "#5f6368", title: t("actionTitleOff") };
}
// Completed downloads since the popup was last opened; the badge shows the count.
let pendingCompletions = 0, completedBaseline = null, lastHandoffAt = 0;
const COMPLETION_POLL_WINDOW = 3 * 60 * 60 * 1000;
// The worker is suspended and restarted many times while one download runs, so the counters
// live in the session store: a restart must forget neither the baseline the completed jobs
// are counted from nor the recent handoff that keeps the completion poll alive.
function saveCompletion() {
  invoke(api.storage.session, "set", { completion: { pending: pendingCompletions, baseline: completedBaseline, handoffAt: lastHandoffAt } }).catch(() => {});
}
function noteHandoff() {
  lastHandoffAt = Date.now();
  saveCompletion();
}
function actionState() {
  if (detectionEnabled && pendingCompletions > 0) {
    return { text: String(Math.min(pendingCompletions, 99)), color: "#34c759",
      title: pendingCompletions === 1 ? t("actionTitleOneCompleted") : t("actionTitleCompleted", pendingCompletions) };
  }
  return toggleState();
}
function noteCompletedJobs(count) {
  if (!Number.isInteger(count) || count < 0) return;
  if (completedBaseline === null || count < completedBaseline) { completedBaseline = count; saveCompletion(); return; }
  const pending = count - completedBaseline;
  if (pending !== pendingCompletions) { pendingCompletions = pending; saveCompletion(); applyActionState(); }
}
// The whole label is global on purpose: a per-tab badge would override the
// ON/OFF switch on the tab that just acted and hide the state the user is
// about to toggle. Per-tab results go to the native message list instead.
async function applyActionState() {
  const state = actionState();
  try {
    await invoke(api.action, "setTitle", { title: state.title });
    await invoke(api.action, "setBadgeText", { text: state.text });
    await invoke(api.action, "setBadgeBackgroundColor", { color: state.color });
  } catch (_) {}
}
function clearDiscoveries() {
  mediaByTab.clear();
  postedAddresses.clear();
  frames.clear();
  evictedTabs.clear();
  pendingCapabilities.clear();
  requestContexts.clear();
  manifestLinks.clear();
  manifestTasks.clear();
  frameResponses.clear();
  drmCues.clear();
}
async function setDetectionEnabled(enabled) {
  detectionEnabled = enabled === true;
  await invoke(api.storage.local, "set", { detectionEnabled });
  if (!detectionEnabled) clearDiscoveries();
  saveSession();
  await applyActionState();
  return detectionEnabled;
}
// Clicks are serialized: a burst must not interleave reads and writes, or the
// persisted value and the badge would end up disagreeing.
let toggleTask = Promise.resolve();
function toggleDetection() {
  toggleTask = toggleTask.then(async () => {
    await sessionReady;
    await setDetectionEnabled(!detectionEnabled);
  }).catch(() => {});
  return toggleTask;
}
// The manifests also inject into blob:, data: and filesystem: frames (match_origin_as_fallback):
// the browser ran the script there for the origin that created the frame, so only a frame this
// extension's own pages created is refused. A data: frame has an opaque origin and names no creator.
function fallbackFrame(sender) {
  const scheme = /^(?:blob|data|filesystem):/i.exec(String(sender.url || ""))?.[0];
  if (!scheme) return false;
  const creator = typeof sender.origin === "string" ? sender.origin : String(sender.url).slice(scheme.length);
  return !`${creator}/`.startsWith(api.runtime.getURL(""));
}
function isExtensionContent(sender) {
  return sender?.id===api.runtime?.id && Number.isInteger(sender.tab?.id)
    && (!!safeUrl(sender.url) || sender.url==="about:blank" || sender.url==="about:srcdoc" || fallbackFrame(sender));
}
function validBrowserTabId(value) { return Number.isInteger(value) && value >= 0; }
function validTicket(key, value) {
  return /^[a-f0-9]{64}$/.test(key) && typeof value?.id==="string" && /^[0-9a-f-]{36}$/i.test(value.id)
    && typeof value.submitted==="boolean" && (value.tabId===undefined||validBrowserTabId(value.tabId))
    && (value.plain===undefined||/^[a-f0-9]{64}$/.test(value.plain)) && (value.at===undefined||Number.isFinite(value.at));
}
function validLaunch(key, value) {
  return typeof key==="string" && key.length>0 && key.length<=16384 && typeof value?.id==="string"
    && /^[0-9a-f-]{36}$/i.test(value.id) && value.id.length<=128 && validBrowserTabId(value.tabId)
    && typeof value.at==="number";
}

// Events are relayed through SSDownloadEvents; a missing relay module (a context
// that loaded only this file) stays silent instead of throwing into discovery.
function logEvent(name, fields) {
  try { return globalThis.SSDownloadEvents?.log?.(name, fields) || null; } catch (_) { return null; }
}
function urlHost(value) { return safeUrl(value)?.hostname || null; }
function replyCode(response) {
  const codes = globalThis.SSDownloadErrorCodes;
  const explicit = response?.snapshot?.inspect_error_code;
  if (typeof explicit === "string" && codes?.isCode?.(explicit)) return explicit;
  return codes?.splitCode?.(String(response?.message || ""))?.code || null;
}
function extensionVersion() {
  try { return String(api.runtime?.getManifest?.()?.version || "unknown"); } catch (_) { return "unknown"; }
}
// Validates an inbound relay batch exactly like this context's own events:
// every field passes through SSDownloadEvents.log, invalid entries are dropped.
// The desktop learns which page the user is on only from what the user hands over,
// so a page's event never carries a host.
function enqueueRelayEvents(events) {
  if (!Array.isArray(events)) return 0;
  let accepted = 0;
  for (const raw of events.slice(0, 50)) if (raw && typeof raw === "object" && logEvent(raw.event, { ...raw, host: null })) accepted += 1;
  return accepted;
}
function submitDetail(request) {
  const parts = [];
  const container = typeof request.container === "string" && request.container ? request.container : null;
  const kind = typeof request.kind === "string" ? request.kind : null;
  parts.push(container || kind || "media");
  const height = Number(request.exact_height || request.max_height);
  if (Number.isFinite(height) && height > 0) parts.push(`${Math.trunc(height)}p`);
  const audio = request.audio_language || request.audio_tracks?.[0]?.language;
  if (audio) parts.push(`audio=${String(audio).slice(0, 35)}`);
  const subtitle = request.subtitle_languages?.[0] || request.subtitle_tracks?.[0]?.language || request.external_subtitles?.[0]?.language;
  if (subtitle) parts.push(`subtitle=${String(subtitle).slice(0, 35)}`);
  return parts.join(" ");
}
// Bounded capability facts for a frame whose report produced no usable candidate.
function observationFacts(frame) {
  const facts = [`players=${frame.players.length}`];
  const capabilities = frame.observationCapabilities;
  if (capabilities && !frame.players.length) facts.push("closedShadow=possible");
  const blob = frame.players.filter(player => (player.urls || []).some(url => url.startsWith("blob:"))).length;
  if (blob) facts.push(`blobAmbiguous=${blob}`);
  if (!capabilities) facts.push("capabilities=none");
  else {
    if (capabilities.pageFetchConsumed !== true && capabilities.pageXhrConsumed !== true) facts.push("pageBody=none");
    if (capabilities.workerResponseBody !== true) facts.push("workerBody=none");
    if (capabilities.mseAppendBufferAncestry !== true) facts.push("mseAncestry=none");
    if (capabilities.performanceResourceUrl !== true) facts.push("performanceUrl=none");
  }
  facts.push("noCandidate");
  return facts.join(" ");
}
// A submission is recorded only after the desktop acknowledged it; the job id
// travels on when the reply carries one.
function noteNativeReply(action, response) {
  if (!action || typeof action !== "object") return;
  if (action.type === "add" && response?.ok === true) {
    const request = action.request || {};
    const job = response.result?.job_ids?.[0];
    logEvent("ext.submit", { level: "info", outcome: "ok", host: urlHost(request.page_url || request.url),
      job: typeof job === "string" ? job : null, detail: submitDetail(request) });
    return;
  }
  if ((action.type === "inspect" || action.type === "inspect_status") && response?.ok !== true) {
    logEvent("ext.inspect.fail", { level: "warn", outcome: "failed", code: replyCode(response) || "SSD-EXT-010",
      host: urlHost(action.request?.url), detail: String(response?.message || t("logInspectNoReply")) });
  }
}

async function loadStoredSettings() {
  try {
    const saved = await invoke(api.storage.local, "get", { detectionEnabled: true, takeoverRules: null });
    takeoverRules = readTakeoverRules(saved.takeoverRules?.extensions, saved.takeoverRules?.hosts);
    detectionEnabled = saved.detectionEnabled !== false;
  } catch (_) {
    detectionEnabled = false;
  }
}
// Consent given in a private window belongs to the session store alone (see `grantSessionConsent`).
const PRIVATE_COOKIE_STORE = isFirefoxRuntime ? "firefox-private" : "1";
async function dropStoredPrivateConsent() {
  const scopes = await consentScopes("local"), kept = scopes.filter(scope => scope?.storeId !== PRIVATE_COOKIE_STORE);
  if (kept.length < scopes.length) await invoke(api.storage.local, "set", { sessionScopes: kept });
}
let sessionError = null;
const sessionReady = (async () => {
  // The app's language the previous worker stored: everything below, and every worker
  // text produced before the desktop answers, speaks it.
  await SSDownloadI18n.load();
  refreshLanguageBoundState();
  await loadStoredSettings();
  await dropStoredPrivateConsent();
  const saved = await invoke(api.storage.session, "get", ["discovery", "downloadTickets", "browserLaunches", "completion"]);
  for (const [key, value] of (saved.downloadTickets || [])) if(validTicket(key,value))tickets.set(key,value);
  for (const [key, value] of (saved.browserLaunches || [])) if(validLaunch(key,value))launches.set(key,value);
  const completion = saved.completion;
  if (completion && typeof completion === "object") {
    if (Number.isInteger(completion.pending) && completion.pending >= 0) pendingCompletions = completion.pending;
    if (Number.isInteger(completion.baseline) && completion.baseline >= 0) completedBaseline = completion.baseline;
    if (Number.isFinite(completion.handoffAt)) lastHandoffAt = completion.handoffAt;
  }
  if (!saved.discovery || !detectionEnabled) return;
  for (const [tabId, entries] of saved.discovery.media) mediaByTab.set(tabId, new Map(entries.map(([,item])=>[sourceKey(item),item])));
  for (const [tabId, cue] of saved.discovery.drm || []) drmCues.set(tabId, cue);
  for (const url of saved.discovery.posted || []) postedAddresses.add(url);
  for (const [key, frame] of saved.discovery.frames || []) frames.set(key, frame);
  for (const tabId of saved.discovery.evicted || []) evictedTabs.add(tabId);
  for (const [key, children] of saved.discovery.links || []) manifestLinks.set(key, normalizeRelations(children));
  for (const [key, context] of saved.discovery.contexts || []) if (context && Date.now()-Number(context.observedAt||0)<=REQUEST_CONTEXT_MAX_AGE) requestContexts.set(key,context);
})().then(
  // A later successful load clears an earlier failure: the flag reports the
  // session's current health, not the first problem it ever hit.
  () => { sessionError = null; },
  () => { sessionError = t("sessionLoadFailed"); }
);
let sessionWrite = Promise.resolve();
function boundedEntries(entries, budget) {
  const kept=[];
  for(const entry of entries.slice().reverse()) {
    const size=JSON.stringify(entry).length*2;
    if(size>budget) continue;
    budget-=size; kept.unshift(entry);
  }
  return kept;
}
// Every observed request marks the session dirty; one trailing write follows the burst, and the
// worker's own suspension flushes it so nothing the debounce still holds is lost.
let saveTimer = null;
function saveSession() {
  if (saveTimer !== null) return;
  saveTimer = setTimeout(writeSession, SESSION_SAVE_DELAY);
}
function flushSession() {
  if (saveTimer === null) return;
  clearTimeout(saveTimer);
  writeSession();
}
function writeSession() {
    saveTimer = null;
    let remaining = 4 * 1024 * 1024;
    const media = [];
    for (const [tabId, values] of Array.from(mediaByTab).reverse()) {
      const entries = [];
      for (const [key, item] of Array.from(values).reverse()) {
        const size = 512 + key.length * 2 + JSON.stringify(item).length * 2;
        if (size > remaining) continue;
        remaining -= size;
        entries.unshift([key, item]);
      }
      if (entries.length) media.unshift([tabId, entries]);
    }
    const discovery = { media, drm: Array.from(drmCues),
      frames:boundedEntries(Array.from(frames),1024*1024), evicted: Array.from(evictedTabs),
      links:boundedEntries(Array.from(manifestLinks),1024*1024),
      posted:boundedEntries(Array.from(postedAddresses),256*1024),
      contexts:boundedEntries(Array.from(requestContexts).filter(([,context])=>Date.now()-context.observedAt<=REQUEST_CONTEXT_MAX_AGE),512*1024) };
    sessionWrite = sessionWrite
      .then(() => invoke(api.storage.session, "set", { discovery }))
      // A later successful save clears an earlier failure so a transient storage
      // error does not stay in the popup.
      .then(() => { sessionError = null; })
      .catch(() => { sessionError = t("sessionSaveFailed"); });
}

function safeUrl(value) {
  if (typeof value !== "string" || value.length > 16384) return null;
  try {
    const parsed = new URL(value);
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed : null;
  } catch (_) {
    return null;
  }
}

function contentType(headers) {
  if (!headers) return "";
  const header = headers.find((item) => item.name.toLowerCase() === "content-type");
  return header ? String(header.value || "").split(";", 1)[0].trim().toLowerCase() : "";
}

function dispositionFilename(headers) {
  if (!headers) return "";
  const header = headers.find((item) => item.name.toLowerCase() === "content-disposition");
  if (!header || !header.value) return "";
  // RFC 8187 allows an optional language tag between the two apostrophes, e.g.
  // filename*=UTF-8'tr'video%20ad%C4%B1.mp4.  Do not lose that safe filename
  // just because the server supplied a language.
  const utf8 = /filename\*\s*=\s*UTF-8'(?:[^']*)'([^;]+)/i.exec(header.value);
  const plain = /filename\s*=\s*(?:"([^"]+)"|([^;]+))/i.exec(header.value);
  const raw = utf8 ? utf8[1] : plain ? (plain[1] || plain[2]) : "";
  try { return decodeURIComponent(raw.trim()).replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_"); }
  catch (_) { return raw.trim().replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_"); }
}

function pathFilename(url) {
  try {
    const part = new URL(url).pathname.split("/").filter(Boolean).pop() || "";
    return decodeURIComponent(part).replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_");
  } catch (_) { return ""; }
}

function isHlsMime(mime) {
  return /(?:^|\/)(?:vnd\.apple\.|x-)?mpegurl\b/.test(mime);
}
function isDashMime(mime) {
  return mime.includes("application/dash+xml");
}
// Media types that contradict a manifest file extension (such as a VMAP ad XML or HTML error page at a .m3u8 URL).
function nonHlsMime(mime) {
  return /^(?:text\/(?:html|xml|css|javascript)|application\/(?:xml|xhtml\+xml|json|javascript|x-javascript)|[^/]+\+(?:xml|json))$/.test(mime);
}
function nonDashMime(mime) {
  return /^(?:text\/(?:html|css|javascript)|application\/(?:json|javascript|x-javascript)|[^/]+\+json)$/.test(mime);
}
function withoutHash(url) {
  const value = String(url || "");
  const index = value.indexOf("#");
  return index === -1 ? value : value.slice(0, index);
}

function classify(url, type) {
  const parsed = safeUrl(url);
  if (!parsed) return null;
  const path = parsed.pathname.toLowerCase();
  const mime = String(type || "").toLowerCase();
  // Some servers give the segments of a stream the media type of its manifest.
  if (technicalResource(url, mime)) return null;
  if (isHlsMime(mime) || (!nonHlsMime(mime) && /\.m3u8(?:$|[?#])/.test(url.toLowerCase()))) return { kind: "hls", label: t("kindHls") };
  if (isDashMime(mime) || (!nonDashMime(mime) && /\.mpd(?:$|[?#])/.test(url.toLowerCase()))) return { kind: "dash", label: t("kindDash") };
  if (mime.startsWith("video/") || /\.(mp4|m4v|webm|mov|mkv)(?:$|[?#])/.test(url.toLowerCase())) return { kind: "video", label: mime || t("kindVideo") };
  if (mime.startsWith("audio/") || /\.(mp3|m4a|aac|ogg|opus|flac|wav)(?:$|[?#])/.test(url.toLowerCase())) return { kind: "audio", label: mime || t("kindAudio") };
  if (/\.(zip|rar|7z|pdf|exe|msi|iso|dmg|apk|epub|docx?|xlsx?|pptx?|csv|txt)$/.test(path) || /^(application\/(pdf|zip|x-7z-compressed|x-rar-compressed|octet-stream|vnd\.openxmlformats-officedocument.*))$/.test(mime)) return {kind:"file",label:t("kindFile")};
  return null;
}

function technicalResource(url, mime = "") {
  const path = safeUrl(url)?.pathname.toLowerCase() || "";
  return /\.(png|jpe?g|gif|webp|svg|ico|avif|webmanifest|ts|m4s|cmfv|cmfa)$/.test(path)
    || /(?:^|[\/_-])(?:init|segment|frag(?:ment)?)[-_.0-9]*\.(mp4|m4v|m4a)$/.test(path)
    || /^(image\/|application\/manifest\+json|video\/mp2t|video\/iso.segment)/.test(mime);
}

// Manifest ancestry is explicit URI linkage, never a filename/size heuristic.
function normalizeRelations(values) {
  const allowed=new Set(["variant","audio","init","segment","image"]), result=[];
  for(const value of Array.isArray(values)?values:[]) {
    const relation=typeof value==="string"?{url:value,role:"variant"}:value;
    const url=safeUrl(relation?.url)?.href;
    if(url && allowed.has(relation.role) && !result.some(item=>item.url===url && item.role===relation.role)) result.push({url,role:relation.role});
    if(result.length>=200) break;
  }
  return result;
}
function hlsRelations(text, base) {
  text=text.trimStart();
  if (!text.startsWith("#EXTM3U")) return [];
  if (/^#EXT-X-IMAGES-ONLY\s*$/m.test(text)) return [{url:base,role:"image"}];
  const result = [];
  let variant = false;
  for (const line of text.split(/\r?\n/).map(s => s.trim())) {
    let role=null, uri=null;
    if (line.startsWith("#EXT-X-STREAM-INF:")) { variant = true; continue; }
    if (/^#EXT-X-MEDIA:/.test(line)) { role=/\bTYPE=AUDIO\b/i.test(line)?"audio":"variant"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":") + 1))?.[1]; }
    else if (/^#EXT-X-I-FRAME-STREAM-INF:/.test(line)) { role="variant"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":") + 1))?.[1]; }
    else if (/^#EXT-X-MAP:/.test(line)) { role="init"; uri=/(?:^|,)URI="([^"]+)"/.exec(line.slice(line.indexOf(":") + 1))?.[1]; }
    else if (variant && line && !line.startsWith("#")) { role="variant"; uri=line; variant=false; }
    else if(line && !line.startsWith("#")) { role="segment"; uri=line; }
    if(uri) { try { const value = new URL(uri, base).href; if (safeUrl(value)) result.push({url:value,role}); } catch (_) {} }
  }
  return normalizeRelations(result);
}
function sourceKey(item) { return `${item.frameId ?? -1}\n${item.kind}\n${item.url}`; }
function manifestKey(tabId, item) { return `${tabId}\n${item.frameId ?? -1}\n${item.url}`; }
function manifestRelations(tabId, item) {
  const clean = withoutHash(item.url);
  return manifestLinks.get(manifestKey(tabId, item)) || (item.url !== clean ? manifestLinks.get(manifestKey(tabId, { ...item, url: clean })) : null) || [];
}
// Everything an incognito tab shows stays out of requests of the worker's own, which come from the
// regular profile, and off the disk. A tab that is gone cannot tell and counts as one.
async function isIncognito(tabId) {
  try { return (await invoke(api.tabs, "get", tabId)).incognito === true; } catch (_) { return true; }
}
async function linkManifest(tabId, item, values) {
  const key = manifestKey(tabId, item);
  const observed = values.get(sourceKey(item))?.generation;
  const current = () => mediaByTab.get(tabId) === values && values.get(sourceKey(item))?.generation === observed;
  // Prefetch only a manifest the browser itself requested (a webRequest record or
  // a matching observed request context). A page-declared type/src pair is enough
  // to list the source, but it must not turn the service worker into a fetcher
  // for a host the page chose without any request of its own.
  const observedByBrowser = item.source === "network" || !!item.requestContext;
  if (item.kind !== "hls" || !observedByBrowser || manifestTasks.has(key) || typeof fetch !== "function") return;
  // Bounded, credential-free metadata read. Authenticated manifests are handled by the engine after site consent.
  const task = (async () => {
    // The page observer usually describes a playlist as soon as the page has read it; only one it
    // could not see is requested a second time.
    await new Promise(resolve => setTimeout(resolve, MANIFEST_READ_DELAY));
    if (manifestLinks.has(key) || !current() || await isIncognito(tabId)) return;
    // Four at a time; the next request for this one starts over.
    if (manifestActive >= 4) { manifestTasks.delete(key); return; }
    ++manifestActive;
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 5000);
    try {
      const response = await fetch(item.url, { credentials: "omit", signal: controller.signal, redirect: "error" });
      if (!response.ok || !response.body) return;
      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let text = "", size = 0;
      try {
        for (;;) {
          const {done, value} = await reader.read(); if (done) break;
          size += value.byteLength; if (size > 512 * 1024) throw new Error("manifest size limit");
          text += decoder.decode(value, {stream:true});
        }
        text += decoder.decode();
      } finally { await reader.cancel().catch(() => {}); }
      if (current()) {
        if (!manifestLinks.has(key)) manifestLinks.set(key, hlsRelations(text, item.url));
        while(manifestLinks.size>400) manifestLinks.delete(manifestLinks.keys().next().value);
        saveSession();
      }
    } catch (_) { /* Do not retry an inaccessible manifest in a loop. */ }
    finally { clearTimeout(timer); --manifestActive; }
  })();
  manifestTasks.set(key, task);
  while (manifestTasks.size > 400) manifestTasks.delete(manifestTasks.keys().next().value);
}

// The placeholders this extension shows for a video, a player or an embed that has no title,
// in every language and with or without the player's number. They name nothing.
const PLACEHOLDER_TITLE = new RegExp("^(?:" + [...new Set(Object.values(SSDownloadI18n.MESSAGES).flatMap(messages =>
  ["videoTitleFallback", "playerTitleFallback", "embedTitleFallback"].map(key => messages[key].replace("{0}", "").trim().replace(/[\\^$.*+?()[\]{}|]/g, "\\$&"))))].join("|") + ")\\s*\\d*$", "iu");
// A tab title leads with the unread count some sites keep there: "(3) Clips".
const withoutUnreadCount = text => String(text).trim().replace(/^\(\d+\)\s+/, "");

// A page-provided name is usable only when it names content: a player brand, an
// opaque player title, a bare technical suffix, a placeholder of this extension, the
// host name of the document it comes from (`host`) or the name the document declares
// for its site (`siteNames`) is not a film name and is never carried into the candidate list.
function descriptiveTitle(value, host, siteNames = []) {
  const title = String(value || "");
  const trimmed = withoutUnreadCount(title);
  if (!trimmed) return "";
  const hostLabels = host ? String(host).split(".") : [];
  if (siteNames.some(name => withoutUnreadCount(name).toLowerCase() === trimmed.toLowerCase())) return "";
  if (PLACEHOLDER_TITLE.test(trimmed)) return "";
  if (/^(?:[a-z0-9_-]*player|(?:[\p{L}\p{N}_-]+\s+)?(?:html5|video|audio|media|embed(?:ded)?|secure|online)\s+player)$/iu.test(trimmed)) return "";
  if (/^["']:\d+["'](?:\s|$)/.test(trimmed)) return "";
  if (/^(?:video|player|embed|master|index|manifest|stream|hls|dash|service|forbidden|access denied|just a moment\.\.\.)$/i.test(trimmed)) return "";
  if (hostLabels.some(part => part.toLowerCase() === trimmed.toLowerCase() || `${part.toLowerCase()} player` === trimmed.toLowerCase())) return "";
  if (/\.(?:mp4|mkv|m4v|m3u8|mpd)(?:$|\s)/i.test(trimmed)) return "";
  return title;
}

// Two independent signs, or one that leaves no doubt: a title that says nothing but "Advertisement", which ad libraries
// give an element before it has an address, or an ad server that holds the frame or delivers the file. suspectedAd() in
// content.js decides alike.
function suspectedAd(player) {
  return player.adSignals.length >= 2 || player.adSignals.includes("ad-title") || player.adSignals.includes("ad-server");
}
function videoRecords(tabId) {
  const items = [...(mediaByTab.get(tabId)?.values() || [])].filter(s => ["hls","dash","video","audio","blob","webrtc"].includes(s.kind)
    && !manifestRelations(tabId, s).some(relation => relation.role === "image"));
  const tabFrames = [...frames.values()].filter(f => f.tabId === tabId);
  const result = [];
  const used = new Set();
  const observedUrls = new Set([...(mediaByTab.get(tabId)?.values() || [])].map(item => item.url));
  const descendants = (item, seen = new Set()) => {
    const clean = withoutHash(item.url);
    if (seen.has(clean)) return seen;
    seen.add(clean);
    if (item.url !== clean) seen.add(item.url);
    for (const child of manifestRelations(tabId, item)) descendants({url:typeof child==="string"?child:child.url,frameId:item.frameId}, seen);
    return seen;
  };
  const sameDiscoveryDocument=(left,right)=>left.documentId||right.documentId?!!left.documentId&&left.documentId===right.documentId:!left.pageUrl||!right.pageUrl||left.pageUrl===right.pageUrl;
  const roots = items.filter(item => !items.some(parent => parent.frameId===item.frameId && sameDiscoveryDocument(parent,item) && withoutHash(parent.url) !== withoutHash(item.url) && descendants(parent).has(withoutHash(item.url))));
  for (const frame of tabFrames) {
    const produced = result.length;
    // The tab's title belongs to the top document, which can be another site than this frame's.
    const top = tabFrames.find(f => f.frameId === 0);
    const topHost = urlHost(top?.url) || frame.tabHost;
    const frameHost = urlHost(frame.url);
    const inFrameDocument=item=>item.frameId===frame.frameId && (item.documentId?item.documentId===frame.documentId:item.pageUrl?item.pageUrl===frame.url:item.lastSeen>=frame.since);
    const directByPlayer=new Map(frame.players.map(p=>[p,roots.filter(item=>item.downloadable && inFrameDocument(item) && [...descendants(item)].some(u=>p.urls.includes(u)))]));
    const assigned=new Set([...directByPlayer.values()].flat());
    const observed=roots.filter(item=>inFrameDocument(item) && ["hls","dash"].includes(item.kind) && item.lastSeen>=frame.since && !assigned.has(item));
    const newer=observed.filter(item=>item.lastSeen>=frame.startedOver);
    // Several playlists from before an advertisement do not tell which one is the film's.
    const manifests=newer.length?newer:frame.keptOverAdvert && observed.length>1?[]:observed;
    // Concealed media that is not playing (a seek-bar preview) is no player the user watches:
    // it neither offers a candidate nor makes the page's one blob player ambiguous.
    const shown=frame.players.filter(p=>!p.concealed || p.active);
    const eligible=shown.filter(p=>(p.active || p.played || p.visible!==false) && p.urls.some(u=>u.startsWith("blob:")) && !directByPlayer.get(p).length);
    for (const player of shown) {
      if (!player.urls.length && !player.active && !player.played) continue;
      if (player.visible === false && !player.active && !player.played) continue;
      const direct = directByPlayer.get(player);
      // General preview rule: an endless, silent player that started without the user asking is a
      // preview or an ad on any site (home-page hovers, carousels, suggestion tiles). Its page
      // address is not content, so it never becomes a candidate of its own.
      const preview = player.loop && player.muted && !player.userActivated;
      const currentMatches=direct.filter(item=>descendants(item).has(player.urls[0]));
      // What the player itself names as its source counts only as a source the browser requested for this
      // document, and lends no other player anything.
      const named=direct.length || preview || !player.source ? [] : roots.filter(item=>item.downloadable && inFrameDocument(item) && descendants(item).has(withoutHash(player.source)));
      // Inference stays inside one document/frame and only when one blob player and one root remain.
      const inferred = !direct.length && !named.length && eligible.length === 1 && eligible[0]===player && manifests.length === 1;
      let choices=named.length===1?named:inferred?manifests:currentMatches.length===1?currentMatches:direct.length===1?direct:[];
      const ambiguousChoices=choices.length?[]:((eligible.length===1 && eligible[0]===player && manifests.length>1)?manifests:direct.length>1?direct:[]);
      for (const candidate of [...choices,...ambiguousChoices]) for (const u of descendants(candidate)) used.add(`${frame.frameId}\n${u}`);
      player.urls.forEach(u => used.add(`${frame.frameId}\n${u}`));
      const ad = suspectedAd(player);
      const frameTitle=frame.pageTitle || "";
      const descriptiveFrameTitle=descriptiveTitle(frameTitle,frameHost,frame.siteNames);
      const descriptiveTabTitle=descriptiveTitle(frame.tabTitle,topHost,top?.siteNames);
      const sourcedPlayers=shown.filter(p=>p.urls.length || p.active || p.played);
      const contentPlayers=sourcedPlayers.filter(p=>!suspectedAd(p) && !(p.loop && p.muted && !p.userActivated));
      // The page's title belongs to its film, never to an advertisement.
      const onePlayer=!ad && (contentPlayers.length || sourcedPlayers.length)===1;
      const distinctPlayerTitle=player.title && !(ad && player.title===frame.shownTitle) && player.title!==frameTitle && player.title!==frame.tabTitle && !/^(?:video|player|embed|master|index|manifest|stream|hls|dash)$/i.test(player.title.trim()) && !PLACEHOLDER_TITLE.test(player.title.trim());
      const title = player.explicitTitle ? player.title : onePlayer && descriptiveFrameTitle ? frameTitle : onePlayer ? (frame.tabTitle || player.title) : distinctPlayerTitle ? player.title : t("playerTitleFallback", player.id);
      // Only a title that names content is a suggestion for the file name (see suggestedFilename).
      const titleSource=player.explicitTitle?"element":onePlayer&&descriptiveFrameTitle?"frame":onePlayer&&descriptiveTabTitle?"tab":distinctPlayerTitle&&descriptiveTitle(player.title,frameHost,frame.siteNames)?"player":"generic";
      const videoId = `${frame.frameId}:${frame.documentId}:${player.id}`;
      const base={videoId,playerId:player.id,documentId:frame.documentId,title,titleSource,filename:title,thumbnail:player.poster,
        pageUrl:frame.url,frameId:frame.frameId,tracks:player.tracks,duration:player.duration,adSignals:player.adSignals,
        suspectedAd:ad,played:player.played,active:player.active,preview};
      if(ambiguousChoices.length) {
        for(const candidate of ambiguousChoices) {
          const blocked=frame.responseStatus>=400 && !(candidate.networkStatus>=200 && candidate.networkStatus<300);
          result.push({...candidate,...base,videoId,candidateId:`${videoId}:candidate:${candidate.generation||candidate.url}`,
            downloadable:!blocked && candidate.downloadable===true,selectable:!blocked && candidate.downloadable===true,
            requiresConfirmation:true,ambiguous:true,associationUncertainty:"multiple-observed-roots",inferred:false,
            note:blocked?t("noteBlockedPlayerPage",frame.responseStatus):t("noteAmbiguousStreams")});
        }
        continue;
      }
      const chosen=choices[0] || null;
      const blockedFrame=frame.responseStatus>=400 && !(chosen?.networkStatus>=200 && chosen?.networkStatus<300);
      if(chosen && !blockedFrame) {
        const duplicate=!ad && result.find(v=>!v.ambiguous && !v.suspectedAd && v.frameId===frame.frameId && v.url===chosen.url
          && JSON.stringify(v.tracks||[])===JSON.stringify(player.tracks||[]) && v.downloadable);
        if(duplicate) { (duplicate.aliases ||= []).push(videoId); continue; }
        result.push({...chosen,...base,downloadable:true,selectable:true,requiresConfirmation:ad||preview,ambiguous:false,inferred,
          candidateId:ad?`${videoId}:candidate:${chosen.generation||chosen.url}`:undefined,
          associationUncertainty:ad?"suspected-ad":null,note:ad?t("noteSuspectedAd"):""});
      // No network media was captured for this player (MSE/blob players such as YouTube serve
      // fragments that never appear as a resource request). The page address itself stays
      // usable: the application resolves it with its media engine, exactly like the
      // "download this page" context menu entry does.
      } else if (!preview) result.push({...base,url:frame.url,kind:"page",downloadable:!blockedFrame,selectable:!blockedFrame,ambiguous:false,inferred:false,
        associationUncertainty:null,note:blockedFrame?t("noteBlockedPlayerPageUnverified",frame.responseStatus):t("notePageCandidate")});
    }
    // A document may render its player without ever creating a media element: a JS
    // player mounted into a container, an embed iframe, a player library script. The
    // content script reports those signals, so a frame that produced no record of its
    // own still keeps one page candidate - the address the application resolves with
    // its media engine. A frame with no signal stays silent: a plain article page must
    // not grow a tile.
    const signals = frame.playerSignals;
    const embeds = Array.isArray(signals?.embeds) ? signals.embeds : [];
    const signalled = embeds.length>0 || signals?.containers===true || signals?.playerScripts===true;
    const considered = shown.filter(p=>(p.urls.length || p.active || p.played) && !(p.visible === false && !p.active && !p.played));
    const previewsOnly = considered.length>0 && considered.every(p=>p.loop && p.muted && !p.userActivated);
    if (result.length === produced && signalled && !previewsOnly && !observedUrls.has(frame.url)) {
      const blocked = frame.responseStatus >= 400;
      const frameName = descriptiveTitle(frame.pageTitle, frameHost, frame.siteNames), tabName = descriptiveTitle(frame.tabTitle, topHost, top?.siteNames);
      const title = frameName || tabName || t("videoTitleFallback");
      result.push({videoId:`${frame.frameId}:${frame.documentId}:page`,playerId:null,documentId:frame.documentId,title,
        titleSource:frameName?"frame":tabName?"tab":"generic",filename:title,thumbnail:null,pageUrl:frame.url,frameId:frame.frameId,
        tracks:[],duration:null,adSignals:[],suspectedAd:false,played:false,active:false,preview:false,
        url:frame.url,kind:"page",downloadable:!blocked,selectable:!blocked,ambiguous:false,inferred:false,associationUncertainty:null,
        note:blocked?t("noteBlockedPlayerPageUnverified",frame.responseStatus):t("notePageCandidate")});
    }
    // An embed address the document loads is its own resolvable page candidate: the
    // application opens it exactly like a player page. A discovered item that already
    // covers the address is never duplicated.
    for (const embed of embeds) {
      if (observedUrls.has(embed.url)) continue;
      const host = urlHost(embed.url) || "";
      // An iframe's title is as often its player's brand as the video's name.
      const named = descriptiveTitle(embed.title, host, frame.siteNames);
      const title = (named || host || t("embedTitleFallback")).slice(0,180);
      result.push({videoId:`${frame.frameId}:${frame.documentId}:embed:${String(embed.url).slice(0,240)}`,playerId:null,documentId:frame.documentId,
        title,titleSource:named?"element":"generic",filename:named?title:"",thumbnail:null,pageUrl:frame.url,frameId:frame.frameId,
        tracks:[],duration:null,adSignals:[],suspectedAd:false,played:false,active:false,preview:false,
        url:embed.url,kind:"page",downloadable:true,selectable:true,ambiguous:false,inferred:false,associationUncertainty:null,
        note:t("noteEmbed")});
    }
  }
  for (const item of roots) {
    if (used.has(`${item.frameId}\n${item.url}`) || !item.downloadable) continue;
    if (tabFrames.some(frame=>frame.frameId===item.frameId && frame.players.length)) continue;
    // The page and the network can name one address by two media types.
    const videoId=`network:${item.frameId}:${item.url}`;
    if (result.some(listed=>listed.videoId===videoId)) continue;
    result.push({...item, videoId, selectable:true, unassociated:true});
  }
  return result;
}

// Drops what the tab's documents left behind. `shown` is the document the tab shows from now on:
// its first requests can be reported before its navigation is, and they stay.
function forgetDocuments(tabId, shown = null) {
  const own = `${tabId}\n`, stays = value => !!shown && value.documentId === shown;
  for (const map of [frames, requestContexts, pendingCapabilities]) for (const [key, value] of map) if (key.startsWith(own) && !stays(value)) map.delete(key);
  for (const keyed of [manifestLinks, manifestTasks, observationLimits]) for (const key of [...keyed.keys()]) if (key.startsWith(own)) keyed.delete(key);
  const values = mediaByTab.get(tabId);
  if (values) for (const [key, item] of values) if (!stays(item)) values.delete(key);
  if (!values?.size) mediaByTab.delete(tabId);
  evictedTabs.delete(tabId);
  drmCues.delete(tabId);
}

async function pruneFrames(tabId) {
  await sessionReady;
  if (!api.webNavigation?.getAllFrames) return;
  try {
    const live = await invoke(api.webNavigation,"getAllFrames",{tabId});
    if (!live) return;
    const current = new Map(live.map(f=>[f.frameId,f]));
    for (const [key,frame] of frames) if(frame.tabId===tabId && (!current.has(frame.frameId) || (current.get(frame.frameId).documentId && current.get(frame.frameId).documentId!==frame.documentId))) frames.delete(key);
    const values=mediaByTab.get(tabId);
    if(values) for(const [key,item] of values) if(!current.has(item.frameId) || (item.documentId && current.get(item.frameId).documentId && item.documentId!==current.get(item.frameId).documentId)) {
      values.delete(key);manifestLinks.delete(manifestKey(tabId,item));manifestTasks.delete(manifestKey(tabId,item));
    }
    saveSession();
  } catch (_) { /* Tab may be closing. */ }
}
// Discovery follows documents. Only a commit gives a frame another one: a new top document ends
// everything of the tab, a new embedded one what belonged to its frame. pushState, replaceState
// and hash links commit nothing.
api.webNavigation?.onCommitted?.addListener(async details => {
  await sessionReady;
  if (details.frameId === 0) { forgetDocuments(details.tabId, details.documentId); saveSession(); }
  await pruneFrames(details.tabId);
});
// A player in a frame can go on to the film of the page's new address while its own document stays the same.
function notePageChange(tabId) {
  for (const frame of frames.values()) if (frame.tabId === tabId && frame.frameId !== 0) frame.shownSince = Date.now();
}
// A document that changes its address may show another film from then on; the next report tells
// whether it does (see `handleContentMessage`).
const noteAddressChange = async details => {
  await sessionReady;
  const frame = frames.get(`${details.tabId}\n${details.frameId}`);
  if (!frame || frame.url === details.url) return;
  frame.movedAt ??= Date.now();
  if (details.frameId === 0) notePageChange(details.tabId);
  saveSession();
};
api.webNavigation?.onHistoryStateUpdated?.addListener(noteAddressChange);
api.webNavigation?.onReferenceFragmentUpdated?.addListener(noteAddressChange);
async function ancestorUrl(tabId, frameId) {
  if (!api.webNavigation?.getFrame) return null;
  for (let id = frameId, depth = 0; id >= 0 && depth < 8; depth++) {
    const frame = await invoke(api.webNavigation, "getFrame", { tabId, frameId: id }).catch(() => null);
    const url = safeUrl(frame?.url);
    if (url) return url;
    id = Number.isInteger(frame?.parentFrameId) ? frame.parentFrameId : -1;
  }
  return null;
}

function relatedRole(tabId,frameId,url) {
  const clean=withoutHash(url);
  for(const [key,relations] of manifestLinks) if(key.startsWith(`${tabId}\n${frameId}\n`)) {
    const relation=relations.find(item=>withoutHash(typeof item==="string"?item:item.url)===clean);
    if(relation) return typeof relation==="string"?"variant":relation.role;
  }
  return null;
}
function requestRole(details) {
  const related=relatedRole(details.tabId,details.frameId,details.url);
  if(related) return related;
  const classification=classify(details.url,"");
  if(classification?.kind==="hls" || classification?.kind==="dash") return "root";
  return technicalResource(details.url)?(/(?:^|[\/_-])init(?:[\/_-]|\.|$)/i.test(safeUrl(details.url)?.pathname||"")?"init":"segment"):"root";
}
function safeRequestHeaders(values) {
  const headers={};
  for(const header of values || []) if(header && typeof header.name==="string") {
    const name=header.name.toLowerCase();
    if (["referer","origin","accept","accept-language","user-agent"].includes(name) && typeof header.value === "string" && header.value.length <= 8192) headers[name] = header.value;
  }
  return headers;
}
function requestContextView(context) {
  return {version:1,requestId:String(context.requestId||""),url:context.url,frameId:context.frameId,
    documentId:context.documentId||null,documentUrl:context.documentUrl||null,observedAt:context.observedAt,
    role:context.role,redirects:(context.redirects||[]).slice(0,10).map(item=>({url:item.url,status:item.status})),
    headerObservation:context.headerObservation};
}
function latestRequestContext(tabId,frameId,documentId,url) {
  const frame=frames.get(`${tabId}\n${frameId}`);
  const clean=withoutHash(url);
  for(const context of [...requestContexts.values()].reverse()) {
    if(context.tabId!==tabId || context.frameId!==frameId || withoutHash(context.url)!==clean || Date.now()-context.observedAt>REQUEST_CONTEXT_MAX_AGE) continue;
    if(documentId ? context.documentId!==documentId : !frame?.url || context.documentUrl!==frame.url) continue;
    return context;
  }
  return null;
}
function rememberUnavailableContext(details) {
  const key=`${details.tabId}\n${details.requestId}`;
  let context=requestContexts.get(key);
  if(context && context.url===details.url) return context;
  context={requestId:String(details.requestId||""),url:details.url,frameId:details.frameId,tabId:details.tabId,
    documentId:details.documentId||null,documentUrl:safeUrl(details.documentUrl || details.initiator)?.href||null,
    observedAt:Date.now(),role:requestRole(details),redirects:context?.redirects||[],headerObservation:"unavailable",headers:{}};
  requestContexts.set(key,context);
  return context;
}

// The Sec-Fetch-Site header of each tab's last top-level request, by tab.
const navigationSites = new Map();
// Whether the browser itself opened an address: the user typed it, chose a bookmark or came from another
// program. Then the request names nobody who asked. Firefox does not name a page of an opaque origin
// either, and Chrome none the extension may not read, so the header decides. A request without
// encryption has no such header: Chrome's silence is enough there, Firefox's is not.
function openedByBrowser(details) {
  if (details.originUrl || details.initiator) return false;
  const seen = navigationSites.get(details.tabId);
  return seen?.site && seen.requestId === details.requestId ? seen.site === "none" : !isFirefoxRuntime;
}

if (api.webRequest.onBeforeSendHeaders) {
  const observe = (listener, types) => {
    const filter = {urls:["http://*/*","https://*/*"],types};
    try { api.webRequest.onBeforeSendHeaders.addListener(listener, filter, ["requestHeaders","extraHeaders"]); }
    catch (_) { api.webRequest.onBeforeSendHeaders.addListener(listener, filter, ["requestHeaders"]); }
  };
  const capture = async details => {
    // The stored preference decides before anything is recorded: after a worker
    // restart nothing is captured until the session has loaded, so an OFF switch
    // never leaks a request context while its value is still unknown - exactly
    // like the response path below.
    await sessionReady;
    if (!detectionEnabled || details.tabId < 0 || !safeUrl(details.url)) return;
    const key=`${details.tabId}\n${details.requestId}`;
    const previous=requestContexts.get(key);
    const context={requestId:String(details.requestId||""),url:details.url,frameId:details.frameId,tabId:details.tabId,
      type:details.type||previous?.type||null,
      documentId:details.documentId||previous?.documentId||null,parentDocumentId:details.parentDocumentId||previous?.parentDocumentId||null,
      documentUrl:safeUrl(details.documentUrl || details.initiator)?.href||previous?.documentUrl||null,
      observedAt:Date.now(),role:requestRole(details),redirects:previous?.redirects||[],headerObservation:"observed",
      headers:safeRequestHeaders(details.requestHeaders)};
    requestContexts.delete(key);requestContexts.set(key,context);
    while (requestContexts.size > 1000) requestContexts.delete(requestContexts.keys().next().value);
    saveSession();
  };
  observe(capture, ["media","xmlhttprequest","other","sub_frame"]);
  observe(details => {
    const site = (details.requestHeaders || []).find(header => header.name.toLowerCase() === "sec-fetch-site")?.value;
    navigationSites.set(details.tabId, { requestId: details.requestId, site });
  }, ["main_frame"]);
}
if(api.webRequest.onBeforeRedirect) api.webRequest.onBeforeRedirect.addListener(async details=>{
  // Resumes in call order behind the header capture of the same request, so the
  // redirect still finds the context that capture recorded.
  await sessionReady;
  const context=requestContexts.get(`${details.tabId}\n${details.requestId}`);
  if(!context || context.url!==details.url || !safeUrl(details.redirectUrl)) return;
  context.redirects=[...(context.redirects||[]),{url:details.url,status:details.statusCode}].slice(-10);
  context.url=details.redirectUrl;context.observedAt=Date.now();context.role=requestRole({...details,url:details.redirectUrl});
  saveSession();
},{urls:["http://*/*","https://*/*"],types:["media","xmlhttprequest","other","sub_frame"]});

// No Content and Reset Content: by definition the answer carries no content (after a 205 an empty body may
// follow), so it is no media source.
function hasNoContent(status) { return status === 204 || status === 205; }

// A text/plain (or extensionless) manifest is identified only after the player
// consumes its body. Join the earlier request by exact URL AND document context.
function observedSourceContext(tabId, sender, sourceUrl, pageUrl) {
  const frameId=sender.frameId || 0;
  const frame=frames.get(`${tabId}\n${frameId}`);
  const documentId=sender.documentId || frame?.documentId;
  const clean=withoutHash(sourceUrl);
  for(const context of [...requestContexts.values()].reverse()) {
    if(context.tabId!==tabId || context.frameId!==frameId || withoutHash(context.url)!==clean || hasNoContent(context.status)
      || Date.now()-context.observedAt>REQUEST_CONTEXT_MAX_AGE || context.observedAt<(frame?.since || 0)) continue;
    if(context.documentId ? context.documentId!==documentId
      : !pageUrl || context.documentUrl!==pageUrl) continue;
    return {requestHeaders:{...context.headers},requestContext:requestContextView(context),
      contextRevision:`${context.observedAt}:${context.requestId}`,contextAgeMs:Math.max(0,Date.now()-context.observedAt),
      networkStatus:context.status,observedContentType:context.contentType||""};
  }
  return {};
}

function likelyDrmUrl(url) {
  const value = url.toLowerCase();
  return /(?:^|[/?&._-])(widevine|playready|fairplay|drm|license|licence)(?:[/?&._=-]|$)/.test(value);
}

function signedResourceIdentity(value) {
  const parsed = safeUrl(value);
  if (!parsed) return value;
  // Generic token/id fields may identify different films and are deliberately preserved.
  for (const name of [...parsed.searchParams.keys()]) {
    if (/^(?:signature|expires|x-amz-(?:signature|date|expires)|x-goog-(?:signature|date|expires))$/i.test(name)) parsed.searchParams.delete(name);
  }
  return parsed.href;
}

function record(tabId, item) {
  if (!detectionEnabled || !Number.isInteger(tabId) || tabId < 0) return;
  let values = mediaByTab.get(tabId);
  if (!values) {
    values = new Map();
    mediaByTab.set(tabId, values);
  }
  const key = sourceKey(item);
  let previous = values.get(key);
  if (!previous) for (const [oldKey, old] of values) {
    const frame = frames.get(`${tabId}\n${item.frameId}`);
    if (frame?.players.length===1 && old.frameId === item.frameId && old.kind === item.kind && old.url !== item.url && signedResourceIdentity(old.url) === signedResourceIdentity(item.url)) {
      previous = old; values.delete(oldKey);
      manifestLinks.delete(manifestKey(tabId,old)); manifestTasks.delete(manifestKey(tabId,old));
      break;
    }
  }
  values.delete(key);
  values.set(key, {
    ...previous,
    ...item,
    // Not kept from the earlier find: a document that names the file as well loads it itself.
    navigation: item.navigation || null,
    unanswered: item.unanswered === true,
    source:previous?.source==="network" ? "network" : item.source,
    generation: previous?.generation || crypto.randomUUID(),
    firstSeen: previous ? previous.firstSeen : Date.now(),
    lastSeen: Date.now()
  });
  while (values.size > MAX_MEDIA_PER_TAB) values.delete(values.keys().next().value);
  mediaByTab.delete(tabId);
  mediaByTab.set(tabId, values);
  // A source without a player changes no report of the page that would refresh the menu.
  if (!previous) scheduleMenuRefresh();
  linkManifest(tabId, item, values);
  saveSession();
}

// Firefox can tell the worker of an answer after the page has named its address. What was listed by the
// address alone (`unanswered`) is judged again by the answer, which may be no media at all.
function judgeUnanswered(tabId, context) {
  const values = mediaByTab.get(tabId);
  for (const [key, item] of values || []) {
    if (!item.unanswered || item.frameId !== context.frameId || item.requestContext?.requestId !== context.requestId) continue;
    if (!hasNoContent(context.status) && classify(item.url, context.contentType)?.kind === item.kind) continue;
    values.delete(key);
    manifestLinks.delete(manifestKey(tabId, item)); manifestTasks.delete(manifestKey(tabId, item));
    scheduleMenuRefresh();
    saveSession();
  }
}

function relationRoles(tabId,item,roles=new Map(),seen=new Set()) {
  const clean=withoutHash(item.url);
  if(seen.has(clean)) return roles;
  seen.add(clean);
  for(const relation of manifestRelations(tabId,item)) {
    const url=typeof relation==="string"?relation:relation.url, role=typeof relation==="string"?"variant":relation.role;
    const childClean=withoutHash(url);
    if(!roles.has(childClean)) roles.set(childClean,role);
    relationRoles(tabId,{url,frameId:item.frameId},roles,seen);
  }
  return roles;
}
function sameDocumentContext(item,context) {
  if(item.documentId || context.documentId) return !!item.documentId && item.documentId===context.documentId;
  return !!item.pageUrl && item.pageUrl===context.documentUrl;
}
function matchesSubFrameContext(tabId,item,context) {
  if(context.type!=="sub_frame" || context.tabId!==tabId || context.url!==item.url || item.kind!=="page") return false;
  if(Number.isInteger(item.frameId) && item.frameId>0 && item.url===item.pageUrl) return context.frameId===item.frameId;
  if(String(item.videoId||"").includes(":embed:")) {
    if(item.documentId && (context.parentDocumentId===item.documentId || context.documentId===item.documentId)) return true;
    return !!item.pageUrl && context.documentUrl===item.pageUrl;
  }
  return false;
}
function publicSource(tabId,item) {
  const roles=relationRoles(tabId,item);
  const chain=[];
  const add=(context,role,headers,attached=false)=>{
    if(!context || (!attached && !sameDocumentContext(item,context)) || chain.some(value=>value.requestId===String(context.requestId||"") && value.url===context.url)) return;
    const age=Math.max(0,Date.now()-Number(context.observedAt||0));
    const fresh=age<=REQUEST_CONTEXT_MAX_AGE;
    chain.push({...requestContextView({...context,role:role||context.role,headerObservation:fresh?context.headerObservation:"unavailable"}),
      requestHeaders:fresh&&context.headerObservation==="observed"?{...(headers||context.headers||{})}:{},
      responseStatus:Number.isInteger(context.status)?context.status:null});
  };
  if(item.requestContext) add({...item.requestContext,headers:item.requestHeaders||{},status:item.networkStatus},"root",item.requestHeaders,true);
  let latestSubFrame=null;
  for(const context of requestContexts.values()) {
    if(context.type==="sub_frame") {
      if(matchesSubFrameContext(tabId,item,context) && (!latestSubFrame || Number(context.observedAt||0)>=Number(latestSubFrame.observedAt||0))) latestSubFrame=context;
      continue;
    }
    const role=withoutHash(context.url)===withoutHash(item.url)?"root":roles.get(withoutHash(context.url));
    if(role) add(context,role,context.headers);
  }
  if(latestSubFrame) add(latestSubFrame,"root",latestSubFrame.headers,true);
  chain.sort((a,b)=>Number(a.role!=="root")-Number(b.role!=="root") || a.observedAt-b.observedAt);
  while(chain.length>64 || JSON.stringify(chain).length>65536) chain.pop();
  let own=chain.find(value=>value.role==="root" && withoutHash(value.url)===withoutHash(item.url));
  if(!own) {
    const observedAt=Number(item.requestContext?.observedAt||item.lastSeen||Date.now());
    own={version:1,requestId:String(item.requestContext?.requestId||""),url:item.url,frameId:item.frameId,
      documentId:item.documentId||null,documentUrl:item.pageUrl||null,observedAt,role:"root",redirects:[],headerObservation:"unavailable",requestHeaders:{}};
    chain.unshift(own);
  }
  const contextAgeMs=Math.max(0,Date.now()-own.observedAt);
  const fresh=contextAgeMs<=REQUEST_CONTEXT_MAX_AGE && own.headerObservation==="observed";
  const requestContext={...own};delete requestContext.requestHeaders;delete requestContext.responseStatus;
  return {...item,requestHeaders:fresh?{...own.requestHeaders}:{},requestContext,requestChain:chain,
    contextRevision:item.contextRevision||`${own.observedAt}:${own.requestId}`,contextAgeMs,contextFresh:fresh,contextExpired:contextAgeMs>REQUEST_CONTEXT_MAX_AGE};
}
api.webRequest.onHeadersReceived.addListener(async (details) => {
  await sessionReady;
  if (!detectionEnabled || details.tabId < 0) return;
  if(["main_frame","sub_frame"].includes(details.type)) {
    const key=`${details.tabId}\n${details.frameId}`;
    frameResponses.set(key,{status:details.statusCode,documentId:details.documentId,url:details.url});
    while(frameResponses.size>100)frameResponses.delete(frameResponses.keys().next().value);
    if(details.method && details.method!=="GET") {
      postedAddresses.delete(details.url);postedAddresses.add(details.url);
      while(postedAddresses.size>100)postedAddresses.delete(postedAddresses.values().next().value);
      saveSession();
    }
  }
  let requestContext=requestContexts.get(`${details.tabId}\n${details.requestId}`);
  if(!requestContext && !["main_frame","sub_frame"].includes(details.type)) requestContext=rememberUnavailableContext(details);
  const mime = contentType(details.responseHeaders);
  if(requestContext && requestContext.url===details.url) { requestContext.status=details.statusCode; requestContext.contentType=[401,403].includes(details.statusCode)?"":mime; requestContext.role=relatedRole(details.tabId,details.frameId,details.url)||requestContext.role; judgeUnanswered(details.tabId,requestContext); }
  const sizeHeader=(details.responseHeaders||[]).find(header=>header.name.toLowerCase()==="content-length");
  const size=Number(sizeHeader?.value);
  if (technicalResource(details.url, mime) || ["init","segment"].includes(relatedRole(details.tabId,details.frameId,details.url))) return;
  if (details.statusCode < 200 || details.statusCode >= 300) return;
  const suggested = dispositionFilename(details.responseHeaders);
  let classification = classify(details.url, mime) || (suggested && safeUrl(details.url) ? {kind:"file",label:t("kindFile")} : null);
  if(classification?.kind==="file" && mime==="application/octet-stream" && !suggested && !/\.(?:zip|rar|7z|exe|msi|iso|dmg|apk|pdf)(?:$|[?#])/i.test(details.url)) classification=null;
  if (!classification) {
    if (likelyDrmUrl(details.url)) {
      drmCues.set(details.tabId, "license");
      saveSession();
    }
    return;
  }
  if (hasNoContent(details.statusCode)) return;
  // A navigation of the tab is no request of the document it shows. Firefox names the one that asked for
  // it only as `originUrl`; an address the browser opened itself is its own page.
  const navigation = details.type !== "main_frame" ? null : openedByBrowser(details) ? "browser" : "page";
  const page = navigation === "browser" ? details.url : details.documentUrl || (navigation && details.originUrl) || details.initiator;
  record(details.tabId, {
    url: details.url,
    navigation,
    kind: classification.kind,
    label: classification.label,
    contentType: mime,
    size:Number.isSafeInteger(size)&&size>0?size:null,
    // A technical address basename is not a name: only a page-provided name travels.
    filename: dispositionFilename(details.responseHeaders) || "",
    source: "network",
    networkStatus: details.statusCode,
    pageUrl: safeUrl(page)?.href || null,
    frameId: details.frameId,
    documentId: details.documentId,
    requestHeaders: requestContext?.headerObservation==="observed"?requestContext.headers:{},
    requestContext:requestContext?requestContextView(requestContext):null,
    contextRevision:requestContext?`${requestContext.observedAt}:${requestContext.requestId}`:null,
    downloadable: true,
    drmHint: false
  });
}, { urls: ["http://*/*", "https://*/*"], types: ["media", "xmlhttprequest", "other", "main_frame", "sub_frame"] }, ["responseHeaders"]);

api.tabs.onRemoved.addListener(async (tabId) => {
  await sessionReady;
  forgetDocuments(tabId);
  navigationSites.delete(tabId);
  for (const key of frameResponses.keys()) if (key.startsWith(`${tabId}\n`)) frameResponses.delete(key);
  saveSession();
});

// Chrome's wording when no native host is registered: the app is not installed (or not on Windows).
const APP_MISSING = /native messaging host.*not found|specified native messaging host|no such native application/i;
function nativeErrorMessage(error) {
  const message = String(error && error.message ? error.message : error);
  // Chrome words a refused extension identity "Access to the specified native messaging host is
  // forbidden.", which contains the not-found wording below: it has to be recognised first.
  if (/forbidden/i.test(message)) return t("nativeForbidden");
  if (APP_MISSING.test(message)) return t("nativeAppMissing");
  if (/SSD-BRG-005/.test(message)) return t("nativeNotRunning");
  if (/access.*denied/i.test(message)) return t("nativeAccessDenied");
  return t("nativeConnectionError", message);
}

async function sendNative(action) {
  try {
    const request = action ? { version: 2, action } : { version: 2 };
    const response = await invoke(api.runtime, "sendNativeMessage", HOST, request);
    if (!response || typeof response.ok !== "boolean") throw new Error(t("nativeInvalidReply"));
    return response;
  } catch (error) {
    throw new Error(nativeErrorMessage(error));
  }
}

// The queue is forwarded through the existing native path; a failed call is
// retried once inside events.js and then dropped without touching the caller.
// Every call starts a native host process, so a desktop the last probe could not
// reach is sent nothing.
if (globalThis.SSDownloadEvents?.connect) {
  // In Firefox the lines are technical data that the user allows or refuses when installing the
  // add-on and later in its settings. Nothing is sent before the answer is known.
  let allowed = true, answer = null;
  if (isFirefoxRuntime) {
    let changed = false;
    const names = value => value?.data_collection?.includes("technicalAndInteraction") === true;
    const follow = value => { allowed = value; globalThis.SSDownloadEvents.allow(value); };
    const change = value => { changed = true; follow(value); };
    api.permissions.onAdded?.addListener(added => { if (names(added)) change(true); });
    api.permissions.onRemoved?.addListener(removed => { if (names(removed)) change(false); });
    // The answer can be older than a change that is reported before it.
    const settle = value => { if (!changed) follow(value); };
    answer = invoke(api.permissions, "getAll").then(all => settle(names(all)), () => settle(false));
  }
  globalThis.SSDownloadEvents.connect(async events => {
    await answer;
    return !allowed || capabilityState.status === "error" ? null : sendNative({ type: "log", request: { events } });
  });
}

// The markup the content script hands over is bounded in bytes before it leaves the worker:
// a Turkish page's two-byte letters count as what they are on the wire, and an oversized
// capture is cut between two characters, never inside one, with the marker stating the cut.
function boundedPageHtml(value) {
  if (typeof value !== "string" || !value) return null;
  const budget = PAGE_HTML_LIMIT - PAGE_HTML_TRUNCATION.length;
  let bytes = 0;
  for (let index = 0; index < value.length;) {
    const start = index;
    const code = value.charCodeAt(index);
    let width = code < 0x80 ? 1 : code < 0x800 ? 2 : 3;
    index += 1;
    if (code >= 0xd800 && code <= 0xdbff && index < value.length) {
      const low = value.charCodeAt(index);
      if (low >= 0xdc00 && low <= 0xdfff) { width = 4; index += 1; }
    }
    bytes += width;
    if (bytes > budget) return `${value.slice(0, start)}${PAGE_HTML_TRUNCATION}`;
  }
  return value;
}
// The report's page markup is captured by the content script in the frame the handoff names,
// at the moment of the handoff. A frame with no content script left (a worker restart, an
// about:blank document, a document that answered with an error) answers with nothing and the
// request goes without the field, never with an empty page.
async function pageHtmlFor(tabId, frameId) {
  if (!api.tabs?.sendMessage || !Number.isInteger(tabId)) return null;
  try {
    const reply = await invoke(api.tabs, "sendMessage", tabId,
      { channel: "ssdownload-background", command: "page-html" }, { frameId: Number.isInteger(frameId) ? frameId : 0 });
    return boundedPageHtml(reply?.html);
  } catch (_) { return null; }
}
// The protocol and capability version the app has to report. Changing them blocks the release
// until both sides accept the previous values as well (CONTRIBUTING.md, "App and extension compatibility").
function validateCapabilities(response) {
  const value=response?.result?.capabilities, modes=value?.usage_modes;
  if(!response || response.ok!==true || value?.protocol!==2 || value?.capability_version!==3
    || !modes || typeof modes.video!=="boolean" || typeof modes.file!=="boolean" || typeof modes.audio!=="boolean") {
    // An app with a later protocol or capability set than this extension knows makes the
    // extension the side to update; anything else asks for the app's update.
    const laterApp=value?.protocol>2 || (value?.protocol===2 && value?.capability_version>3);
    const error=new Error(laterApp?t("capabilityExtensionOutdated"):t("capabilityProtocolMismatch"));
    error.code=CAPABILITY_MISMATCH;
    throw error;
  }
  // Authorized source refreshes are the only jobs the browser transfer may start;
  // the desktop lists them here and re-checks the identity on every start.
  const sourceRefreshJobs = (Array.isArray(value.source_refresh_jobs)?value.source_refresh_jobs:[])
    .filter(job=>job && typeof job.id==="string" && job.id)
    .map(job=>({id:job.id.slice(0,128),title:String(job.title||"").slice(0,180),pageUrl:safeUrl(job.page_url||"")?.href||null}))
    .slice(0,32);
  return {status:"ready",protocol:2,capabilityVersion:3,siteEntries:value.site_entries===true,browserTakeover:value.browser_takeover===true,addStatus:value.add_status===true,pageLinks:value.page_links===true,crossSitePartitions:value.cross_site_partitions===true,
    usageModes:{video:modes.video,file:modes.file,audio:modes.audio},
    sourceRefreshJobs,onboardingVersion:Number(value.onboarding_version)||0,settingsRevision:Number(value.settings_revision)||0,
    completedJobs:Number.isInteger(value.completed_jobs)?value.completed_jobs:null,checkedAt:Date.now(),error:null};
}
// The texts that were computed once and are kept (not rebuilt on every use) are the only
// ones a language change has to refresh by hand.
function refreshLanguageBoundState() {
  if (capabilityState.status === "unknown") capabilityState.error = t("capabilitiesNotVerified");
}
// The desktop's language is the extension's: the capabilities reply carries it, the store
// keeps it for the popup and the page tiles (which follow storage.onChanged), and the
// worker's own surfaces - badge title and context menus - are redrawn here. An app that
// predates the field keeps the last known language.
function languageChanged() {
  refreshLanguageBoundState();
  applyActionState();
  createMenus().catch(() => {});
}
function adoptAppLanguage(value) {
  if (!SSDownloadI18n.LANGUAGES.includes(value)) return;
  const before = SSDownloadI18n.language();
  if (!SSDownloadI18n.setLanguage(value)) return;
  invoke(api.storage.local, "set", { [SSDownloadI18n.STORAGE_KEY]: value }).catch(() => {});
  if (SSDownloadI18n.language() !== before) languageChanged();
}
function readTakeoverRules(extensions, hosts) {
  const texts = value => value.filter(entry => typeof entry === "string").slice(0, 256);
  return { extensions: Array.isArray(extensions) ? texts(extensions) : null, hosts: Array.isArray(hosts) ? texts(hosts) : [] };
}
function adoptTakeoverRules(value) {
  const rules = readTakeoverRules(value.takeover_extensions, value.takeover_excluded_hosts);
  if (JSON.stringify(rules) === JSON.stringify(takeoverRules)) return;
  takeoverRules = rules;
  invoke(api.storage.local, "set", { takeoverRules }).catch(() => {});
}
async function broadcastCapabilities() {
  if(!api.tabs?.query || !api.tabs?.sendMessage) return;
  try {
    const tabs=await invoke(api.tabs,"query",{}), hiddenPrivately=await hiddenHosts("session");
    for(const tab of tabs||[]) if(Number.isInteger(tab.id)) invoke(api.tabs,"sendMessage",tab.id,{channel:"ssdownload-background",command:"usage-modes",
      status:capabilityState.status,usageModes:capabilityState.usageModes,siteEntries:capabilityState.siteEntries===true,tabHost:urlHost(tab.url),
      hiddenInPrivate:tab.incognito===true&&hiddenPrivately.includes(urlHost(tab.url)),error:capabilityState.error}).catch(()=>{});
  } catch (_) {}
}
async function refreshCapabilities() {
  // A failure is re-probed within seconds: a desktop the user has just started must not stay
  // invisible for a minute because the last probe found it closed.
  if(Date.now()-capabilityState.checkedAt<(capabilityState.status==="ready"?CAPABILITY_CACHE_AGE:CAPABILITY_ERROR_AGE)) return capabilityState;
  if(capabilityTask) return capabilityTask;
  capabilityTask=(async()=>{
    // The completion counters are restored with the session; counting before that would
    // re-baseline a restarted worker at the current total and lose what finished meanwhile.
    await sessionReady;
    try {
      const response=await invoke(api.runtime,"sendNativeMessage",HOST,{version:2,action:{type:"capabilities"}});
      // The probe never starts the desktop: a closed one answers with a coded refusal that
      // names the real problem instead of reading as a protocol mismatch.
      if(response && response.ok===false) throw new Error(String(response.message||""));
      capabilityState=validateCapabilities(response);
      adoptAppLanguage(response.result.capabilities.language);
      adoptTakeoverRules(response.result.capabilities);
      if (capabilityState.completedJobs !== null) noteCompletedJobs(capabilityState.completedJobs);
    } catch(error) {
      const raw=String(error?.message||error);
      capabilityState={status:"error",usageModes:null,sourceRefreshJobs:[],checkedAt:Date.now(),
        error:error?.code===CAPABILITY_MISMATCH?raw:nativeErrorMessage(error),
        appMissing:APP_MISSING.test(raw)&&!/forbidden/i.test(raw)};
    }
    // A tab switch or a debounced discovery refresh re-reads facts the tabs
    // already hold; only a signature they have never seen reaches the broadcast.
    const signature=JSON.stringify([capabilityState.status,capabilityState.protocol,capabilityState.capabilityVersion,
      capabilityState.usageModes,capabilityState.siteEntries,capabilityState.sourceRefreshJobs,
      capabilityState.onboardingVersion,capabilityState.settingsRevision,capabilityState.error]);
    if(signature!==capabilitySignature) {
      capabilitySignature=signature;
      await broadcastCapabilities();
    }
    return capabilityState;
  })().finally(()=>{capabilityTask=null;});
  return capabilityTask;
}
function modeAllows(kind) {
  const modes=capabilityState.status==="ready"?capabilityState.usageModes:null;
  if(kind==="media") return !!modes&&(modes.video||modes.audio);
  if(kind==="inspect"||kind==="relay") return !!modes&&(modes.video||modes.audio||modes.file);
  return !!modes?.[kind];
}

// --------------------------------------------------------------- native picker
// The desktop application owns the download UI (name, quality, FPS, duration and
// advanced tracks). The browser only hands over the observed candidate together
// with the document/frame context and the request context it was captured with.
function baseFilename(item) {
  const raw = item.filename || pathFilename(item.url) || "";
  const base = String(raw).replace(/\.(?:mp4|mkv|webm|m3u8|mpd|m4a|mp3)$/i, "")
    .replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_").slice(0, 150);
  return base || null;
}
// A plain file keeps its extension, and a name nobody supplied stays null: the desktop takes a
// file job's suggested name verbatim and only resolves the server's own name (Content-Disposition)
// when none is suggested, so an address basename or a stripped container suffix would hide it.
function fileName(raw) {
  const name = String(raw || "").replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_").slice(0, 1024);
  return name || null;
}
// The desktop fills the picker's name from the analysed title, and the user's edit in
// the picker always wins at confirm time. The browser therefore suggests a name only
// when the page itself named the content - a descriptive observed title or a
// page-provided file name - and never a technical address basename such as "watch"
// or "videoplayback", a placeholder such as "Video 1" or a title that only names the site.
function suggestedFilename(item) {
  if (item.titleSource) {
    const title = String(item.title || "").trim();
    return title && item.titleSource !== "generic" ? baseFilename({ url: "", filename: title }) : null;
  }
  return baseFilename({ url: "", filename: item.filename || "" });
}
// The exact observed URL is part of the identity: a renewed signed address must
// not silently reuse the launch the desktop still considers active.
function launchKey(tabId, item, frameId) {
  return [tabId, frameId ?? 0, item.documentId || "", item.playerId || "", item.url || ""].join("\n");
}
function launchIdFor(tabId, item, frameId) {
  const key = launchKey(tabId, item, frameId);
  let entry = launches.get(key);
  if (!entry) {
    entry = { id: crypto.randomUUID(), tabId, url: String(item.url || "").slice(0, 16384), at: Date.now() };
    launches.set(key, entry);
    while (launches.size > 200) launches.delete(launches.keys().next().value);
    invoke(api.storage.session, "set", { browserLaunches: Array.from(launches) }).catch(() => {});
  }
  return entry.id;
}

function siteOf(value) {
  const target = safeUrl(value);
  return target ? target.origin : null;
}
function cookieMatchesTarget(cookie, target) {
  const request = new URL(target), domain = String(cookie?.domain || "").replace(/^\./, "").toLowerCase();
  const host = request.hostname.toLowerCase(), path = String(cookie?.path || "/");
  if (!domain || (cookie?.hostOnly ? host !== domain : host !== domain && !host.endsWith(`.${domain}`))) return false;
  if (!path.startsWith("/") || !(request.pathname === path || request.pathname.startsWith(path) && (path.endsWith("/") || request.pathname[path.length] === "/"))) return false;
  return !cookie?.secure || request.protocol === "https:";
}
function samePartition(left, right) {
  return Boolean(left) && Boolean(right) && left.topLevelSite === right.topLevelSite && Boolean(left.hasCrossSiteAncestor) === Boolean(right.hasCrossSiteAncestor);
}
function partitionSite(partition) {
  const value = partition?.topLevelSite;
  if (typeof value !== "string") return null;
  try {
    const parsed = new URL(value);
    return /^https?:$/.test(parsed.protocol) && !parsed.username && !parsed.password && parsed.pathname === "/" && !parsed.search && !parsed.hash ? parsed.origin : null;
  } catch (_) { return null; }
}
// The partition and the consent are judged for the document the item came from, so the frame
// must still hold it: a frame that moved on would answer for another document.
async function frameStillShows(tabId, frameId, item) {
  if (typeof api.webNavigation?.getFrame !== "function") throw new Error(t("partitionedScopeUnverifiable"));
  // Chrome answers null for a frame that is gone, Firefox throws.
  const frame = await invoke(api.webNavigation, "getFrame", { tabId, frameId }).catch(() => null);
  if (!frame) return false;
  if (item.documentId && frame.documentId) return frame.documentId === item.documentId;
  // Without a document ID the frame must show the page's origin or, for a navigation that put
  // the source itself in the frame (its page is then the initiator), the source's.
  const shown = safeUrl(frame.url)?.origin;
  return !safeUrl(item.pageUrl) || (!!shown && [item.pageUrl, item.url].some(value => safeUrl(value)?.origin === shown));
}
// Whether an address is on a site: on its host or below it, with the same scheme.
function inSite(url, site) {
  const target = safeUrl(url), top = safeUrl(site);
  return Boolean(target && top) && target.protocol === top.protocol && sameOrParentHost(target.hostname, top.hostname);
}
// What a page's own requests (not navigations) carry to another site. Firefox sends a cookie
// without a SameSite attribute there, Chrome does not.
function sentCrossSite(cookie) {
  return cookie.sameSite === "no_restriction" || (isFirefoxRuntime && cookie.sameSite !== "lax" && cookie.sameSite !== "strict");
}
// Firefox exposes no URL's site, but its cookies.getAll refuses a partition key without a
// cross-site ancestor for a URL cross-site to topLevelSite, judged by its own public suffix list.
// Any other failure is an error, never a silently dropped cookie.
async function firefoxSameSite(url, topLevelSite, storeId) {
  const target = safeUrl(url), top = safeUrl(topLevelSite);
  if (!target || !top || target.protocol !== top.protocol) return false;
  try {
    await invoke(api.cookies, "getAll", { url: target.href, storeId, partitionKey: { topLevelSite: top.origin, hasCrossSiteAncestor: false } });
    return true;
  } catch (error) {
    if (/partitionKey/.test(String(error?.message || ""))) return false;
    throw error;
  }
}
// A blob: document has the origin of the document that made it; about:blank and about:srcdoc
// documents belong to their parent's.
function frameAddress(url) {
  if (/^blob:/i.test(String(url))) { try { return new URL(url).origin; } catch (_) { return null; } }
  return /^about:(blank|srcdoc)([?#]|$)/i.test(String(url)) ? "inherit" : url;
}
// The http(s) address a document stands for, also that of a blob: page.
function pageAddress(url) { return safeUrl(frameAddress(url))?.href || null; }
// The address of the document in the frame that was clicked, null when the frame is gone.
async function clickedPage(tabId, frameId, frameUrl) {
  return pageAddress(frameUrl) || (await ancestorUrl(tabId, frameId))?.href || null;
}
// Firefox has no cookies.getPartitionKey. A frame whose ancestors are all same-site with the
// top document has no cross-site ancestor. A frame below a document of no known site, or below
// none of the tab's, may have one: it counts as one, and its partition stays unknown.
async function firefoxFramePartition(tabId, frameId, storeId) {
  if (typeof api.webNavigation?.getAllFrames !== "function") throw new Error(t("partitionedScopeUnverifiable"));
  const frames = new Map((await invoke(api.webNavigation, "getAllFrames", { tabId }) || []).map(frame => [frame.frameId, frame]));
  const top = safeUrl(frames.get(0)?.url)?.origin;
  let frame = frames.get(frameId), steps = 0, crossSite = false, known = true;
  while (top && frame && frame.frameId !== 0 && steps++ < frames.size) {
    const address = frameAddress(frame.url);
    if (address !== "inherit") {
      known &&= Boolean(safeUrl(address));
      crossSite ||= !await firefoxSameSite(address, top, storeId);
    }
    frame = frames.get(frame.parentFrameId);
  }
  known &&= frame?.frameId === 0;
  return { topLevelSite: top || null, hasCrossSiteAncestor: crossSite || !known, known };
}
function sameOrParentHost(host, parent) {
  return host === parent || host.endsWith(`.${parent}`);
}
// Firefox's cookies.getAll matches a topLevelSite given as an origin to that origin's site,
// which it does not otherwise expose: a returned key is in the frame's partition when its site
// is the top host or a parent of it. Firefox sets hasCrossSiteAncestor on every partitioned
// cookie of a host cross-site to that site, which a first-party frame still sends; on a
// same-site host it marks a cookie of a cross-site embed, which only such a frame sends.
function inFirefoxPartition(cookie, partition) {
  const key = cookie.partitionKey, site = safeUrl(partitionSite(key)), top = safeUrl(partition?.topLevelSite);
  if (!site || !top || site.protocol !== top.protocol || !sameOrParentHost(top.hostname, site.hostname)) return false;
  if (partition.hasCrossSiteAncestor) return Boolean(key.hasCrossSiteAncestor);
  return !key.hasCrossSiteAncestor || !sameOrParentHost(String(cookie.domain || "").replace(/^\./, "").toLowerCase(), site.hostname);
}
function hasSessionConsent(scopes, site, storeId) {
  return scopes.some(scope => scope?.site === site && scope?.storeId === storeId);
}
async function currentCookieStore(tabId) {
  const tab = await invoke(api.tabs, "get", tabId);
  if (typeof tab?.cookieStoreId === "string" && tab.cookieStoreId) return tab.cookieStoreId;
  if (typeof api.cookies?.getAllCookieStores !== "function") throw new Error(t("cookieStoreUnverifiable"));
  const matches = (await invoke(api.cookies, "getAllCookieStores")).filter(store => typeof store?.id === "string" && store.id && Array.isArray(store.tabIds) && store.tabIds.includes(tabId));
  if (matches.length !== 1) throw new Error(t("cookieStoreAmbiguous"));
  return matches[0].id;
}
function cookieTargets(item) {
  const targets = [], seen = new Set(), add = value => { const target = safeUrl(value)?.href; if (target && !seen.has(target)) { seen.add(target); targets.push(target); } };
  add(item.url);
  for (const context of [item.requestContext, ...(item.requestChain || [])]) {
    add(context?.url);
    for (const redirect of context?.redirects || []) add(redirect?.url);
  }
  if (targets.length > 64) throw new Error(t("cookieTargetLimit"));
  return targets;
}
// Cookie consent is granted only through the explicit context-menu gesture and is
// scoped to one site origin and one cookie store. Nothing is read by default.
// The consent of an incognito tab is kept in the session store: it ends with the
// browser session and never reaches the disk.
async function consentScopes(area) {
  const { sessionScopes } = await invoke(api.storage[area], "get", ["sessionScopes"]);
  return Array.isArray(sessionScopes) ? sessionScopes : [];
}
// `framePage` is the promise of `clickedPage` when the site is that of the clicked frame.
async function grantSessionConsent(tabId, pageUrl, framePage = null) {
  if (!framePage && !siteOf(pageUrl)) throw new Error(t("sessionGrantNeedsPage"));
  // Firefox takes this for the user's request only before the click's handler has waited for anything.
  const granted = await invoke(api.permissions, "request", { permissions: ["cookies"] });
  if (!granted?.granted && granted !== true) throw new Error(t("cookiePermissionDenied"));
  const site = siteOf(framePage ? await framePage : pageUrl);
  if (!site) throw new Error(t("sessionGrantNeedsPage"));
  const storeId = await currentCookieStore(tabId);
  const area = await isIncognito(tabId) ? "session" : "local";
  const others = (await consentScopes(area)).filter(scope => !(scope?.site === site && scope?.storeId === storeId));
  await invoke(api.storage[area], "set", { sessionScopes: [...others, { site, storeId, grantedAt: Date.now() }].slice(-64) });
  logEvent("ext.session.consent", { level: "info", outcome: "ok", detail: "granted" });
  return { site, storeId };
}
async function forgetConsent(site) {
  for (const area of ["local", "session"]) {
    await invoke(api.storage[area], "set", { sessionScopes: (await consentScopes(area)).filter(scope => scope?.site !== site) });
  }
}
async function revokeSessionConsent(tabId, pageUrl, framePage = null) {
  const page = framePage ? await framePage : null;
  const sites = [framePage ? siteOf(page) : siteOf(pageUrl) || siteOf((await invoke(api.tabs, "get", tabId))?.url)];
  if (!sites[0]) throw new Error(t("sessionRevokeNeedsPage"));
  await forgetConsent(sites[0]);
  // The consent of the tab's page can cover the links of the frame too.
  const covering = framePage ? siteOf(await linkConsentPage(tabId, pageUrl, page)) : sites[0];
  if (covering !== sites[0]) {
    await forgetConsent(covering);
    sites.push(covering);
  }
  logEvent("ext.session.consent", { level: "info", outcome: "ok", detail: "revoked" });
  return { site: sites.join(", ") };
}
// The consent scopes when the user recorded session consent for `site`, otherwise null; what
// was allowed in an incognito tab counts only for such a tab (`tabId`).
// The cookies permission is checked first and then the site's scope; no cookie store is
// resolved here, so a site without consent never touches the cookie API. A failing
// permission query is an error and never "not granted": that would silently drop the
// consent the user recorded. A genuine false still means no permission and ships no cookies.
async function recordedConsent(site, tabId) {
  let granted;
  try {
    granted = await invoke(api.permissions, "contains", { permissions: ["cookies"] });
  } catch (_) {
    const error = new Error(t("sessionPermissionQueryFailed"));
    error.code = "SSD-EXT-001";
    throw error;
  }
  if (!granted) return null;
  const scopes = await consentScopes("local");
  if (tabId !== undefined && await isIncognito(tabId)) scopes.push(...await consentScopes("session"));
  return scopes.some(scope => scope?.site === site) ? scopes : null;
}
// The page whose consent decides about a link clicked in a frame: the frame's own. For a frame on the
// site of the tab's page, also on another host of it, the consent of that page is enough.
async function linkConsentPage(tabId, pageUrl, framePage) {
  const page = siteOf(pageUrl);
  if (!page || page === siteOf(framePage) || !await recordedConsent(page, tabId)) return framePage;
  if (isFirefoxRuntime) return await firefoxSameSite(framePage, page, await currentCookieStore(tabId)) ? pageUrl : framePage;
  // `sessionMetadata` refuses a browser that names no partition.
  if (typeof api.cookies?.getPartitionKey !== "function") return pageUrl;
  const answer = await invoke(api.cookies, "getPartitionKey", { tabId, frameId: 0 });
  return inSite(framePage, partitionSite(answer?.partitionKey)) ? pageUrl : framePage;
}
function cookieKey(cookie) { return JSON.stringify([cookie.name, cookie.domain, cookie.path, cookie.partition_key]); }
function scopedCookie(cookie, storeId, partitionKey) {
  return { name: cookie.name, value: cookie.value, domain: cookie.domain, path: cookie.path || "/", secure: Boolean(cookie.secure),
    http_only: Boolean(cookie.httpOnly), host_only: Boolean(cookie.hostOnly), expires: cookie.expirationDate || null,
    store_id: storeId, partition_key: partitionKey };
}
// Headers and (only with recorded consent) scoped cookies for one candidate. The
// permission and the site scope are checked before any cookie store is resolved, so
// a site without consent never touches the cookie API; once a scope exists, a store
// or partition that cannot be verified is an explicit error, never a silent empty
// export for a site the user granted.
// Only cookies the browser would send with the request itself are exported. A document's own
// request to its site carries all of them, one to another site only those `sentCrossSite`. A
// clicked link (`openedBy`, the document that holds it) and a `navigation` of the tab carry all but
// the SameSite=Strict ones when another site's page started them, and to another site none of this
// page's partition. An address the browser opened itself carries all of its site, in that site's
// own partition, whatever the tab shows.
async function sessionMetadata(tabId, item) {
  const observed = item.requestHeaders || {};
  const headers = {};
  for (const name of ["origin", "accept", "accept-language", "user-agent"]) if (observed[name]) headers[name] = observed[name];
  // Only the observed Referer travels; a request that was not observed, or too long ago for its
  // headers to be kept (see `publicSource`), is never given one.
  const referer = observed.referer || null;
  // The page's consent decides, which in an embedded player is not the tab's. A source without a page
  // was asked for by a document without a site, and no consent covers it. A link has its page from
  // `linkConsentPage`; its cookies are those of a navigation of the tab, whichever frame holds it.
  const site = siteOf("openedBy" in item ? item.consentPage : item.pageUrl);
  const scopes = site ? await recordedConsent(site, tabId) : null;
  if (!scopes) return { headers, referer };
  const storeId = await currentCookieStore(tabId);
  if (!hasSessionConsent(scopes, site, storeId)) {
    const error = new Error(t("sessionPermissionWrongStore"));
    error.code = "SSD-EXT-001";
    throw error;
  }
  const frameId = Number.isInteger(item.frameId) ? item.frameId : 0;
  // A navigation of the tab is of no document, and the tab's next one ends its record.
  if (!item.navigation && !await frameStillShows(tabId, frameId, item)) {
    const error = new Error(t("requestContextExpired"));
    error.code = "SSD-EXT-005";
    throw error;
  }
  const link = "openedBy" in item || Boolean(item.navigation), frame = frames.get(`${tabId}\n${frameId}`);
  // Every site is another one to a document with an opaque origin, also that of the page around
  // it. Its own address (that page's for about:srcdoc) is no request it made.
  if (!link && frame?.opaque && item.url !== frame.url) return { headers, referer };
  let partition, query, inPartition, sameSite;
  if (item.navigation === "browser") {
    // Both browsers take an address of a site for the site, and answer with the site's name.
    partition = query = { topLevelSite: site, hasCrossSiteAncestor: false };
    inPartition = cookie => inFirefoxPartition(cookie, partition);
    sameSite = async url => siteOf(url) === site;
  } else if (typeof api.cookies?.getPartitionKey === "function") {
    const partitionResult = await invoke(api.cookies, "getPartitionKey", { tabId, frameId });
    partition = query = partitionResult?.partitionKey || partitionResult;
    inPartition = cookie => samePartition(cookie.partitionKey, partition);
    sameSite = async url => inSite(url, partition.topLevelSite);
  } else if (isFirefoxRuntime) {
    partition = await firefoxFramePartition(tabId, frameId, storeId);
    // Firefox rejects hasCrossSiteAncestor:false for a URL cross-site to topLevelSite.
    query = { topLevelSite: partition.topLevelSite, ...(partition.hasCrossSiteAncestor ? { hasCrossSiteAncestor: true } : {}) };
    inPartition = cookie => inFirefoxPartition(cookie, partition);
    sameSite = url => firefoxSameSite(url, partition.topLevelSite, storeId);
  } else {
    throw new Error(t("partitionedScopeUnverifiable"));
  }
  if (!partitionSite(partition)) throw new Error(t("partitionScopeUntransferable"));
  // Every request of a frame with a cross-site ancestor is one to another site, also to its own
  // host or the tab's. Its partition is not the top document's own, which an app has to be told
  // (`partition_cross_site`): one that does not know the field refuses such a cookie.
  const embedded = Boolean(partition.hasCrossSiteAncestor);
  const readsPartition = !embedded || (!link && partition.known !== false && capabilityState.crossSitePartitions === true);
  const fromSite = await sameSite("openedBy" in item ? item.openedBy : item.pageUrl);
  const cookies = new Map();
  for (const target of cookieTargets(item)) {
    const own = !embedded && await sameSite(target);
    const sent = cookie => own && fromSite || (own || link ? cookie.sameSite !== "strict" : sentCrossSite(cookie));
    // Total Cookie Protection keeps a host's unpartitioned cookies out of requests a page of
    // another site makes; such a target gets only the partition's cookies.
    const ordinary = own || link || !isFirefoxRuntime ? await invoke(api.cookies, "getAll", { url: target, storeId }) : [];
    const partitioned = readsPartition && (own || !link) ? await invoke(api.cookies, "getAll", { url: target, storeId, partitionKey: query }) : [];
    // Only the partitioned query's partitioned cookies count, so whether an unpartitioned cookie
    // travels is decided by the ordinary query alone.
    for (const cookie of [...ordinary, ...partitioned.filter(cookie => cookie?.partitionKey)]) {
      if (cookie?.storeId !== storeId || !cookieMatchesTarget(cookie, target)) continue;
      if (cookie.partitionKey && !inPartition(cookie) || !sent(cookie)) continue;
      const value = scopedCookie(cookie, storeId, cookie.partitionKey ? partitionSite(cookie.partitionKey) : null);
      if (cookie.partitionKey) {
        // The app holds one value of a cookie. The browser sends its own site the ordinary one in any
        // case, another site the partitioned one: it can be set to block the other's ordinary cookies.
        const ordinaryKey = cookieKey({ ...value, partition_key: null });
        if (own && cookies.has(ordinaryKey)) continue;
        cookies.delete(ordinaryKey);
        if (embedded) value.partition_cross_site = true;
      }
      cookies.set(cookieKey(value), value);
      if (cookies.size > 500) throw new Error(t("cookieLimit"));
    }
  }
  return { headers, referer, session_cookies: [...cookies.values()] };
}
// The tab's own address for a source in a frame of it, otherwise null. A frame's address can be a
// player page the desktop's media tool has no use for while the page that embeds it names the
// video; the desktop turns to this page only when the tool cannot use the frame's address. That
// page names this video only when the frame is the one frame of the tab that holds a player, an
// embed or a player signal: with another one, the desktop could take that one for the video the
// user acted on. The embed a document lists for this very frame is the frame itself and does not
// count, and neither does the signal of a document that lists it or of the top document. Suspected
// advertisements, previews and players that cannot be downloaded name no video the user acted on.
async function topPageUrl(tabId, item) {
  const isEmbed = record => String(record.videoId).includes(":embed:");
  const embed = isEmbed(item);
  if (!Number.isInteger(item.frameId) || (item.frameId === 0 && !embed)) return null;
  const targetHref = safeUrl(embed ? item.url : item.pageUrl)?.href;
  const records = videoRecords(tabId);
  const listsFrame = record => isEmbed(record) && targetHref && safeUrl(record.url)?.href === targetHref;
  const targetFrame = record => embed && record.frameId !== 0 && targetHref && safeUrl(record.pageUrl)?.href === targetHref;
  const listing = new Set(records.filter(listsFrame).map(record => record.frameId));
  const elsewhere = records.some(record => (embed ? record.videoId !== item.videoId && !targetFrame(record) : record.frameId !== item.frameId && !listsFrame(record))
    && record.suspectedAd !== true && record.preview !== true && record.downloadable === true
    && (record.playerId != null || record.unassociated || isEmbed(record) || (record.frameId !== 0 && !listing.has(record.frameId))));
  // An embed that is hidden now, as in a closed tab of the page, is no source to offer, but the
  // page's video could be that one.
  const hiddenElsewhere = [...frames.values()].some(frame => frame.tabId === tabId
    && frame.hiddenEmbeds?.some(url => url !== targetHref));
  if (elsewhere || hiddenElsewhere) return null;
  try {
    const top = safeUrl((await invoke(api.tabs, "get", tabId))?.url)?.href || null;
    const ownHref = safeUrl(embed ? item.url : item.pageUrl)?.href;
    return top && top !== ownHref ? top : null;
  } catch (_) { return null; }
}
async function mediaRequest(tabId, item, session, kind, pageHtml) {
  const request = { url: item.url, kind, headers: session.headers, referer: session.referer,
    filename: suggestedFilename(item), container: null, playlist: false, page_url: item.pageUrl || null };
  const top = await topPageUrl(tabId, item);
  if (top) request.top_page_url = top;
  // The picker's error report carries the acted-on document's own markup when the page
  // could produce it; a page that answered nothing leaves the field out entirely.
  if (pageHtml) request.page_html = pageHtml;
  const jar = new Map((session.session_cookies || []).map(cookie => [cookieKey(cookie), cookie]));
  const identity = item.candidateId || item.videoId;
  if (identity) request.source_identity = { video_id: identity, frame_id: item.frameId || 0, document_id: item.documentId || null, page_url: item.pageUrl || "" };
  const tracks = (item.tracks || []).filter(track => ["subtitles", "captions"].includes(track.kind) && safeUrl(track.url) && track.language);
  for (const track of tracks) {
    const context = item.requestChain?.find(entry => entry.url === track.url);
    const access = await sessionMetadata(tabId, { ...item, url: track.url, requestHeaders: context?.requestHeaders || {}, requestContext: context || item.requestContext, requestChain: [] });
    (request.external_subtitles ||= []).push({ url: track.url, language: track.language, label: track.label || track.language,
      kind: track.kind, is_default: Boolean(track.isDefault), headers: access.headers, referer: access.referer });
    for (const cookie of access.session_cookies || []) jar.set(cookieKey(cookie), cookie);
  }
  if (jar.size) request.session_cookies = [...jar.values()];
  return request;
}
// Opens the native picker for one explicit candidate. The candidate list is never
// auto-narrowed to an arbitrary first ambiguous source: only the observed player
// the user acted on, or an explicitly chosen candidate, reaches this function.
async function openMediaPicker(tabId, item, frameId, requestedKind) {
  noteHandoff();
  if (!detectionEnabled) throw new Error(t("extensionOff"));
  await refreshCapabilities();
  const kind = requestedKind === "audio" || item.kind === "audio" ? "audio" : "video";
  if (!modeAllows(kind)) throw new Error(capabilityState.error || (kind === "audio" ? t("audioModeOff") : t("videoModeOff")));
  const source = publicSource(tabId, item);
  const frame = Number.isInteger(frameId) ? frameId : (Number.isInteger(source.frameId) ? source.frameId : 0);
  const session = await sessionMetadata(tabId, source);
  const request = await mediaRequest(tabId, source, session, kind, await pageHtmlFor(tabId, frame));
  const launch_id = launchIdFor(tabId, source, frame);
  try {
    const response = await sendNative({ type: "browser_media", launch_id, session_consent: Boolean(request.session_cookies?.length), request });
    if (!response.ok) throw new Error(String(response.message || "") || t("pickerOpenFailed"));
    logEvent("ext.media.open", { level: "info", outcome: "ok", host: urlHost(source.url) });
    return response;
  } catch (error) {
    logEvent("ext.media.fail", { level: "warn", outcome: "failed", code: replyCode(error) || "SSD-BRG-005", host: urlHost(source.url), detail: String(error?.message || error).slice(0,300) });
    throw error;
  }
}
async function sha256(parts) {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify(parts)));
  return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
}
// Direct context-menu submissions keep the existing digest de-duplication so a
// repeated click cannot queue the same job twice.
async function contextAdd(tabId, target, kind, pageUrl, label, frameId, frameUrl) {
  noteHandoff();
  // A link in a frame is opened by the frame's document, not by the tab's page.
  const frame = frames.get(`${tabId}\n${frameId || 0}`);
  const openedBy = frame ? (frame.opaque ? null : frame.url) : (frameId ? null : pageUrl);
  const consentPage = frameId ? await linkConsentPage(tabId, pageUrl, await clickedPage(tabId, frameId, frameUrl)) : pageUrl;
  const session = await sessionMetadata(tabId, { url: target, pageUrl, openedBy, consentPage });
  const request = { url: target, kind, headers: session.headers, referer: session.referer, page_url: pageUrl || null, playlist: false,
    container: kind === "video" ? "mp4" : null, filename: kind === "file" ? fileName(label) : baseFilename({ url: target, filename: label }) };
  // A plain file link is an address the user pointed at, not a page handoff: the markup
  // belongs to the page and media handoffs only, so this path carries it for those kinds.
  if (kind !== "file") {
    const pageHtml = await pageHtmlFor(tabId, frameId);
    if (pageHtml) request.page_html = pageHtml;
  }
  if (session.session_cookies?.length) request.session_cookies = session.session_cookies;
  // The cookies sent are part of the identity: a link added again once the site's cookies are allowed, or have changed,
  // is another request, not a repeat. Some cookies change on their own (a load balancer's stickiness cookie), and two
  // clicks a few seconds apart must stay one request. So for DUPLICATE_ADD_WINDOW after an add, the same link with
  // cookies sent (or not sent) alike is that add, whatever the values. An add stamped in the future (the clock went
  // back) is outside the window. An add the desktop has not confirmed keeps its ID until it does, so that a repeat
  // cannot queue it twice. Only digests of the keys are kept.
  const jar = (request.session_cookies || []).map(cookie => JSON.stringify([cookie.name, cookie.domain, cookie.path, cookie.partition_key, cookie.value])).sort();
  const key = await sha256([tabId, kind, target, request.filename, jar]);
  const plain = await sha256([tabId, kind, target, request.filename, jar.length > 0]);
  const now = Date.now();
  const recent = entry => entry.at <= now && now - entry.at < DUPLICATE_ADD_WINDOW;
  const same = tickets.get(key);
  let ticket = same && (!same.submitted || recent(same)) ? same : Array.from(tickets.values()).find(entry => entry.plain === plain && recent(entry));
  if (ticket && ticket.tabId === undefined) ticket.tabId = tabId;
  if (!ticket) {
    ticket = { id: crypto.randomUUID(), submitted: false, tabId, plain, at: now };
    tickets.delete(key);
    tickets.set(key, ticket);
    while (tickets.size > 100) tickets.delete(tickets.keys().next().value);
  }
  await invoke(api.storage.session, "set", { downloadTickets: Array.from(tickets) });
  if (ticket.submitted) return { ok: true, duplicate: true };
  const action = { type: "add", request: { ...request, request_id: ticket.id } };
  const response = await sendNative(action);
  noteNativeReply(action, response);
  if (response.ok) { ticket.submitted = true; await invoke(api.storage.session, "set", { downloadTickets: Array.from(tickets) }); }
  return response;
}
// An older app does not know the hand-over, and the links are file downloads.
function pageLinksOffered() { return capabilityState.pageLinks === true && modeAllows("file"); }
function linkUrl(value) {
  if (typeof value !== "string" || value.length > 16384) return null;
  try {
    const url = new URL(value);
    if (!["http:", "https:", "ftp:"].includes(url.protocol) || !url.hostname) return null;
    // The desktop refuses an http address with a user name in it.
    if (url.protocol !== "ftp:" && (url.username || url.password)) return null;
    url.hash = "";
    return url.href;
  } catch (_) { return null; }
}
// Hands the links of one document to the desktop, which lists them for the user to choose from. The
// document is read only here, after the user's click. Only addresses and link texts travel, with the
// page's address: no cookies, no request headers and no markup.
async function openPageLinks(tabId, frameId, documentUrl) {
  noteHandoff();
  const reply = await invoke(api.tabs, "sendMessage", tabId,
    { channel: "ssdownload-background", command: "page-links", limit: MAX_PAGE_LINKS }, { frameId }).catch(() => null);
  if (!Array.isArray(reply?.links)) throw new Error(t("pageNotTracked"));
  const encoder = new TextEncoder(), links = new Map();
  let bytes = 0, truncated = reply.truncated === true;
  for (const entry of reply.links) {
    const url = linkUrl(entry?.url);
    if (!url || links.has(url)) continue;
    const link = { url, label: String(entry.label || "").slice(0, 200).toWellFormed() };
    bytes += encoder.encode(JSON.stringify(link)).length + 1;
    if (links.size === MAX_PAGE_LINKS || bytes > PAGE_LINKS_BYTES) { truncated = true; break; }
    links.set(url, link);
  }
  if (!links.size) throw new Error(t("pageLinksNone"));
  return sendNative({ type: "page_links", request: { page_url: documentUrl, links: [...links.values()], truncated } });
}
// The relay control surface stays worker-internal: relay-background.js exports it in
// the same service-worker global and the explicit context-menu job action below is
// the only entry point. The desktop never opens a port to this worker and content
// scripts cannot reach the surface, so no arbitrary job command travels through a page.
function relayFrameContext(tabId, job) {
  return Promise.resolve(api.webNavigation?.getAllFrames ? invoke(api.webNavigation, "getAllFrames", { tabId }) : []).then(list => {
    const wanted = safeUrl(job.pageUrl)?.href || null;
    const frames = Array.isArray(list) ? list : [];
    const match = (wanted ? frames.find(frame => frame.url === wanted) : null) || frames.find(frame => frame.frameId === 0);
    if (!match || typeof match.documentId !== "string" || !match.documentId) throw new Error(t("relayTargetNotFound"));
    return { jobId: job.id, tabId, frameId: match.frameId, documentId: match.documentId, restart: false };
  });
}
async function startRelayForJob(tabId, job, restart) {
  const control = globalThis.SSDownloadRelayControl;
  if (!control?.start) throw new Error(t("relayUnavailable"));
  const context = await relayFrameContext(tabId, job);
  const result = await control.start({ ...context, restart: restart === true });
  logEvent("ext.relay.start", { level: "info", outcome: "ok", host: urlHost(job.pageUrl), detail: restart ? "restart" : "start" });
  return result;
}

// Per-tab explicit candidates and authorized source refreshes. Ambiguous, preview
// and ad-suspected entries never reach the picker implicitly; the submenu lists
// every selectable source the discovery cap retains (MAX_MEDIA_PER_TAB), in the
// discovered order, each with its ordinal and a separator every CANDIDATE_MENU_GROUP entries that groups the list without
// truncating it. An entry carries the ID of what it stands for: the browser keeps
// the menu while the worker is stopped and the page's list changes its order.
const CANDIDATE_ENTRY = "ssdownload-candidate:", RELAY_ENTRY = "ssdownload-relay:", RELAY_RESTART_ENTRY = "ssdownload-relay-restart:";
const CANDIDATE_MENU_GROUP = 24;
// Firefox counts a click inside a frame as "frame" where Chrome counts it as "page" as well.
const PAGE_CONTEXTS = isFirefoxRuntime ? ["page", "frame"] : ["page"];
let menuTask = null, menuSignature = null;
function sourceId(item) { return item.candidateId || item.videoId; }
function sourceAddress(item) { return [urlHost(item.url), pathFilename(item.url)].filter(Boolean).join("/"); }
function menuCandidateLabel(item) {
  const title = String(item.title || item.filename || sourceAddress(item) || t("candidateFallbackTitle")).slice(0, 60);
  const flags = [item.preview ? t("candidateFlagPreview") : null, item.suspectedAd ? t("candidateFlagSuspectedAd") : null, item.ambiguous ? t("candidateFlagAmbiguous") : null].filter(Boolean).join(", ");
  // The sources of one player share its title.
  return [title, flags, item.ambiguous ? sourceAddress(item).slice(0, 80) : ""].filter(Boolean).join(" · ");
}
async function activeTab() {
  try {
    const [tab] = await invoke(api.tabs, "query", { active: true, currentWindow: true });
    return Number.isInteger(tab?.id) ? tab : null;
  } catch (_) { return null; }
}
async function createMenus() {
  await refreshCapabilities();
  if(menuTask){await menuTask;return createMenus();}
  menuTask=(async()=>{
  // The active tab and its candidates are read inside the serialized task so a
  // debounced rebuild cannot overwrite a newer menu with a stale signature.
  const active = await activeTab();
  if (active) await recoverFrames(active.id);
  const listed = active ? selectableRecords(active.id).slice(0, MAX_MEDIA_PER_TAB) : [];
  const candidates = listed.map(item => ({ id: sourceId(item), label: menuCandidateLabel(item) }));
  // The user allows the site of an embedded player by its name, beside the tab's own.
  const ownSite = siteOf(active?.url);
  const embeddedSites = [...new Set(listed.map(item => siteOf(item.pageUrl)))].filter(site => site && site !== ownSite);
  const relays = capabilityState.status==="ready" ? (capabilityState.sourceRefreshJobs||[]) : [];
  const signature=JSON.stringify([SSDownloadI18n.language(),capabilityState.status,capabilityState.appMissing===true,capabilityState.usageModes,capabilityState.siteEntries===true,pageLinksOffered(),detectionEnabled,active?.id,
    candidates,embeddedSites.length?[ownSite,...embeddedSites]:[],relays.map(job=>[job.id,job.title,job.pageUrl])]);
  if(signature===menuSignature)return;
  menuSignature=signature;
  await invoke(api.contextMenus, "removeAll");
  const entries = [];
  if(modeAllows("file")) entries.push({ id:"ssdownload-link",title:t("menuDownloadLink"),contexts:["link"] });
  if(modeAllows("video")) {
    entries.push({id:"ssdownload-video",title:t("menuDownloadVideo"),contexts:["video"]});
    // The page's own entry is the desktop's privilege, never an extension default: a
    // desktop that does not offer site entries never sees the item registered at all.
    if(capabilityState.siteEntries===true) entries.push({id:"ssdownload-page",title:t("menuDownloadPage"),contexts:PAGE_CONTEXTS});
  }
  if(pageLinksOffered()) entries.push({id:"ssdownload-page-links",title:t("menuPageLinks"),contexts:PAGE_CONTEXTS});
  if(modeAllows("audio")) entries.push({id:"ssdownload-audio",title:t("menuDownloadAudio"),contexts:["audio"]});
  if(modeAllows("media")) entries.push({id:"ssdownload-media",title:t("menuOpenPicker"),contexts:[...PAGE_CONTEXTS,"video","audio"]});
  if(candidates.length && capabilityState.appMissing!==true) {
    const contexts = [...PAGE_CONTEXTS,"video","audio"];
    entries.push({id:"ssdownload-candidates",title:t("menuChooseSource",candidates.length),contexts});
    candidates.forEach((item,index)=>{
      if(index && index % CANDIDATE_MENU_GROUP === 0) entries.push({id:`ssdownload-candidate-sep:${index}`,parentId:"ssdownload-candidates",type:"separator",contexts});
      entries.push({id:CANDIDATE_ENTRY+item.id,parentId:"ssdownload-candidates",title:`${index+1}. ${item.label}`,contexts});
    });
  }
  const everywhere = [...PAGE_CONTEXTS,"video","audio","link"];
  if(relays.length && active) {
    entries.push({id:"ssdownload-relay",title:t("menuBrowserTransfer"),contexts:everywhere});
    for (const job of relays) {
      entries.push({id:RELAY_ENTRY+job.id,parentId:"ssdownload-relay",title:job.title||job.id,contexts:everywhere});
      entries.push({id:RELAY_RESTART_ENTRY+job.id,parentId:"ssdownload-relay",title:t("menuRelayRestart",job.title||job.id),contexts:everywhere});
    }
  }
  // Without the app installed the extension stays out of the context menu entirely.
  if(capabilityState.appMissing!==true) {
    // A frame that holds only links lists no media to name its site by.
    const consentEntries = (id, title, named, framed) => {
      entries.push({id,title:embeddedSites.length && ownSite?named(ownSite):title,contexts:everywhere});
      for (const site of embeddedSites) entries.push({id:`${id}:${site}`,title:named(site),contexts:everywhere});
      entries.push({id:`${id}:frame`,title:framed,contexts:["frame"]});
    };
    consentEntries("ssdownload-session-grant", t("menuSessionGrant"), site => t("menuSessionGrantFor", safeUrl(site).host), t("menuSessionGrantFrame"));
    consentEntries("ssdownload-session-revoke", t("menuSessionRevoke"), site => t("menuSessionRevokeFor", safeUrl(site).host), t("menuSessionRevokeFrame"));
    entries.push({id:"ssdownload-app",title:t("menuOpenApp"),contexts:everywhere});
  }
  for (const entry of entries) {
    try {
      api.contextMenus.create(entry, () => { if (api.runtime.lastError) menuSignature = null; });
    } catch (_) { menuSignature = null; }
  }
  })().finally(()=>{menuTask=null;});
  return menuTask;
}
// The desktop window may be hidden behind the browser; a status line on the page
// affordance is the only feedback a context-menu action can produce.
function notifyTab(tabId, message, error = false, frameId = 0) {
  if (!api.tabs?.sendMessage || !Number.isInteger(tabId)) return;
  invoke(api.tabs, "sendMessage", tabId, { channel: "ssdownload-background", command: "status", message, error }, { frameId }).catch(() => {});
}
// Candidate flags change while the page runs, so the explicit-selection submenu is
// rebuilt on a short debounce; the menu signature keeps an unchanged list free.
let menuRefreshTimer = null;
function scheduleMenuRefresh() {
  if (menuRefreshTimer) return;
  menuRefreshTimer = setTimeout(() => { menuRefreshTimer = null; createMenus().catch(() => {}); }, 250);
}
async function runGuarded(tabId, purpose, task, host, frameId = 0) {
  try {
    // A click that wakes a suspended worker is handled before the stored switch has been
    // read; the default would let a submission through while the switch is off.
    await sessionReady;
    // The switch gates every submission, not just page discovery; the toolbar
    // icon is the only place to turn it back on.
    if (!detectionEnabled) throw new Error(t("extensionOff"));
    await refreshCapabilities();
    if(!modeAllows(purpose)) throw new Error(capabilityState.error || t("usageModeOffInDesktop"));
    const response = await task();
    if (response && response.ok === false) throw new Error(response.message || t("operationFailed"));
    if (response?.duplicate) notifyTab(tabId, t("alreadyQueued"), false, frameId);
    logEvent("ext.menu.submit", { level: "info", outcome: "ok", host, detail: purpose });
    return response;
  } catch (error) {
    logEvent("ext.menu.fail", { level: "warn", outcome: "failed", code: replyCode(error) || "SSD-EXT-010", host, detail: purpose });
    notifyTab(tabId, String(error?.message || error), true, frameId);
    throw error;
  }
}
// The document itself or an embed it loads, owned by no player: a site-level entry, which the
// desktop offers only with site entries. A player's own page candidate is no such entry.
function isPageLevel(item) {
  return item.kind === "page" && item.playerId === null;
}
// Every selectable source of one tab, flags included, so the submenu can list them.
function selectableRecords(tabId) {
  return videoRecords(tabId).filter(item => item.selectable === true && item.downloadable === true
    && (capabilityState.siteEntries === true || !isPageLevel(item)));
}
// Hands over the source the user chose from a list. The list is read again and the source found in
// it by its ID; `missing` words the answer when it is not there any more.
function openListed(tabId, id, missing, frameId = 0) {
  return runGuarded(tabId, "media", () => {
    const item = selectableRecords(tabId).find(listed => sourceId(listed) === id);
    if (!item) {
      createMenus().catch(() => {});
      throw new Error(missing());
    }
    return openMediaPicker(tabId, item, item.frameId, item.kind === "audio" ? "audio" : "video");
  }, null, frameId);
}
// One exact source for a context-menu gesture. The acted-on address wins when exactly one
// source has it; a page with exactly one selectable source is unambiguous; anything else
// must be chosen from the candidate submenu instead of silently taking the first entry.
function mediaCandidate(tabId, info, tab, kind) {
  // A blob: source (MSE players) is no address the desktop can fetch, so the frame the click was in
  // stands in for it, then the top page.
  const target = [info.linkUrl, info.srcUrl, info.frameUrl, info.pageUrl, tab?.url].map(value => safeUrl(value)?.href).find(Boolean) || null;
  if (!target) throw new Error(t("noSourceHere"));
  const records = selectableRecords(tabId);
  const exact = records.filter(item => item.url === target);
  if (exact.length === 1) return exact[0];
  const audioOnly = kind === "audio" ? records.filter(item => item.kind === "audio" || (item.tracks || []).some(track => track.kind === "audio")) : records;
  const usable = audioOnly.length ? audioOnly : records;
  if (usable.length === 1) return usable[0];
  if (!usable.length) throw new Error(t("noSourceOnPage"));
  throw new Error(t("multipleSourcesOnPage"));
}
// The toolbar icon opens popup.html; detection is switched there.
if (api.alarms?.create) {
  const COMPLETION_ALARM = "ssdownload-completion-poll";
  // Creating an alarm again restarts its period, and the worker starts again after every idle
  // suspension: an existing alarm is kept so the poll still fires when the worker wakes
  // more often than once a minute.
  invoke(api.alarms, "get", COMPLETION_ALARM).catch(() => null).then(existing => {
    if (existing) return;
    try { api.alarms.create(COMPLETION_ALARM, { periodInMinutes: 1 }); } catch (_) {}
  });
  api.alarms.onAlarm?.addListener(async alarm => {
    if (alarm?.name === TAKEOVER_ALARM) { runTakeoverCheck().catch(() => {}); return; }
    if (alarm?.name !== COMPLETION_ALARM) return;
    // The alarm wakes a fresh worker: the handoff time it is judged by comes from the session.
    await sessionReady;
    if (Date.now() - lastHandoffAt > COMPLETION_POLL_WINDOW) return;
    capabilityState.checkedAt = 0;
    refreshCapabilities().catch(() => {});
  });
}
// A fresh install on a computer without the desktop app (from the store, before the app) opens
// the welcome page once: until the app is installed the extension does nothing at all.
async function welcomeWithoutApp(){
  const state=await refreshCapabilities();
  if(state.status!=="ready"&&state.appMissing===true) await invoke(api.tabs,"create",{url:api.runtime.getURL("welcome.html")});
}
api.runtime.onInstalled.addListener(details=>{createMenus().catch(()=>{});sessionReady.then(()=>applyActionState()).catch(()=>{});if(details?.reason==="install")welcomeWithoutApp().catch(()=>{});});
api.runtime.onStartup.addListener(()=>{createMenus().catch(()=>{});sessionReady.then(()=>applyActionState()).catch(()=>{});});
api.runtime.onSuspend?.addListener(flushSession);
api.tabs?.onActivated?.addListener?.(() => { createMenus().catch(() => {}); });
// Another window shows another tab. A negative ID says that the browser itself lost the focus.
api.windows?.onFocusChanged?.addListener(windowId => { if (windowId >= 0) createMenus().catch(() => {}); });
api.tabs?.onUpdated?.addListener?.((_tabId, change) => { if (change?.url || change?.status === "complete") createMenus().catch(() => {}); });
createMenus().catch(()=>{});
// A restarted worker must present the persisted switch, not a default label.
sessionReady.then(()=>applyActionState()).catch(()=>{});

logEvent("ext.session", { level: "info", outcome: "ok",
  detail: `version=${extensionVersion()} protocol=${capabilityState.status === "ready" ? capabilityState.protocol : "unknown"}` });

api.contextMenus.onClicked.addListener((info, tab) => {
  const tabId = tab && tab.id;
  if (!Number.isInteger(tabId)) return;
  const menuId = String(info.menuItemId || "");
  const pageUrl = info.pageUrl || (tab && tab.url) || null;
  const target = info.linkUrl || info.srcUrl || pageUrl;
  const frameId = Number.isInteger(info.frameId) ? info.frameId : 0;
  if (menuId.startsWith(CANDIDATE_ENTRY)) {
    openListed(tabId, menuId.slice(CANDIDATE_ENTRY.length), () => t("candidateListRefreshed"), frameId).catch(() => {});
    return;
  }
  if (menuId.startsWith(RELAY_RESTART_ENTRY) || menuId.startsWith(RELAY_ENTRY)) {
    const restart = menuId.startsWith(RELAY_RESTART_ENTRY);
    const jobId = menuId.slice((restart ? RELAY_RESTART_ENTRY : RELAY_ENTRY).length);
    runGuarded(tabId, "relay", () => {
      const job = capabilityState.sourceRefreshJobs.find(listed => listed.id === jobId);
      if (!job) throw new Error(t("relayListRefreshed"));
      return startRelayForJob(tabId, job, restart);
    }, null, frameId).catch(() => {});
    return;
  }
  const consent = /^ssdownload-session-(grant|revoke)(?::(.+))?$/.exec(menuId);
  if (consent) {
    const framePage = consent[2] === "frame" ? clickedPage(tabId, frameId, info.frameUrl) : null;
    const site = framePage ? pageUrl : consent[2] || pageUrl || target;
    const change = consent[1] === "grant"
      ? grantSessionConsent(tabId, site, framePage).then(result => t("sessionGranted", result.site))
      : revokeSessionConsent(tabId, site, framePage).then(result => t("sessionRevoked", result.site));
    change.then(message => notifyTab(tabId, message, false, frameId), error => notifyTab(tabId, error.message, true, frameId));
    return;
  }
  if (menuId === "ssdownload-app") {
    sendNative({ type: "show_window" })
      .catch(error => {
        notifyTab(tabId, error.message, true, frameId);
        logEvent("ext.app.open", { level: "warn", outcome: "failed", code: replyCode(error) || "SSD-BRG-005", detail: String(error?.message || error).slice(0,300) });
      });
    return;
  }
  if (menuId === "ssdownload-link") {
    if (!safeUrl(target)) return;
    // A normal file is the only direct submission left; media always opens the picker.
    runGuarded(tabId, "file", () => contextAdd(tabId, target, "file", pageUrl, null, info.frameId, info.frameUrl), urlHost(target), frameId).catch(() => {});
    return;
  }
  if (menuId === "ssdownload-page-links") {
    // The document that was clicked: a frame's own links are the frame's.
    const documentUrl = pageAddress(frameId ? info.frameUrl : "") || pageAddress(pageUrl);
    runGuarded(tabId, "file", () => openPageLinks(tabId, frameId, documentUrl), urlHost(documentUrl), frameId).catch(() => {});
    return;
  }
  if (menuId === "ssdownload-media") {
    runGuarded(tabId, "media", () => {
      const kind = modeAllows("video") ? "video" : "audio";
      return openMediaPicker(tabId, mediaCandidate(tabId, info, tab, kind), null, kind);
    }, urlHost(target), frameId).catch(() => {});
    return;
  }
  if (menuId === "ssdownload-video" || menuId === "ssdownload-page" || menuId === "ssdownload-audio") {
    const kind = menuId === "ssdownload-audio" ? "audio" : "video";
    runGuarded(tabId, kind, () => openMediaPicker(tabId, mediaCandidate(tabId, info, tab, kind), null, kind), urlHost(target), frameId).catch(() => {});
    return;
  }
  if (!safeUrl(target)) return;
});

// The address of the document a message comes from.
// Chrome keeps MessageSender.url at the content script's initial document URL
// across history navigation. The script reports the current location; accept
// its same-origin changes without letting a page claim another sender origin.
// An about:blank/srcdoc frame has no http(s) sender.url: its identity is the
// origin the browser reports for it, or, when that origin is opaque (a sandboxed
// frame), the address of its nearest http(s) ancestor frame. A document.baseURI
// from the page is kept only when it matches that origin.
async function documentAddress(tabId, sender, claimed) {
  const senderUrl = safeUrl(sender.url), pageUrl = safeUrl(claimed);
  const senderOrigin = senderUrl?.origin || safeUrl(sender.origin)?.origin || null;
  return (senderOrigin
    ? (pageUrl?.origin === senderOrigin ? pageUrl : senderUrl || new URL(`${senderOrigin}/`))
    : await ancestorUrl(tabId, sender.frameId || 0))?.href;
}
// Whether a host is this computer or in its own network: by its address, or by a name that no
// public server has.
function privateHost(name) {
  const host = name.replace(/^\[|\]$|\.$/g, "").toLowerCase();
  // An IPv4 address, also inside the IPv6 forms that carry one.
  const carried = /^(?:::(?:ffff:)?|64:ff9b::)([0-9a-f]{1,4}):[0-9a-f]{1,4}$/.exec(host);
  const [, first, second] = carried ? [0, parseInt(carried[1], 16) >> 8, parseInt(carried[1], 16) & 255] : (/^(\d+)\.(\d+)\.\d+\.\d+$/.exec(host) || []).map(Number);
  if (first !== undefined) return [0, 10, 127].includes(first) || (first === 100 && second >= 64 && second < 128) || (first === 169 && second === 254)
    || (first === 172 && second >= 16 && second < 32) || (first === 192 && second === 168);
  if (host.includes(":")) return /^(?:::1?|f[cd][0-9a-f]{2}:.*|fe[89ab][0-9a-f]:.*)$/.test(host);
  return !host.includes(".") || /\.(?:localhost|local|internal|lan|home\.arpa)$/.test(host);
}
async function handleContentMessage(message, sender) {
  await sessionReady;
  if(!isExtensionContent(sender) || !message || message.channel!=="ssdownload-content")return;
  const tabId=sender.tab.id;
  if(message.event==="log") {
    if(detectionEnabled && sender.tab.incognito!==true) enqueueRelayEvents(message.events);
    return {ok:true};
  }
  if(message.event==="usage-modes") {
    await refreshCapabilities();
    return {ok:capabilityState.status==="ready",status:capabilityState.status,usageModes:capabilityState.usageModes,
      siteEntries:capabilityState.siteEntries===true,tabHost:urlHost(sender.tab.url),
      hiddenInPrivate:sender.tab.incognito===true&&(await hiddenHosts("session")).includes(urlHost(sender.tab.url)),error:capabilityState.error};
  }
  if(message.event==="hide-site") {
    await hideSite(sender.tab,true);
    return {ok:true};
  }
  if (!detectionEnabled) {
    if (message.event === "download-video" || message.event === "download-page") throw new Error(t("extensionOff"));
    return;
  }
  if (message.event === "subtitle") {
    return { observed: Boolean(observedSourceContext(tabId, sender, String(message.url || ""), safeUrl(sender.url)?.href).requestContext) };
  }
  if (Array.isArray(message.players)) {
    const frameId = sender.frameId || 0;
    const key = `${tabId}\n${frameId}`;
    const frameUrl = await documentAddress(tabId, sender, message.pageUrl);
    if (!frameUrl) return;
    const previous = frames.get(key);
    const documentId = String(sender.documentId || message.documentId || "").slice(0,100);
    // The app would fetch a subtitle from inside the user's network, where a public page cannot reach.
    const inNetwork=privateHost(new URL(frameUrl).hostname);
    const allowedAdSignals=new Set(["player-identity","ad-title","ad-container","request-host","promotional-link","playback-pattern","skip-control","ad-server","ad-interface"]);
    const players = message.players.slice(0,100).map(p => {
      const id=String(p.id).slice(0,100);
      const tracks=(Array.isArray(p.tracks)?p.tracks:[]).slice(0,32).flatMap(track=>{
        const url=safeUrl(track?.url);
        if(!url || String(track.playerId||id)!==id || (!inNetwork && privateHost(url.hostname))) return [];
        return [{url:url.href,language:String(track.language||"").slice(0,35),label:String(track.label||"").slice(0,180),
          kind:String(track.kind||"subtitles").slice(0,32),isDefault:track.isDefault===true,playerId:id}];
      });
      const signals=Array.isArray(p.adSignals)?[...new Set(p.adSignals.filter(value=>allowedAdSignals.has(value)))]:Array.from({length:Math.min(3,Number(p.adSignals)||0)},(_,index)=>`legacy-${index}`);
      const duration=Number(p.duration);
      return {id,element:String(p.element || id).slice(0,100),title:String(p.title || sender.tab.title || t("videoTitleFallback")).slice(0,180),
        source:safeUrl(p.source)?.href || "", urls:(p.urls || []).filter(u => typeof u === "string" && u.length <= 16384 && (u.startsWith("blob:") || !!safeUrl(u))).slice(0,20), poster:safeUrl(p.poster)?.href || null,
        explicitTitle:p.explicitTitle === true, titleSource:p.titleSource==="element"?"element":"page", visible:p.visible!==false, concealed:p.concealed===true, played:p.played===true,
        active:p.active === true, adSignals:signals.slice(0,6),tracks,duration:Number.isFinite(duration)&&duration>=0&&duration<=604800?duration:null,
        loop:p.loop === true, muted:p.muted === true, userActivated:p.userActivated === true};
    });
    if (JSON.stringify(players).length > 32768) for (const p of players) p.source = "";
    while (players.length && JSON.stringify(players).length > 32768) players.pop();
    const otherDocument = previous && (previous.documentId !== documentId || (!documentId && previous.url !== frameUrl));
    // The same document at another address goes on with the film it plays unless a player changed as well.
    const moved = previous && !otherDocument && previous.url !== frameUrl;
    const movedAt = otherDocument ? undefined : previous?.movedAt;
    const sameSource = (old, p) => p.id===old.id && (!p.urls.length || p.urls.some(u=>old.urls.includes(u)));
    // Whether the source ever held data: a player that is torn down reports it once more, without any.
    for (const p of players) p.loaded = p.played || !!previous?.players.some(old => old.loaded && sameSource(old, p));
    // In an unchanged document at an unchanged address, a player that recreates its MediaSource before it held any data
    // is still starting its film, so the manifests stay. Any later change of the source can be another film.
    const startsOver = (old, p) => !otherDocument && !moved && movedAt === undefined && !old.loaded
      && p.element === old.element && p.title === old.title && suspectedAd(p) === suspectedAd(old)
      && old.urls.every(u => u.startsWith("blob:"))
      && p.urls.length > 0 && p.urls.every(u => u.startsWith("blob:"));
    const ended = previous ? previous.players.filter(old=>old.urls.length && !players.some(p=>sameSource(old, p))) : [];
    // Another address or title can mean another film from then on.
    // The report of a click on a button names no page title; the last one known still holds.
    const shownTitle = typeof message.pageTitle === "string" ? message.pageTitle.slice(0,180) : previous?.shownTitle;
    const shownSince = movedAt ?? (moved || previous && previous.shownTitle !== shownTitle ? Date.now() : previous?.shownSince);
    if (moved && frameId === 0 && movedAt === undefined) notePageChange(tabId);
    // An advertisement whose file the browser was seen to load requests no playlist, so the ones seen are the film's and
    // stay when it ends. Any other advertisement may have brought one, and one from before a change may be another film's.
    const inFrame = [...(mediaByTab.get(tabId)?.values() || [])].filter(item => item.frameId === frameId);
    const answered = (item, url) => [item, ...(item.requestContext?.redirects || [])].some(seen => withoutHash(seen.url) === withoutHash(url));
    const playsFiles = old => old.urls.every(url => inFrame.some(item => item.kind === "video" && item.source === "network" && answered(item, url)));
    const leavesFilm = old => suspectedAd(old) && playsFiles(old) && !inFrame.some(item => ["hls","dash"].includes(item.kind) && item.firstSeen < shownSince);
    const kept = !otherDocument && ended.some(leavesFilm);
    const replaced = ended.some(old=>!leavesFilm(old) && !players.some(p=>startsOver(old, p)));
    // What was observed before this belongs to the film that is gone: the new one began when the page changed
    // its address, or else after the last report that still showed the old one.
    const since = otherDocument || replaced ? movedAt ?? previous.updatedAt : previous?.since || 0;
    // What was kept when a player started over or an advertisement ended is only a fallback for what was seen from this time on.
    const startedOver = otherDocument || replaced ? undefined : ended.length ? previous.updatedAt : previous?.startedOver;
    if (otherDocument || replaced) {
      const values = mediaByTab.get(tabId);
      const own = [...(values || [])].filter(([,item]) => item.frameId === frameId);
      const dropped = new Set(own.filter(([,item]) => otherDocument
        ? item.source!=="network" || (item.documentId ? item.documentId!==documentId : item.lastSeen<since)
        : item.lastSeen<since || (item.source!=="network" && movedAt===undefined)));
      // A playlist takes along the qualities and other parts it lists, unless one that stays lists them as well.
      if (!otherDocument) {
        const address = ([,item]) => withoutHash(item.url);
        const parts = entries => new Set(entries.flatMap(([,item]) => [...relationRoles(tabId,item).keys()]));
        const stays = own.filter(entry => !dropped.has(entry)), valid = new Set(stays.map(address));
        const gone = parts([...dropped].filter(entry => !valid.has(address(entry))));
        const shared = parts(stays.filter(entry => !gone.has(address(entry))));
        for (const entry of stays) if (gone.has(address(entry)) && !shared.has(address(entry))) dropped.add(entry);
      }
      for (const [key,item] of dropped) {
        values.delete(key); manifestLinks.delete(manifestKey(tabId,item)); manifestTasks.delete(manifestKey(tabId,item));
      }
    }
    const response=frameResponses.get(key);
    const responseStatus=response && (!response.documentId || response.documentId===documentId) && response.url===frameUrl ? response.status : (otherDocument || moved ? undefined : previous?.responseStatus);
    // Player signals are page markup facts, not user data: they only say that this
    // document renders a player without a media element of its own. Every address is
    // re-validated here and the list stays bounded, exactly like the sources above.
    const declared = message.playerSignals && typeof message.playerSignals === "object" ? message.playerSignals : null;
    const embeds=[], embedSeen=new Set();
    for (const embed of (Array.isArray(declared?.embeds)?declared.embeds:[]).slice(0,4)) {
      const url=safeUrl(embed?.url)?.href;
      if(!url || embedSeen.has(url)) continue;
      embedSeen.add(url);
      embeds.push({url,title:String(embed?.title||"").slice(0,120)});
    }
    // A message without the field (the in-page gesture report) leaves the document's
    // already reported markup facts in place; a new document starts without them.
    const playerSignals = declared
      ? (embeds.length || declared.containers === true || declared.playerScripts === true
        ? {embeds,containers:declared.containers===true,playerScripts:declared.playerScripts===true} : null)
      : (otherDocument || moved ? null : previous?.playerSignals ?? null);
    const hiddenEmbeds = declared
      ? (Array.isArray(declared.hiddenEmbeds)?declared.hiddenEmbeds:[]).slice(0,4).flatMap(value=>safeUrl(value)?.href ?? [])
      : (otherDocument || moved ? [] : previous?.hiddenEmbeds ?? []);
    const pending = pendingCapabilities.get(key);
    const siteNames=(Array.isArray(message.siteNames)?message.siteNames:[]).filter(name=>typeof name==="string").slice(0,4).map(name=>name.slice(0,120));
    frames.set(key, {tabId, frameId, documentId, url:frameUrl, opaque:sender.origin==="null", players,responseStatus,playerSignals,hiddenEmbeds,
      pageTitle:String(message.pageTitle||"").slice(0,180), shownTitle, tabTitle:String(sender.tab.title||"").slice(0,180), tabHost:urlHost(sender.tab.url)||"", siteNames,
      observationCapabilities:(!otherDocument ? previous?.observationCapabilities : null)
        || (pending?.documentId === documentId ? pending.capabilities : null),
      since, startedOver, shownSince:otherDocument || replaced ? undefined : shownSince,
      keptOverAdvert:!otherDocument && !replaced && (kept || previous?.keptOverAdvert === true), updatedAt:Date.now()});
    pendingCapabilities.delete(key);
    evictOldestFrames();
  }
  if(message.event==="observation-capabilities") {
    const capabilitiesKey=`${tabId}\n${sender.frameId||0}`;
    const documentId = String(sender.documentId || message.documentId || "").slice(0,100);
    const frameCapabilities={pageFetchConsumed:message.capabilities?.pageFetchConsumed===true,
      pageXhrConsumed:message.capabilities?.pageXhrConsumed===true,performanceResourceUrl:message.capabilities?.performanceResourceUrl===true,
      workerResponseBody:message.capabilities?.workerResponseBody===true,mseAppendBufferAncestry:message.capabilities?.mseAppendBufferAncestry===true,
      responseCloning:message.capabilities?.responseCloning===true,drmBypass:message.capabilities?.drmBypass===true};
    const frame=frames.get(capabilitiesKey);
    if (frame && frame.documentId === documentId) {
      frame.observationCapabilities=frameCapabilities;
    } else if (!frame) {
      holdCapabilities(capabilitiesKey, documentId, frameCapabilities);
    }
  }
  if (message.event === "drm") drmCues.set(tabId, "eme");
  saveSession();
  if (Array.isArray(message.sources)) {
    for (const source of message.sources.slice(0, 100)) {
      const sourceUrl = String(source.url || "");
      // Content-script messages originate in a page process.  Keep their storage
      // footprint subject to the same URL bound used for network observations.
      if (!sourceUrl || sourceUrl.length > 16384) continue;
      const pageUrl = await documentAddress(tabId, sender, source.pageUrl) || null;
      const frame=frames.get(`${tabId}\n${sender.frameId||0}`);
      const claimedPlayer=frame?.players.find(player=>player.id===String(source.playerId||""));
      const matchingPlayers=frame?.players.filter(player=>player.urls.includes(sourceUrl))||[];
      const sourcePlayer=claimedPlayer || (matchingPlayers.length===1?matchingPlayers[0]:null);
      const sourceIdentity={frameId:sender.frameId||0,documentId:String(sender.documentId||frame?.documentId||"").slice(0,100),
        playerId:sourcePlayer?.id||null,tracks:sourcePlayer?.tracks||[]};
      if (source.kind === "blob" || source.kind === "webrtc") {
        record(tabId, {
          url: sourceUrl,
          kind: source.kind,
          label: source.kind === "webrtc" ? t("kindWebrtc") : t("kindBlob"),
          contentType: String(source.contentType || ""),
          filename: "",
          source: "page",
          ...sourceIdentity,
          pageUrl,
          downloadable: false,
          note: source.kind === "webrtc" ? t("noteWebrtc") : t("noteBlob"),
          drmHint: false
        });
        continue;
      }
      const { observedContentType, ...observed } = observedSourceContext(tabId, sender, sourceUrl, pageUrl || safeUrl(sender.url)?.href);
      const playerOwnsSource=!!sourcePlayer && sourcePlayer.urls.includes(sourceUrl);
      // A player that loads the address itself is stronger evidence than a mislabelled answer.
      const effectiveType = source.contentType || (!playerOwnsSource && observedContentType) || "";
      // The page observer read the text of this address and found a manifest, whatever its extension says.
      const read = message.event !== "manifest" ? null : isHlsMime(effectiveType) ? { kind: "hls", label: t("kindHls") }
        : isDashMime(effectiveType) ? { kind: "dash", label: t("kindDash") } : null;
      const classification = read || classify(sourceUrl, effectiveType) || (source.kind === "file" && safeUrl(sourceUrl) ? {kind:"file",label:t("kindFile")} : null);
      if (classification) {
        if(!playerOwnsSource && !observed.requestContext && source.kind!=="file") continue;
        const known=mediaByTab.get(tabId)?.get(sourceKey({...sourceIdentity,kind:classification.kind,url:sourceUrl}));
        record(tabId, {
          url: sourceUrl,
          kind: classification.kind,
          label: classification.label,
          contentType: String(effectiveType),
          filename: String(source.filename || "").slice(0,180),
          source: "page",
          ...sourceIdentity,
          pageUrl,
          ...observed,
          unanswered:!playerOwnsSource && !effectiveType && !!observed.requestContext && observed.networkStatus===undefined && (!known || known.unanswered===true),
          downloadable: true,
          drmHint: false
        });
      }
    }
  }
  if (message.event === "download-video") {
    const mediaKind=message.mediaKind==="audio"?"audio":"video";
    await refreshCapabilities();
    if(!modeAllows(mediaKind)) {
      throw new Error(capabilityState.error||(mediaKind==="audio"?t("audioModeOff"):t("videoModeOff")));
    }
    const frameId = sender.frameId || 0;
    const frame = frames.get(`${tabId}\n${frameId}`);
    const player=frame?.players.find(value=>value.id===String(message.playerId||""));
    if(!player) throw new Error(t("playerGone"));
    // videoRecords already resolved this frame's players against their own document: it
    // keeps every record in the frame/document it was observed in, follows manifest
    // ancestry, infers the single manifest of a lone blob player and falls back to that
    // player's own page address. The gesture names one player, so only its records
    // qualify - another player's stream on the same page is never substituted - and the
    // player's blob or WebRTC address never becomes a desktop URL. Entries that may only
    // be taken by explicit choice (ambiguous roots, preview, ad suspicion, blocked frame)
    // refuse here; the "Kaynak seç" submenu stays the way to reach them.
    const videoId = `${frameId}:${frame.documentId}:${player.id}`;
    const own = videoRecords(tabId).filter(item => item.frameId === frameId && safeUrl(item.url)
      && (item.playerId === player.id || (item.aliases || []).includes(videoId)));
    const item = own.length === 1 && own[0].downloadable === true
      && !own[0].ambiguous && !own[0].suspectedAd && !own[0].preview ? own[0] : null;
    if (!item) {
      if (own.some(value => value.ambiguous)) throw new Error(t("playerAmbiguous"));
      if (own.some(value => value.suspectedAd || value.preview)) throw new Error(t("playerAdOrPreview"));
      const blocked = own.find(value => value.downloadable !== true && value.note);
      if (blocked) throw new Error(blocked.note);
      throw new Error(t("playerNoSource"));
    }
    // The requested kind travels with the handoff: without it the picker would open a
    // video request for the audio affordance of the same player.
    const response = await openMediaPicker(tabId, item, frameId, mediaKind);
    return { ok: true, request_id: response?.result?.request_id || null };
  }
  if (message.event === "download-page") {
    const mediaKind="video";
    await refreshCapabilities();
    if(!modeAllows(mediaKind)) {
      throw new Error(capabilityState.error||t("videoModeOff"));
    }
    // A content script that still holds the old markup after a refresh is not an offer the
    // desktop made: the page handoff exists only while the capability says so.
    if(capabilityState.siteEntries!==true) {
      throw new Error(t("pageDownloadOff"));
    }
    const frameId = sender.frameId || 0;
    const frame = frames.get(`${tabId}\n${frameId}`);
    if (!frame) throw new Error(t("pageNotTracked"));
    // The gesture names the document itself, so only this frame's own page candidate
    // qualifies: another frame's address, another player's stream and an inferred blob
    // relation are never substituted for it. A document discovery never confirmed a player
    // for - no genuine player evidence, preview-only, a blocked response - has no such
    // record, and its refusal states what discovery knows instead of handing the page
    // address over as if it were the film.
    const page=videoRecords(tabId).find(item=>isPageLevel(item) && item.frameId===frameId && item.url===frame.url);
    if (!page) throw new Error(t("pageNoVerifiedSource"));
    if (page.downloadable !== true) throw new Error(page.note || t("pageNotDownloadable"));
    const response = await openMediaPicker(tabId, page, frameId, mediaKind);
    return { ok: true, request_id: response?.result?.request_id || null };
  }
  if(message.event==="manifest" && message.manifest && safeUrl(message.manifest.url)) {
    const frameId=sender.frameId||0, documentId=sender.documentId||frames.get(`${tabId}\n${frameId}`)?.documentId;
    const cleanUrl=withoutHash(message.manifest.url);
    const knownItem=[...(mediaByTab.get(tabId)?.values()||[])].some(item=>item.frameId===frameId && withoutHash(item.url)===cleanUrl && (!documentId || !item.documentId || item.documentId===documentId));
    const knownRequest=latestRequestContext(tabId,frameId,documentId,message.manifest.url);
    if(!knownItem && !knownRequest) return;
    const supplied=Array.isArray(message.manifest.relations)?message.manifest.relations:Array.isArray(message.manifest.children)?message.manifest.children:[];
    const relations=normalizeRelations(supplied);
    if(JSON.stringify(relations).length<=32768) {
      manifestLinks.set(manifestKey(tabId,{url:message.manifest.url,frameId}),relations);
      while(manifestLinks.size>400) manifestLinks.delete(manifestLinks.keys().next().value);
      saveSession();
    }
  }
  // A frame that reported players or signs of one but produced no usable
  // candidate is recorded once per document for the failure report,
  // without its address: the user has handed nothing over.
  if (Array.isArray(message.players) && sender.tab.incognito !== true) {
    const frameId = sender.frameId || 0;
    const frame = frames.get(`${tabId}\n${frameId}`);
    const key = `${tabId}\n${frameId}\n${frame?.documentId || ""}`;
    if (frame && !observationLimits.has(key) && (frame.players.length || frame.playerSignals)
      && !videoRecords(tabId).some(video => video.frameId === frameId && video.downloadable === true)) {
      observationLimits.add(key);
      while (observationLimits.size > 200) observationLimits.delete(observationLimits.values().next().value);
      logEvent("ext.observe.limit", { level: "warn", outcome: "failed", code: "SSD-EXT-010", detail: observationFacts(frame) });
    }
  }
  if (Array.isArray(message.players) || Array.isArray(message.sources)) scheduleMenuRefresh();
}

// ------------------------------------------------------------------- toolbar popup
function isPopupSender(sender) {
  // A content script shares the extension id, so the popup is told apart by its own page address.
  return sender?.id === api.runtime.id && sender?.url === api.runtime.getURL("popup.html");
}
// The sites that show no button. Those a private tab hides are kept in the session store: they are
// hidden in private tabs only, until the browser closes, and never reach the disk. The pages read
// the local list themselves; the session store is closed to them, so the worker tells them.
async function hiddenHosts(area) {
  try { const saved = await invoke(api.storage[area], "get", { hiddenHosts: [] }); return Array.isArray(saved.hiddenHosts) ? saved.hiddenHosts : []; } catch (_) { return []; }
}
async function siteHidden(tab) {
  const host = urlHost(tab?.url);
  return !!host && ((await hiddenHosts("local")).includes(host) || (tab.incognito === true && (await hiddenHosts("session")).includes(host)));
}
async function hideSite(tab, hide) {
  const host = urlHost(tab?.url), own = tab?.incognito === true ? "session" : "local";
  if (!host) return;
  for (const area of hide || own === "local" ? [own] : ["session", "local"]) {
    const hosts = await hiddenHosts(area);
    if (hosts.includes(host) === hide) continue;
    await invoke(api.storage[area], "set", { hiddenHosts: hide ? [...hosts, host].slice(-500) : hosts.filter(entry => entry !== host) });
  }
  if (own === "session") await broadcastCapabilities();
}
async function popupState() {
  pendingCompletions = 0;
  completedBaseline = capabilityState.completedJobs ?? completedBaseline;
  saveCompletion();
  applyActionState();
  await refreshCapabilities().catch(() => {});
  const tab = await activeTab();
  if (tab) await recoverFrames(tab.id);
  const host = urlHost(tab?.url) || "";
  const selectable = tab ? selectableRecords(tab.id).slice(0, MAX_MEDIA_PER_TAB) : [];
  const media = selectable.map(item => ({ id: sourceId(item), label: menuCandidateLabel(item), kind: item.kind === "audio" ? "audio" : "video" }));
  const drmCue = tab ? drmCues.get(tab.id) : null;
  const drmNotice = drmCue === "license" ? t("drmCueLicense") : drmCue === "eme" ? t("drmCueEme") : null;
  return { detectionEnabled, host, siteHidden: await siteHidden(tab), media,
    pageLinks: detectionEnabled && !!pageAddress(tab?.url) && pageLinksOffered(),
    notice: sessionError || drmNotice,
    capabilityError: capabilityState.status === "ready" ? null : String(capabilityState.error || ""),
    appMissing: capabilityState.status !== "ready" && capabilityState.appMissing === true };
}
async function handlePopupMessage(message) {
  // The popup is what wakes a suspended worker: the switch, the discovered media and the
  // completion counters it reads and resets must have been restored first.
  await sessionReady;
  switch (message.command) {
    case "state": return popupState();
    case "set-detection": await setDetectionEnabled(message.value === true); return popupState();
    case "hide-site": await hideSite(await activeTab(), message.value === true); return popupState();
    case "open-media": {
      const tab = await activeTab();
      if (!tab) throw new Error(t("popupNoActiveTab"));
      await openListed(tab.id, message.id, () => t("popupListRefreshed"));
      return { ok: true };
    }
    case "page-links": {
      const tab = await activeTab();
      if (!tab) throw new Error(t("popupNoActiveTab"));
      await runGuarded(tab.id, "file", () => openPageLinks(tab.id, 0, pageAddress(tab.url)), urlHost(tab.url));
      return { ok: true };
    }
    case "open-app": {
      const response = await sendNative({ type: "show_window" });
      if (!response.ok) throw new Error(String(response.message || t("popupAppOpenFailed")));
      return { ok: true };
    }
    default: throw new Error(t("popupUnknownCommand"));
  }
}

api.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if(message?.channel==="ssdownload-popup") {
    if(!isPopupSender(sender)){sendResponse({error:t("popupInvalidSender")});return true;}
    handlePopupMessage(message).then(result=>sendResponse(result||{ok:true}),error=>sendResponse({error:String(error?.message||error)}));
    return true;
  }
  if(message?.channel==="ssdownload-content") {
    if(!isExtensionContent(sender)){sendResponse({error:t("popupInvalidContentSender")});return true;}
    handleContentMessage(message,sender).then(result=>sendResponse(result||{ok:true}),error=>sendResponse({error:String(error?.message||error)}));
    return true;
  }
  return false;
});

// ------------------------------------------------------- browser download takeover
// Off unless the desktop enables "Take over browser downloads" (capability
// browser_takeover). An ordinary http(s) file download is paused and handed to the desktop
// as a file job; a refusal or an unreachable desktop resumes it in Chrome. A desktop that
// answers `add_status` (capability add_status) keeps Chrome's paused copy until the job has
// received file bytes: only then is the copy erased, and a job that failed before that hands
// the download back to Chrome (`checkTakeovers`, one question for all waiting copies). An older
// desktop erases the copy as soon as it accepted the job. Firefox pauses a download by cancelling
// its request: a file that is sent only once, or not in ranges, would be lost, so its copy goes on
// until it is erased. Incognito, blob/data and extension-made downloads, a file whose type is not
// known or not listed, one of a listed site and one a form asked for always stay in the browser. Cookies leave the browser on this path
// only for a site whose session consent the user recorded (`takeoverCookies`); without consent
// none does.
const TAKEOVER_EXTENSIONS = new Set(["7z","aac","apk","avi","bin","bz2","cab","deb","dmg","doc","docx","epub","exe","flac","gz","img","iso","jar","m4a","mkv","mov","mp3","mp4","msi","msix","ogg","pdf","pkg","ppt","pptx","rar","rpm","tar","tgz","torrent","wav","webm","xls","xlsx","xz","zip","zst"]);
// The file types a media type stands for, for a download whose addresses name none. One that no
// single file type stands for counts while every type of its kind is listed.
const TAKEOVER_TYPES = [
  [/^audio\/(?:mpeg|mp3)$/, "mp3"], [/^audio\/(?:mp4|(?:x-)?m4a)$/, "m4a"], [/^audio\/(?:x-)?(?:aac|aacp)$/, "aac"], [/^audio\/(?:x-)?flac$/, "flac"],
  [/^(?:audio|video)\/(?:ogg|opus|vorbis)$/, "ogg"], [/^audio\/(?:(?:x-)?wav|wave|vnd\.wave)$/, "wav"], [/^(?:audio|video)\/webm$/, "webm"],
  [/^audio\/(?!(?:x-)?mpegurl$).+/, "aac flac m4a mp3 ogg wav"],
  [/^video\/mp4$/, "mp4"], [/^video\/(?:x-)?matroska$/, "mkv"], [/^video\/quicktime$/, "mov"], [/^video\/(?:x-msvideo|avi)$/, "avi"],
  [/^video\/.+/, "avi mkv mov mp4 webm"],
  [/^application\/epub\+zip$/, "epub"], [/^application\/(?:x-)?gzip$/, "gz"], [/^application\/java-archive$/, "jar"], [/^application\/msword$/, "doc"],
  [/^application\/pdf$/, "pdf"], [/^application\/(?:zip|x-zip-compressed)$/, "zip"], [/^application\/zstd$/, "zst"],
  [/^application\/vnd\.android\.package-archive$/, "apk"], [/^application\/vnd\.debian\.binary-package$/, "deb"],
  [/^application\/(?:vnd\.microsoft\.portable-executable|x-msdownload)$/, "exe"], [/^application\/vnd\.ms-cab-compressed$/, "cab"],
  [/^application\/vnd\.ms-excel$/, "xls"], [/^application\/vnd\.ms-powerpoint$/, "ppt"],
  [/^application\/vnd\.openxmlformats-officedocument\.wordprocessingml\..+/, "docx"],
  [/^application\/vnd\.openxmlformats-officedocument\.spreadsheetml\..+/, "xlsx"],
  [/^application\/vnd\.openxmlformats-officedocument\.presentationml\..+/, "pptx"],
  [/^application\/vnd\.openxmlformats-officedocument\..+/, "docx pptx xlsx"],
  [/^application\/(?:vnd\.rar|x-rar-compressed)$/, "rar"], [/^application\/x-7z-compressed$/, "7z"], [/^application\/x-apple-diskimage$/, "dmg"],
  [/^application\/x-bittorrent$/, "torrent"], [/^application\/x-bzip2$/, "bz2"], [/^application\/x-iso9660-image$/, "iso"], [/^application\/x-msi$/, "msi"],
  [/^application\/x-rpm$/, "rpm"], [/^application\/x-tar$/, "tar"], [/^application\/x-xz$/, "xz"]
];
function fileExtension(name) { return /\.([a-z0-9]{1,8})$/i.exec(name)?.[1].toLowerCase() || ""; }
// The name the browser has given the file decides. Chrome has none yet when it announces the
// download: the address the file comes from stands in for it, then the one before its redirects
// unless the answer is a web page, then the media type. An address that ends in no common file
// type (a script's) says nothing.
function takeoverFile(item) {
  const listed = takeoverRules.extensions ? new Set(takeoverRules.extensions) : TAKEOVER_EXTENSIONS;
  const named = fileExtension(String(item.filename || "").split(/[\\/]/).pop());
  if (named) return listed.has(named);
  const type = String(item.mime || "").split(";", 1)[0].trim().toLowerCase();
  for (const url of type === "text/html" ? [item.finalUrl || item.url] : [item.finalUrl, item.url]) {
    const ending = fileExtension(pathFilename(url || ""));
    if (listed.has(ending)) return true;
    if (TAKEOVER_EXTENSIONS.has(ending)) return false;
  }
  return TAKEOVER_TYPES.find(([pattern]) => pattern.test(type))?.[1].split(" ").every(extension => listed.has(extension)) === true;
}
// The user names a site by its page or by the server of its files, so the page that started the
// download counts as well as the addresses it went through.
function takeoverExcluded(item) {
  const hosts = [item.referrer, item.url, item.finalUrl].map(url => (urlHost(url) || "").replace(/^\[|\]$|\.$/g, "")).filter(Boolean);
  return takeoverRules.hosts.some(site => hosts.some(host => sameOrParentHost(host, site)));
}
function takeoverCandidate(item) {
  if (!item || item.incognito || item.byExtensionId || item.state !== "in_progress" || !safeUrl(item.finalUrl || item.url)) return false;
  // The app can only ask for an address, which gives another answer than the form that was sent to it.
  return !postedAddresses.has(item.url) && !postedAddresses.has(item.finalUrl) && takeoverFile(item) && !takeoverExcluded(item);
}
// A takeover candidate is never incognito and a DownloadItem names no tab, so its cookie store
// cannot be read from a tab as `currentCookieStore` does. Firefox names the store of a download
// (`cookieStoreId`); in Chrome it is the one store that holds the browser's regular (non-incognito)
// tabs: tabs.query takes no `incognito` filter, so every tab is listed and the tab's own flag
// decides, and a store counts only when the store list names one of those tabs in it. Anything but
// exactly one such store (no regular tab open, several regular stores, no store list) is
// unverifiable and throws.
function consentError(message) {
  const error = new Error(message);
  error.code = "SSD-EXT-001";
  return error;
}
async function regularCookieStore() {
  if (typeof api.cookies?.getAllCookieStores !== "function" || !api.tabs?.query) throw consentError(t("takeoverStoreUnverifiable"));
  const regular = new Set((await invoke(api.tabs, "query", {})).filter(tab => tab?.incognito === false).map(tab => tab.id).filter(Number.isInteger));
  const stores = (await invoke(api.cookies, "getAllCookieStores")).filter(store => typeof store?.id === "string" && store.id
    && Array.isArray(store.tabIds) && store.tabIds.some(id => regular.has(id)));
  if (stores.length !== 1) throw consentError(t("takeoverStoreUnverifiable"));
  return stores[0].id;
}
// Whether the page that started a download is on the site of its address.
async function sameSiteDownload(target, page, jar, storeId) {
  if (isFirefoxRuntime) return firefoxSameSite(target, page, storeId);
  // Two hosts share a site when one is below the other or when a cookie of the download's host
  // covers the page's too: no cookie covers a public suffix.
  const from = new URL(page);
  if (inSite(target, page) || inSite(page, target) || (from.protocol === new URL(target).protocol
    && jar.some(cookie => cookie?.hostOnly === false && cookieMatchesTarget(cookie, target) && sameOrParentHost(from.hostname, String(cookie.domain).replace(/^\./, "").toLowerCase())))) return true;
  // Chrome names a site only for a tab: any that is on a site of both hosts proves it. The tab has to be
  // on a host below the site's own, because a hosting domain (a public suffix) is the site of its own
  // page and of none below it.
  if (typeof api.cookies.getPartitionKey !== "function") return false;
  for (const tab of await invoke(api.tabs, "query", {})) {
    const answer = await invoke(api.cookies, "getPartitionKey", { tabId: tab.id, frameId: 0 }).catch(() => null);
    const site = partitionSite(answer?.partitionKey);
    if (inSite(tab.url, site) && new URL(tab.url).hostname !== new URL(site).hostname && inSite(page, site) && inSite(target, site)) return true;
  }
  return false;
}
// The cookies a takeover hands over, or null when the download's page has no recorded consent.
// The page is the download's referrer and only its site counts: a download without a referrer
// carries no cookies, because the page that starts a download controls whether it has one and a
// page without consent must not be able to make the app replay a request with another site's
// cookies. The consent rules are sessionMetadata's: the permission and the site's scope come
// first and a site without consent never touches the cookie API; a granted site whose store or
// cookies cannot be verified throws, so the caller keeps the download in the browser instead of
// exporting nothing. A top-level download has no embedding context, so only unpartitioned cookies
// are read. The app attaches cookies only to requests on the origin of the address it is given,
// so the first address of a redirect chain, which is all Chrome reports besides the final one, is
// a cookie target only when it shares that origin. The browser keeps SameSite=Strict cookies from
// a download that another site's page started, so they are left out there (`sameSiteDownload`).
async function takeoverCookies(item, address) {
  const site = siteOf(item.referrer);
  const scopes = site ? await recordedConsent(site) : null;
  if (!scopes) return null;
  const storeId = item.cookieStoreId || await regularCookieStore();
  if (!hasSessionConsent(scopes, site, storeId)) throw consentError(t("takeoverSessionWrongStore"));
  const first = safeUrl(item.url);
  const chain = first && first.origin === new URL(address).origin ? [{ url: first.href }] : [];
  const cookies = new Map();
  for (const target of cookieTargets({ url: address, requestChain: chain })) {
    const jar = await invoke(api.cookies, "getAll", { url: target, storeId });
    let own;
    for (const cookie of jar) {
      if (cookie?.storeId !== storeId || cookie.partitionKey || !cookieMatchesTarget(cookie, target)) continue;
      if (cookie.sameSite === "strict" && !(own ??= await sameSiteDownload(target, site, jar, storeId))) continue;
      const value = scopedCookie(cookie, storeId, null);
      cookies.set(cookieKey(value), value);
      if (cookies.size > 500) throw consentError(t("cookieLimit"));
    }
  }
  return [...cookies.values()];
}
async function takeOverDownload(item) {
  // A download that wakes a suspended worker is judged by the stored switch, not its default.
  await sessionReady;
  if (!detectionEnabled || !takeoverCandidate(item)) return;
  const state = await refreshCapabilities();
  // The answer may have brought other lists than the kept ones.
  if (state.status !== "ready" || state.browserTakeover !== true || !modeAllows("file") || !takeoverCandidate(item)) return;
  const address = safeUrl(item.finalUrl || item.url).href, original = safeUrl(item.url)?.href;
  const host = urlHost(address);
  const refused = (code, detail) => { logEvent("ext.takeover.refused", { level: "warn", outcome: "failed", code, host, detail }); };
  const failed = error => refused(error?.code, String(error?.message || error).slice(0, 300));
  // Whatever keeps the download in the browser is known before the download is touched.
  let cookies;
  try { cookies = await takeoverCookies(item, address); } catch (error) { failed(error); return; }
  const referer = safeUrl(item.referrer || "")?.href || null;
  // No request header travels besides the referrer: a DownloadItem names neither its request nor
  // its tab, and a navigation download is outside the capture filter, so no observed header can
  // be tied to it.
  const request = { url: address, kind: "file", headers: {}, referer, page_url: referer, playlist: false,
    container: null, filename: fileName(String(item.filename || "").split(/[\\/]/).pop()),
    request_id: crypto.randomUUID() };
  // A signed final address stops working after a while; the one the site linked gives a new one.
  if (original && original !== address) request.original_url = original;
  if (cookies?.length) request.session_cookies = cookies;
  const offer = { downloadId: item.id, startTime: item.startTime, requestId: request.request_id, host };
  try { await changeCopies("takeoverOffers", list => [...list, offer].slice(-TAKEOVER_LIMIT)); } catch (_) { return; }
  if (!await claimBrowserCopy(item.id)) { await dropOffer(offer); return; }
  let accepted = false, asked = false;
  try {
    const response = await sendNative({ type: "add", request });
    accepted = response.ok;
    // A desktop that asks the user first names the request alone, and no job.
    asked = typeof response.result?.request_id === "string" && !response.result.job_ids?.length;
    if (!accepted) refused(replyCode(response) || undefined);
  } catch (error) { failed(error); }
  if (accepted) {
    logEvent("ext.takeover.ok", { level: "info", outcome: "ok", host });
    noteHandoff();
    if (state.addStatus === true) await holdBrowserCopy(item, request.request_id, host, asked);
    else await discardBrowserCopy(item.id);
  } else if (!isFirefoxRuntime) {
    try { await invoke(api.downloads, "resume", item.id); } catch (_) {}
  }
  await dropOffer(offer);
}
// Only a download that still runs is handed over: one that has finished, or that the user
// cancelled or paused meanwhile, is the browser's.
async function claimBrowserCopy(downloadId) {
  try {
    const [item] = await invoke(api.downloads, "search", { id: downloadId });
    if (item?.state !== "in_progress" || item.paused === true) return false;
    if (!isFirefoxRuntime) await invoke(api.downloads, "pause", downloadId);
    return true;
  } catch (_) { return false; }
}
async function discardBrowserCopy(downloadId) {
  try { await invoke(api.downloads, "cancel", downloadId); await invoke(api.downloads, "erase", { id: downloadId }); } catch (_) {}
}

// The browser copies that wait for the desktop's job to receive the file, as
// { downloadId, startTime, requestId, host } in storage.local, with `asked` when the desktop asks the
// user about the download first: true until the user has answered, then false; oldest first and at most
// TAKEOVER_LIMIT, the most request ids one `add_status` question may carry: a worker restart finds
// them again, and the one that falls off the end stays in the browser as it is. A copy waits as
// long as its job does (queued, scheduled, held, paused). Chrome cancels its paused downloads when
// it quits normally, so only a crash leaves a copy to find again after a browser restart. Firefox
// numbers its downloads anew in every session: the start time tells the copy from another download.
const TAKEOVER_LIMIT = 100;
const TAKEOVER_ALARM = "ssdownload-takeover-poll";
const TAKEOVER_POLL_FIRST = 2000;
const TAKEOVER_POLL_MAX = 30000;
let takeoverQueue = Promise.resolve();
let takeoverTimer = null;
let takeoverDelay = TAKEOVER_POLL_MAX;
let takeoverRunning = null;
function validTakeover(entry) {
  return Number.isInteger(entry?.downloadId) && typeof entry.requestId === "string" && entry.requestId.length > 0 && entry.requestId.length <= 128;
}
// Reads, changes and writes a stored list of copies in turn: two takeovers or a poll never overwrite
// each other. `change` returns the list unchanged to leave the stored one alone.
function changeCopies(key, change) {
  const run = takeoverQueue.then(async () => {
    const saved = await invoke(api.storage.local, "get", { [key]: [] });
    const list = (Array.isArray(saved[key]) ? saved[key] : []).filter(validTakeover);
    const next = change(list);
    if (next !== list) await invoke(api.storage.local, "set", { [key]: next });
    return next;
  });
  takeoverQueue = run.catch(() => {});
  return run;
}
function updateTakeovers(change) { return changeCopies("takeovers", change); }
function releaseTakeover(downloadId) {
  return updateTakeovers(list => list.some(entry => entry.downloadId === downloadId) ? list.filter(entry => entry.downloadId !== downloadId) : list);
}
// Keeps the browser copy of a download the desktop accepted until its job has the file.
async function holdBrowserCopy({ id: downloadId, startTime }, requestId, host, asked = false) {
  try {
    await rememberTakeover({ downloadId, startTime, requestId, host, ...(asked ? { asked } : {}) });
  } catch (_) {
    // Nothing would remember a paused copy, and the job has not received the file yet.
    if (!isFirefoxRuntime) await invoke(api.downloads, "resume", downloadId).catch(() => {});
    return;
  }
  wakeTakeovers();
}
function rememberTakeover(copy) {
  return updateTakeovers(list => [...list.filter(entry => entry.downloadId !== copy.downloadId), copy].slice(-TAKEOVER_LIMIT));
}
function dropOffer({ requestId }) {
  return changeCopies("takeoverOffers", list => list.filter(entry => entry.requestId !== requestId)).catch(() => {});
}
// The copies whose worker stopped before the desktop answered (`takeoverOffers`, the entries of
// `takeovers`). One whose job the desktop knows waits for it like the others; any other goes on in
// the browser, also when the desktop cannot be asked: a file that arrives twice is better than none.
async function settleOffers() {
  const offers = await changeCopies("takeoverOffers", list => list);
  if (!offers.length) return;
  let answers = [];
  try {
    const response = await sendNative({ type: "add_status", request_ids: offers.map(offer => offer.requestId) });
    if (response.ok === true && Array.isArray(response.result?.add_status)) answers = response.result.add_status;
  } catch (_) {}
  for (const offer of offers) {
    const answer = answers.find(status => status?.request_id === offer.requestId);
    try {
      if (answer?.found === true) await rememberTakeover(typeof answer.state === "string" ? offer : { ...offer, asked: true });
      else if (!isFirefoxRuntime && await browserCopyHeld(offer)) await invoke(api.downloads, "resume", offer.downloadId);
    } catch (_) {}
    await dropOffer(offer);
  }
}
// Whether the browser's copy is still as this extension left it, paused in Chrome and running in
// Firefox: a copy that is gone, finished, cancelled, or resumed or paused by the user is theirs
// now. A paused copy whose connection the server closed meanwhile is interrupted but resumable,
// and still ours. An entry without a start time comes from version 1.12.1 or earlier, which paused
// the copy in Firefox as well. Chrome gives a number once; in Firefox it may name another download
// by now, so the server has to agree.
async function browserCopyHeld({ downloadId, startTime, host }) {
  try {
    const [item] = await invoke(api.downloads, "search", { id: downloadId });
    if (!item || (startTime ? item.startTime !== startTime : isFirefoxRuntime && urlHost(item.url) !== host)) return false;
    if (isFirefoxRuntime && startTime) return item.state === "in_progress";
    return ((item.state === "in_progress" && item.paused === true) || (item.state === "interrupted" && item.canResume === true));
  } catch (_) { return true; }
}
// What the desktop's answer for one copy means for the browser's copy: "wait" for an answer
// that is missing or unreadable, while the user is asked and for a job that has not received a
// byte yet; "forget" for a job the user removed, which they may have cancelled on purpose; "erase"
// once the job receives the file or has it; "resume" for a job that failed or waits for a new
// address, whatever it had received, and for a download the user was `asked` about that the desktop
// no longer knows: it forgets an open question, and the choice of a download in its list, when it closes.
function takeoverVerdict(status, asked) {
  if (typeof status?.found !== "boolean") return "wait";
  if (!status.found) return asked ? "resume" : "forget";
  if (status.state === "cancelled") return "forget";
  if (status.state === "failed" || status.state === "awaiting_source") return "resume";
  return status.received === true || status.state === "completed" ? "erase" : "wait";
}
async function noticeTakeoverReturned() {
  try {
    const [tab] = await invoke(api.tabs, "query", { active: true, lastFocusedWindow: true });
    notifyTab(tab?.id, t("takeoverReturned"));
  } catch (_) {}
}
// The browser's copy is erased or resumed before its entry is dropped, so a worker that stops in
// between finds the entry again and decides the same way.
async function settleTakeover(entry, status) {
  const verdict = takeoverVerdict(status, entry.asked !== undefined);
  if (verdict === "wait") {
    // A state is a job's: the user has answered, and a closed desktop keeps that job.
    if (entry.asked && typeof status?.state === "string") {
      await updateTakeovers(list => list.map(known => known.requestId === entry.requestId ? { ...known, asked: false } : known));
    }
    return;
  }
  // Without its start time a copy in Firefox is not certain enough to be deleted.
  const certain = !isFirefoxRuntime || !!entry.startTime;
  if (verdict === "erase" && certain) await discardBrowserCopy(entry.downloadId);
  if (verdict === "resume") {
    try {
      if (!isFirefoxRuntime || !certain) await invoke(api.downloads, "resume", entry.downloadId);
      logEvent("ext.takeover.returned", { level: "warn", outcome: "failed", code: status.error_code, host: entry.host, detail: `state=${status.state ?? "unconfirmed"}` });
      await noticeTakeoverReturned();
    } catch (_) {}
  }
  await releaseTakeover(entry.downloadId);
}
// One pass over the waiting copies: a copy that is not as it was left any more is dropped, and
// the desktop is asked about all the others in one question. Resolves to how many still wait and
// whether the desktop could not be asked.
async function checkTakeovers() {
  const held = [];
  for (const entry of await updateTakeovers(list => list)) {
    try {
      if (await browserCopyHeld(entry)) held.push(entry);
      else await releaseTakeover(entry.downloadId);
    } catch (_) {}
  }
  let answers = null, closed = false;
  if (held.length) {
    try {
      const response = await sendNative({ type: "add_status", request_ids: held.map(entry => entry.requestId) });
      if (response.ok === true && Array.isArray(response.result?.add_status)) answers = response.result.add_status;
      closed = response.ok !== true && replyCode(response) === "SSD-BRG-005";
    } catch (_) {}
    for (const entry of held) {
      // A closed desktop keeps its jobs, but no window still asks about this download.
      const status = closed && entry.asked ? { found: false } : answers?.find(answer => answer?.request_id === entry.requestId);
      try { await settleTakeover(entry, status); } catch (_) {}
    }
  }
  return { waiting: (await updateTakeovers(list => list)).length, unreachable: held.length > 0 && answers === null };
}
function scheduleTakeoverCheck() {
  if (takeoverTimer !== null) clearTimeout(takeoverTimer);
  takeoverTimer = setTimeout(() => { takeoverTimer = null; runTakeoverCheck().catch(() => {}); }, takeoverDelay);
}
// The alarm outlives the worker and wakes it every 30 seconds while a copy waits; the timer
// answers sooner while the worker is alive, with a delay that starts at 2 seconds for a copy
// that was just handed over and doubles up to the alarm's period. A worker that starts without
// a new copy, and a desktop that cannot be reached, keep to the alarm's period.
function ensureTakeoverAlarm() {
  if (!api.alarms?.create) return;
  invoke(api.alarms, "get", TAKEOVER_ALARM).catch(() => null).then(existing => {
    if (existing) return;
    try { api.alarms.create(TAKEOVER_ALARM, { periodInMinutes: TAKEOVER_POLL_MAX / 60000 }); } catch (_) {}
  });
}
function wakeTakeovers() {
  takeoverDelay = TAKEOVER_POLL_FIRST;
  scheduleTakeoverCheck();
  ensureTakeoverAlarm();
}
function runTakeoverCheck() {
  if (takeoverRunning) return takeoverRunning;
  takeoverRunning = (async () => {
    await sessionReady;
    let waiting = 1;
    let unreachable = false;
    try { ({ waiting, unreachable } = await checkTakeovers()); } catch (_) {}
    if (waiting > 0) {
      takeoverDelay = unreachable ? TAKEOVER_POLL_MAX : Math.min(takeoverDelay * 2, TAKEOVER_POLL_MAX);
      scheduleTakeoverCheck();
      ensureTakeoverAlarm();
    } else if (api.alarms?.clear) {
      invoke(api.alarms, "clear", TAKEOVER_ALARM).catch(() => {});
    }
  })().finally(() => { takeoverRunning = null; });
  return takeoverRunning;
}
if (api.downloads?.onCreated) api.downloads.onCreated.addListener(item => { takeOverDownload(item).catch(() => {}); });
// A worker that starts with copies still waiting (after an idle suspension or a browser restart)
// asks about them once; a pass that the alarm started at the same time is the same pass.
sessionReady.then(settleOffers).then(() => updateTakeovers(list => list)).then(list => { if (list.length) return runTakeoverCheck(); }).catch(() => {});
