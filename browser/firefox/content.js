"use strict";

const extensionApi = globalThis.browser || chrome;
// Every user-visible text goes through i18n.js (the first content script). The language is the
// desktop app's, stored by the service worker and followed live from storage below.
const { t } = SSDownloadI18n;
// An update or a removal of the extension leaves this script behind in every page that stays
// open: the API loses its ID and `sendMessage` throws. Failures of a message that was sent are
// handled per call site.
const extensionId = extensionApi.runtime?.id;
function extensionGone() {
  try { return extensionApi.runtime?.id !== extensionId; } catch (_) { return true; }
}
function sendToExtension(message) {
  try {
    return extensionApi.runtime.sendMessage(message);
  } catch (_) {
    retire();
    return undefined;
  }
}
// The one end of a script without its extension: it scans and watches nothing any more and gives
// the page its own functions back. A drawn tile stays, because pressing it is how the user
// learns that the page needs a reload; then the tiles and the last listeners go too.
let retired = false;
function retire() {
  if (retired) return;
  retired = true;
  detectionOn = false;
  observerControl();
  clearInterval(scanInterval);
  clearTimeout(scanTimer);
  for (const observer of pageObservers) observer.disconnect();
}
function sayReload() {
  retire();
  overlayEnabled = false;
  updateOverlays();
  sizeChanges?.disconnect();
  for (const [target, type, listener] of pageListeners) target.removeEventListener(type, listener, true);
  showPageStatus(t("pageReloadNeeded"), true);
}
// `document.open()` removes every listener of the document and the window while this script and
// its observers go on. All of them are therefore registered through this list, and again when the
// document has another root; adding one twice changes nothing.
const pageListeners = [];
function listen(target, type, listener) {
  pageListeners.push([target, type, listener]);
  target.addEventListener(type, listener, true);
}
let pageRoot = document.documentElement;
function followDocument() {
  if (document.documentElement === pageRoot) return;
  pageRoot = document.documentElement;
  for (const [target, type, listener] of pageListeners) target.addEventListener(type, listener, true);
  observerControl();
}
// The in-page observer listens through `window`; the helper is defined here so the
// background message handler can reach it too, and it stays a no-op wherever the page
// exposes no `postMessage`, never an exception. The token ties the controls to this
// document's observer. The page can read it, so it authenticates nothing, and every document
// makes its own: one value on several sites would let them recognise the same browser.
const observerToken = `observer-${Math.random()}`;
function observerControl() {
  try {
    document.documentElement?.setAttribute?.("data-ssdownload-observer-token", observerToken);
    if (typeof window === "undefined" || typeof window.postMessage !== "function") return;
    window.postMessage({ channel: "ssdownload-observer-control", enabled: observing(), token: observerToken }, "*");
  } catch (_) {}
}
let scanTimer = 0;
let scanInterval = 0;
const pageObservers = [];
let lastScan = "";
const playerIds = new WeakMap();
let playerSequence = 0;
const documentId = `${Date.now()}-${Math.random()}`;
// The in-page observer announces its capabilities once per document; the content script
// keeps that report for `reportAgain`.
let observationCapabilities = null;
const overlays = new Map();
let overlayEnabled = false;
// The stored switch. While it is off the periodic and mutation-driven scans stop: the worker
// would discard their reports, and walking the document every 1.5 s would be pure cost.
let detectionOn = true;
// The site the user sees and hides is the tab's. The worker names it, because a frame of
// another host knows only its own.
let siteHost = location.hostname;
// The hosts whose pages show no button; null until the stored list has been read.
let hiddenHosts = null;
// Whether a private tab hid this site. Only the worker knows; until it has answered, a private tab shows no button.
const inPrivateTab = extensionApi.extension?.inIncognitoContext === true;
let hiddenInPrivate = inPrivateTab;
// The stored switches are read and detection is on. A site without the button is observed as well.
function observing() { return detectionOn && hiddenHosts !== null; }
function applySwitches() { overlayEnabled = observing() && !hiddenInPrivate && !hiddenHosts.includes(siteHost); }
let usageModes = null;
// Page-level entries are the desktop's to grant, never this document's to assume: without
// the negotiated capability the page tile is not drawn and no page handoff is submitted,
// exactly like the context menu that is not registered without it.
let siteEntries = false;
let observeLimitSent = false;
// null until the worker has answered once; the tile title then says the desktop is unverified.
let usageModeError = null;
function usageModeTitle() { return usageModeError === null ? t("capabilitiesNotVerified") : usageModeError; }
let mediaRoots = [document];
// A player that loops, stays muted and started without the user asking is a preview or an
// ad on any site; the report carries those three facts so the background can decide. The
// own-tile shield keeps these phases from the page, so they are named once and the shield
// notes the same gesture where it stands in for this listener.
const USER_GESTURE_EVENTS = ["pointerdown", "keydown", "touchstart"];
let lastUserGestureAt = 0;
function noteUserGesture() { lastUserGestureAt = Date.now(); }
for (const event of USER_GESTURE_EVENTS) listen(document, event, noteUserGesture);
const observedMediaRoots = new WeakSet();
function refreshMediaRoots() {
  const roots = [document];
  // querySelectorAll does not cross open shadow roots. Closed roots remain inaccessible.
  for (let index=0; index<roots.length; index++) {
    const root=roots[index];
    // A form answers with its own control of that name, or a list of them.
    for (const host of root.querySelectorAll("*")) if(host.shadowRoot?.nodeType===11) roots.push(host.shadowRoot);
    if(root!==document && !observedMediaRoots.has(root)) {
      observedMediaRoots.add(root);
      root.addEventListener("play",()=>report("play"),true);
      root.addEventListener("loadstart",scheduleScan,true);
      root.addEventListener("loadedmetadata",scheduleScan,true);
      root.addEventListener("encrypted",()=>report("drm"),true);
    }
  }
  mediaRoots=roots;
}
function queryMediaRoots(selector) {
  return mediaRoots.flatMap(root=>[...root.querySelectorAll(selector)]);
}
// A player is not always an element: a JS player mounted into a container, an embed
// iframe or a player library script renders the video without ever creating a media
// element of its own. Those signals are reported in the same scan so the background can
// still offer the document (and every embed address) as a candidate; a page with none
// of them reports nothing extra.
const PLAYER_SIGNAL_PATTERN = /(?:^|[/.&?=_-])(?:player|jwplayer|hls|dplayer|plyr|videojs|preroll|embed|movie|video)(?:[/.&?=_-]|$)/i;
const PLAYER_CONTAINER_SELECTOR = '[id*="player" i],[class*="player" i],[id*="video" i],[class*="video" i],[id*="movie" i],[class*="movie" i]';
// The names ad scripts give their boxes, as whole words: "download-container" and "lead-wrapper"
// end in the same letters.
const AD_BOX_NAME = /(?:^|[\s_-])(?:ad-container|ad-slot|ad-wrapper|ima-slot|video-ads|vjs-ad)(?:$|[\s_-])|(?:^|\s)videoAdUi/i;
// VPAID, the interface of video advertisements, in the name of the box an advertisement runs in.
const AD_INTERFACE_SELECTOR = '[id^="vpaid" i], [id*="-vpaid" i], [id*="_vpaid" i]';
const AD_ADDRESS = /(?:^|[/?&._-])(?:doubleclick|adserver|advertisement|dclk_video_ads|web_video_ads|2mdn|googlesyndication|imasdk)(?:[/?&._=-]|$)/i;
function isAdBox(node) {
  return AD_BOX_NAME.test(`${node.id || ""} ${typeof node.className === "string" ? node.className : ""}`);
}
function hostNamesAds(address) {
  return AD_ADDRESS.test(String(address).split("/", 3).join("/"));
}
// The host alone tells an ad server: the path of any site can hold the same words. On a site whose own host holds
// them they say nothing, neither about its files nor about the players in its frames.
function onAdServer(address) {
  const site = topLevelDocument() ? location.origin : location.ancestorOrigins ? [...location.ancestorOrigins].at(-1) : window.parent === window.top ? document.referrer : "";
  return hostNamesAds(address) && !hostNamesAds(site);
}
// A document in a frame below an ad server's shows what that server chose, whatever its own address is.
// A browser that names no ancestors still has the referrer: the document that holds the frame.
function inAdFrame() {
  if (topLevelDocument()) return false;
  const around = location.ancestorOrigins ? [...location.ancestorOrigins] : [document.referrer];
  return [location.origin, ...around].some(onAdServer);
}
// Two independent signs, or one that leaves no doubt: a title that says nothing but "Advertisement", which ad libraries
// give an element before it has an address, or an ad server that holds the frame or delivers the file. suspectedAd() in
// background.js decides alike.
function suspectedAd(player) {
  return player.adSignals.length >= 2 || player.adSignals.includes("ad-title") || player.adSignals.includes("ad-server");
}
function inAdBox(node) {
  if (node.closest?.('[data-ad], [data-ad-slot], [aria-label="Advertisement"], [aria-label="Reklam"]')) return true;
  for (let box = node; box; box = box.parentElement) if (isAdBox(box)) return true;
  return false;
}
// A player and what holds its document: the hosts of shadow roots and the frames whose page this document can read. An
// ad script writes its player into frames of its own inside the page's ad slot.
function withHolders(media) {
  const nodes = [];
  for (let node = media; node; node = node.getRootNode?.().host || node.ownerDocument?.defaultView?.frameElement) nodes.push(node);
  return nodes;
}
// Large enough for the smallest player, an audio bar; helper frames measure a pixel or nothing.
function roomForPlayer(width, height) {
  return width >= TILE_MIN_WIDTH && height >= TILE_MIN_AUDIO_HEIGHT;
}
function showsPlayer(node) {
  const rect = node.getBoundingClientRect?.();
  return node.checkVisibility?.() !== false && (!rect || roomForPlayer(rect.width, rect.height));
}
function collectPlayerSignals(containers = queryMediaRoots(PLAYER_CONTAINER_SELECTOR)) {
  if (inAdFrame() || (!topLevelDocument() && typeof innerWidth === "number" && typeof innerHeight === "number" && !roomForPlayer(innerWidth, innerHeight))) {
    return {embeds: [], hiddenEmbeds: [], containers: false, playerScripts: false};
  }
  const embeds = [], hiddenEmbeds = [], seen = new Set();
  for (const node of queryMediaRoots("iframe")) {
    if (embeds.length >= 4) break;
    const title = String(node.title || node.getAttribute?.("title") || "").trim().slice(0, 120);
    if (/^(?:advertisement|reklam)$/i.test(title)) continue;
    const declared = node.getAttribute?.("src") || node.src || node.getAttribute?.("data-src") || node.getAttribute?.("data-lazy-src") || "";
    const url = absoluteUrl(String(declared));
    // An unloaded placeholder (about:blank, srcdoc, javascript:) and a MediaSource
    // address name no document to resolve, so neither is an embed candidate.
    if (!url || url.startsWith("blob:") || seen.has(url) || !PLAYER_SIGNAL_PATTERN.test(url) || AD_ADDRESS.test(url)) continue;
    if (!showsPlayer(node)) {
      if (hiddenEmbeds.length < 4 && !hiddenEmbeds.includes(url)) hiddenEmbeds.push(url);
      continue;
    }
    seen.add(url);
    embeds.push({url, title});
  }
  const playerScripts = queryMediaRoots("script[src]").some(node => PLAYER_SIGNAL_PATTERN.test(absoluteUrl(String(node.src || node.getAttribute?.("src") || ""))));
  return {embeds, hiddenEmbeds, containers:containers.some(node => !isAdBox(node) && showsPlayer(node)), playerScripts};
}
function pageUrl() { return /^https?:/.test(location.href) ? location.href : /^https?:/.test(document.baseURI) ? document.baseURI : document.referrer; }
function pageTitle() {
  return document.querySelector?.('meta[property="og:title"]')?.content || document.title || "";
}
// The names the document gives its own site. A title equal to one of them names the site, not
// the content, and is never suggested as a file name.
function siteNames() {
  const names = [];
  for (const selector of ['meta[property="og:site_name"]', 'meta[name="application-name"]']) {
    const name = String(document.querySelector?.(selector)?.content || "").trim().slice(0, 120);
    if (name && !names.includes(name)) names.push(name);
  }
  return names;
}
// The error report carries this document's own markup, serialized on demand at the moment a
// handoff asks for it. The extension's own affordances are not the page, and a script or
// style body would only pad the report, so both are dropped from the copy the report is
// taken from. The capture is bounded in bytes: an oversized page is cut between two
// characters, never inside one, and the marker states the cut.
const PAGE_HTML_LIMIT = 192 * 1024;
const PAGE_HTML_TRUNCATION = "<!-- ssdownload:page-html-truncated -->";
function truncatePageHtml(value) {
  if (!value) return "";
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
function pageHtml() {
  try {
    // about:blank, a browser page and a document that answered 4xx/5xx have no page to
    // report, and neither has a frame that cannot be read: nothing is sent for them.
    if (!/^https?:/.test(location.href) || documentBlocked()) return "";
    // A copy that belongs to the page is alive: its videos play, its images load again and its custom
    // elements are constructed. In a document without a window it is markup and nothing else.
    const copy = document.implementation.createHTMLDocument("").importNode(document.documentElement, true);
    for (const node of copy.querySelectorAll("script, style, noscript, template, [data-ssdownload-tile], [data-ssdownload-status]")) node.remove();
    return truncatePageHtml(copy.outerHTML);
  } catch (_) { return ""; }
}
// The content script relays its own events to the background; sendToExtension keeps an
// invalidated context silent, every field is bounded before it leaves the page and none names it.
function sendLogEvent(event, fields) {
  try {
    const entry = { event, level: fields.level || "info", outcome: fields.outcome || "ok" };
    if (fields.code) entry.code = fields.code;
    if (fields.detail) entry.detail = String(fields.detail).replace(/[\u0000-\u001f\u007f]+/g, " ").slice(0, 200);
    const pending = sendToExtension({ channel: "ssdownload-content", event: "log", events: [entry] });
    if (pending && typeof pending.catch === "function") pending.catch(() => {});
  } catch (_) {}
}
function observeLimitFacts(list) {
  const facts = [`players=${list.length}`];
  const hidden = list.filter(player => player.visible === false && !player.active && !player.played).length;
  if (hidden) facts.push(`hidden=${hidden}`);
  const blob = list.filter(player => (player.urls || []).some(value => value.startsWith("blob:"))).length;
  if (blob) facts.push(`blobAmbiguous=${blob}`);
  if (list.every(player => player.visible === false)) facts.push("closedShadow=possible");
  facts.push("noCandidate");
  return facts.join(" ");
}
// Every source of a media element is a player with an id of its own; `element` stays with the element.
function playerIdentity(media) {
  const current = media.currentSrc || media.src || "";
  let identity = playerIds.get(media);
  if (!identity || (identity.current && current && identity.current !== current)) {
    const id = String(++playerSequence);
    identity = {id, element:identity?.element || id, current, since:Date.now()}; playerIds.set(media, identity);
  }
  if (current) identity.current = current;
  return identity;
}
// Subtitle files this document's player loaded itself, newest last (see page-observer.js),
// each with the page address and the playing video's source it was loaded for: a single-page
// site that moves to the next episode, or a second video in the document, does not get them.
const observedSubtitles = new Map();
// Chapter, thumbnail and preview tracks are WebVTT as well, but not subtitles. Their names are
// compared word by word, so a title such as "Thumbelina" stays a subtitle; "chapter" counts
// only as the last word, because episode titles carry it ("S01E01.Chapter.One.en.vtt").
const NOT_SUBTITLE_WORDS = new Set(["chapters", "thumb", "thumbs", "thumbnail", "thumbnails", "sprite", "sprites",
  "storyboard", "storyboards", "preview", "previews"]);
function notSubtitleFile(url) {
  const words = nameWords(url, /[^\p{L}]+/u);
  return words.some(word => NOT_SUBTITLE_WORDS.has(word)) || words.at(-1) === "chapter";
}
function mediaSource(media) {
  return media.currentSrc || media.src || "";
}
// The address behind a player's blob source as the player itself names it, by blob (see page-observer.js).
const playerSources = new Map();
function notePlayerSource(blob, url) {
  if (playerSources.get(blob) === url) return;
  playerSources.delete(blob);
  playerSources.set(blob, url);
  while (playerSources.size > 100) playerSources.delete(playerSources.keys().next().value);
  scheduleScan();
}
// The page can post an address itself, so one counts only when the browser requested it for this
// document. The timeline has the address a request started from, also one a service worker
// answered; the worker's network record has the one a redirect ended at. Neither has the address a
// service worker took the answer from: the browser names no tab for its requests, and its cache makes none.
async function observeSubtitle(url) {
  if (notSubtitleFile(url)) return;
  const videos = [...queryMediaRoots("video")];
  const playing = videos.find(video => video.paused === false) || (videos.length === 1 ? videos[0] : null);
  const loaded = { page: pageKey(), source: playing ? mediaSource(playing) : "" };
  if (!performance.getEntriesByName(url, "resource").length
    && (await sendToExtension({ channel: "ssdownload-content", event: "subtitle", documentId, url }))?.observed !== true) return;
  observedSubtitles.delete(url);
  observedSubtitles.set(url, loaded);
  while (observedSubtitles.size > 32) observedSubtitles.delete(observedSubtitles.keys().next().value);
}
// Language names and codes a subtitle file name carries ("film.tr.vtt", "Turkish.srt"),
// written without diacritics because file names are compared that way. Two-letter codes
// that are also common English words are left out; those that are common words in other
// languages count only as the name's last word.
const SUBTITLE_LANGUAGES = (() => {
  const languages = {
    tr:"tur turkish turkce", en:"eng english ingilizce", de:"ger deu german deutsch almanca",
    fr:"fre fra french francais fransizca", es:"spa spanish espanol ispanyolca",
    pt:"por portuguese portugues portekizce", it:"ita italian italiano italyanca",
    ru:"rus russian rusca", ar:"ara arabic arapca", ja:"jpn japanese japonca",
    ko:"kor korean korece", zh:"chi zho chinese cince", nl:"dut nld dutch nederlands",
    pl:"pol polish polski", sv:"swe swedish svenska", da:"dan danish dansk", fi:"fin finnish suomi",
    el:"gre ell greek", cs:"cze ces czech cestina", hu:"hun hungarian magyar",
    ro:"rum ron romanian romana", bg:"bul bulgarian", uk:"ukr ukrainian",
    fa:"per fas persian farsi", az:"aze azerbaijani", hi:"hin hindi",
    id:"ind indonesian", he:"heb hebrew", sr:"srp serbian", hr:"hrv croatian hrvatski"
  };
  const names = new Map();
  for (const [code, words] of Object.entries(languages)) {
    names.set(code, code);
    for (const word of words.split(" ")) names.set(word, code);
  }
  for (const word of ["it", "id", "he", "hi", "uk"]) names.delete(word);
  return names;
})();
const LAST_WORD_LANGUAGES = new Set(["de", "da", "el", "en", "es", "por", "per"]);
function fileName(url) {
  try { return decodeURIComponent(new URL(url).pathname.split("/").pop() || ""); }
  catch (_) { return ""; }
}
// The words of a file name without its extension, lowercase and without diacritics.
function nameWords(url, separator) {
  return fileName(url).toLowerCase().normalize("NFD").replace(/\p{M}+/gu, "").replace(/\u0131/g, "i")
    .replace(/\.[^.]*$/, "").split(separator).filter(Boolean);
}
// The language word nearest the file extension wins: "subtitles01.eng.vtt" is English. A word
// joined to digits ("24hr", "x264") names no language.
function addressLanguage(url) {
  const words = nameWords(url, /[^\p{L}\p{N}]+/u);
  for (let index = words.length - 1; index >= 0; index--) {
    const code = SUBTITLE_LANGUAGES.get(words[index]);
    if (code && (index === words.length - 1 || !LAST_WORD_LANGUAGES.has(words[index]))) return code;
  }
  return "";
}
function playerTracks(media, playerId) {
  const tracks=[];
  for (const track of [...media.querySelectorAll("track[src]")].slice(0,32)) {
    const url=absoluteUrl(track.src || track.getAttribute?.("src"));
    if(!url || url.length>16384) continue;
    tracks.push({url, language:String(track.srclang || track.getAttribute?.("srclang") || addressLanguage(url) || "und").slice(0,35),
      label:String(track.label || track.getAttribute?.("label") || "").slice(0,180),
      kind:String(track.kind || track.getAttribute?.("kind") || "subtitles").slice(0,32),
      isDefault:track.default === true || track.hasAttribute?.("default") === true, playerId});
  }
  if (media.tagName === "VIDEO") {
    for (const [url, loaded] of observedSubtitles) {
      if (tracks.length >= 32 || tracks.some(track => track.url === url) || loaded.page !== pageKey()
        || (loaded.source && loaded.source !== mediaSource(media))) continue;
      // The app keeps a label within 200 bytes.
      tracks.push({url, language:addressLanguage(url) || "und", label:fileName(url).slice(0,60), kind:"subtitles", isDefault:false, playerId});
    }
  }
  return tracks;
}
function hasSkipAdControl(media) {
  let container=media.parentElement;
  for(let depth=0;container && depth<3;depth++,container=container.parentElement) {
    // Never borrow an advert control from a different player on the page.
    if(container===document.body || container===document.documentElement || container.querySelectorAll('video,audio').length>1) break;
    for(const control of container.querySelectorAll('button,[role="button"],[data-ad-skip],[class*="skip"],.videoAdUiSkipButton')) {
      const rect=control.getBoundingClientRect();
      if(rect.width<=0 || rect.height<=0 || control.checkVisibility?.()===false) continue;
      const text=`${control.textContent||""} ${control.getAttribute("aria-label")||""}`.slice(0,180);
      if(/reklam(?:ı|i|ları|lari)?\s*(?:geç|atla)|skip\s+(?:this\s+)?ads?\b/i.test(text)) return true;
    }
  }
  return false;
}

// The smallest player a tile is drawn on: an audio control is a thin bar, a video shows a picture.
const TILE_MIN_WIDTH = 100;
const TILE_MIN_AUDIO_HEIGHT = 24;
const TILE_MIN_VIDEO_HEIGHT = 60;
// With video off in the desktop, every player's tile hands over its sound.
function audioOnlyMode() {
  return !!usageModes && !usageModes.video;
}
function tileFits(media, rect) {
  const audio = media.tagName === "AUDIO" || audioOnlyMode();
  return rect.width >= TILE_MIN_WIDTH && rect.height >= (audio ? TILE_MIN_AUDIO_HEIGHT : TILE_MIN_VIDEO_HEIGHT);
}

// Whether two elements share at least half of the larger one's box. A small seek-bar preview below an advertisement does not.
function samePlace(one, other) {
  const a = one.getBoundingClientRect(), b = other.getBoundingClientRect();
  const width = Math.min(a.right, b.right) - Math.max(a.left, b.left), height = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
  return width > 0 && height > 0 && width * height * 2 >= Math.max(a.width * a.height, b.width * b.height);
}

// What the last scan found. Repaints and scroll frames read it: only a scan searches the document.
let scanned = { media: [], players: [], signals: null, containers: [] };
function players(found = queryMediaRoots("video, audio")) {
  const adFrame = inAdFrame();
  const list = found.map(media => {
    const current = media.currentSrc || media.src || "";
    const identity=playerIdentity(media);
    const rect = media.getBoundingClientRect?.();
    const rawTitle = String(media.getAttribute("title") || "").trim();
    const description = `${media.id || ""} ${media.className || ""} ${media.getAttribute("aria-label") || ""}`;
    const link=media.closest?.('a[href]');
    let promotionalLink=false;
    try { promotionalLink=!!link && (/sponsored/i.test(link.rel) || (/nofollow/i.test(link.rel) && link.target==="_blank" && new URL(link.href).origin!==new URL(pageUrl()).origin)); } catch (_) {}
    const adSignals=[];
    if (/(?:^|[\s_-])(ad|advert|advertisement|reklam)(?:$|[\s_-])/i.test(description)) adSignals.push("player-identity");
    if (/^(?:ad|advert|advertisement|reklam)$/i.test(rawTitle)) adSignals.push("ad-title");
    const holders=withHolders(media);
    if (holders.some(inAdBox)) adSignals.push("ad-container");
    if (holders.some(node=>node.closest?.(AD_INTERFACE_SELECTOR))) adSignals.push("ad-interface");
    if (AD_ADDRESS.test(current)) adSignals.push("request-host");
    if (promotionalLink) adSignals.push("promotional-link");
    if (media.autoplay && media.loop && (media.muted || media.defaultMuted)) adSignals.push("playback-pattern");
    if (hasSkipAdControl(media)) adSignals.push("skip-control");
    if (adFrame || onAdServer(current)) adSignals.push("ad-server");
    const elementTitle=media.getAttribute("title") || media.getAttribute("data-title") || "";
    // Media under `visibility: hidden` (a seek-bar preview the player keeps loaded) is laid out
    // but not shown, which checkVisibility() without options does not see.
    const concealed=media.checkVisibility?.()!==false && media.checkVisibility?.({visibilityProperty:true})===false;
    return {id:identity.id, element:identity.element, urls:[current, ...[...media.querySelectorAll("source[src]")].map(s=>s.src)].map(absoluteUrl).filter(Boolean),
      source:playerSources.get(current) || "",
      title:elementTitle || pageTitle(), explicitTitle:!!elementTitle, titleSource:elementTitle?"element":"page",
      poster:media.poster || "", active:media.paused === false, played:media.currentTime>0 || media.readyState>=2,
      visible:!rect || (tileFits(media, rect) && media.checkVisibility?.()!==false), concealed,
      since:identity.since, duration:Number.isFinite(media.duration)?media.duration:null,
      loop:media.loop===true, muted:media.muted===true || media.volume===0,
      userActivated:Date.now()-lastUserGestureAt<15000, adSignals,tracks:playerTracks(media,identity.id)};
  });
  // A page can hide its film while an advertisement stands in the same place, playing or paused. That film is still the
  // one the user came for.
  const adverts = found.filter((_, index) => (list[index].active || list[index].played) && list[index].visible && !list[index].concealed && suspectedAd(list[index]));
  list.forEach((player, index) => {
    if (player.concealed && player.urls.length && !suspectedAd(player) && adverts.some(advert => samePlace(advert, found[index]))) player.concealed = false;
  });
  return list;
}

// Everything the script draws stands in a host element of its own, behind a closed shadow root:
// no style, script or selector of the page reaches it. The host itself carries only important
// declarations, which no rule of the page overrides, and paints nothing: hidden, it hides its
// backdrop as well, which a page may colour, while what it holds is visible.
const HOST_CSS = "all:initial!important;position:fixed!important;inset:0 auto auto 0!important;z-index:2147483647!important;display:block!important;visibility:hidden!important";
function createSurface(marker) {
  const host = document.createElement("div");
  // A report of the page's own markup leaves the marked elements out.
  host.dataset[marker] = "";
  host.style.cssText = HOST_CSS;
  host.setAttribute("popover", "manual");
  return { host, root: host.attachShadow({ mode: "closed" }), shown: false };
}
// The browser's top layer lies above everything a page can stack, and what is shown last lies on
// top. A manual popover takes no focus and closes no popover or dialog of the page. A browser
// without popovers leaves the host at the highest `z-index`.
function showOnTop(surface) {
  try {
    if (surface.shown) surface.host.hidePopover();
    surface.host.showPopover();
  } catch (_) {}
  surface.shown = true;
}

// Feedback is its own surface: a refusal must be visible even while discovery has
// withdrawn the page's media entries, so a message is never carried by the affordance
// (whose visibility is the switch's own business). The surface is non-interactive and
// lives only for its bounded window.
let statusSurface = null;
let statusTimer = 0;
function showPageStatus(message, error) {
  const text = String(message || "").slice(0, 240);
  if (!text) return;
  statusSurface?.host.remove();
  statusSurface = createSurface("ssdownloadStatus");
  const note = document.createElement("div");
  note.setAttribute("role", error ? "alert" : "status");
  note.style.cssText = `position:fixed;left:12px;top:12px;box-sizing:border-box;max-width:calc(100vw - 24px);overflow-wrap:anywhere;visibility:visible;background:${error ? "#b42318" : "#17633d"};color:white;border:1px solid white;border-radius:6px;padding:7px 10px;font:13px sans-serif;pointer-events:none`;
  note.style.direction = SSDownloadI18n.direction();
  statusSurface.root.appendChild(note);
  // A screen reader reads nothing outside an open modal dialog.
  ([...document.querySelectorAll("dialog:modal")].at(-1) || document.documentElement).appendChild(statusSurface.host);
  showOnTop(statusSurface);
  note.textContent = text;
  clearTimeout(statusTimer);
  statusTimer = setTimeout(() => {
    statusTimer = 0;
    statusSurface?.host.remove();
    statusSurface = null;
  }, 8000);
}

// Both kinds of tile submit through one path: the gesture is the page's own report, and a
// refusal is answered on the document's status surface rather than on the tile's label. The
// request is read from the document at the moment of the gesture, inside the guard that
// answers a refusal, so nothing the tile carried can break the submission it started.
async function handOver(buildRequest) {
  report("play");
  try {
    const reply = await sendToExtension(buildRequest());
    if (retired) sayReload();
    else if (reply && reply.error) showPageStatus(String(reply.error), true);
  } catch (error) { try { showPageStatus(t("extensionConnectionFailed"), true); } catch (_) {} }
}

// The affordance is not the page's surface. A page keeps its own handlers on `window` and
// `document`, and propagation reaches them before a listener on the tile itself is ever
// called: the player opens a pop-under from the user's gesture, or it swallows the event so
// the tile never sees the click at all. These listeners are added while this script runs at
// document_start (the document executes no script of its own until this whole script has
// finished), so the shield is the first listener of the capture path: an event aimed at one
// of our tiles stops there, and the tile's own submission runs from that same point, once
// per user gesture.
//
// A tile is recognised by the identity of its host and of its controls alone (`surfaceOf`,
// `ownTiles`), so nothing the page writes (text, class, attribute) can make one of its own
// controls pass for the affordance, and nothing about the page is filtered: an event aimed
// anywhere else is dispatched exactly as the page wrote it. Of the browser's own default
// actions one is cancelled: a press on a tile does not take the keyboard focus, so the next
// key still belongs to the player.
const surfaceOf = new WeakMap();
const ownTiles = new WeakMap();
// The phases a pop-under is opened from, the activation itself, and the keys a tile acts on:
// a page handler that cancels those keys would suppress the click the browser generates.
const OWN_TILE_TYPES = ["pointerdown", "mousedown", "pointerup", "mouseup", "auxclick", "contextmenu", "click", "dblclick", "touchstart", "touchend", "keydown", "keypress", "keyup"];
const OWN_TILE_KEYS = new Set(["Enter", " "]);
const MENU_KEYS = new Set(["ArrowDown", "ArrowUp", "Home", "End", "Escape"]);

// Where the user dragged the tiles to, as fractions of the room the anchor's on-screen part
// leaves around a tile, so a tile on a box taller or wider than the window stays in view; null
// keeps them 8 px inside the anchor's top-left corner. One placement serves every player, so a
// tile moved off a site's own controls stays clear of them on the next page.
let tilePlacement = null;
// A press on a tile becomes a drag once it moves 5 px; its release then moves the tile
// instead of activating it. A release on another control than the one pressed does nothing.
let tileDrag = null;
let tileDropped = false;
let pressedControl = null;
function validPlacement(value) {
  const x = Number(value?.x), y = Number(value?.y);
  return Number.isFinite(x) && Number.isFinite(y) ? { x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)) } : null;
}
// Only the pointer that pressed the tile, as the browser delivers it, moves or drops it.
function dragPointer(event) {
  return !!tileDrag && event?.isTrusted === true && event.pointerId === tileDrag.pointerId;
}
function dragTile(event) {
  if (!dragPointer(event)) return;
  const dx = event.clientX - tileDrag.x, dy = event.clientY - tileDrag.y;
  if (!tileDrag.moved && Math.hypot(dx, dy) < 5) return;
  tileDrag.moved = true;
  const { box } = tileDrag.tile;
  box.style.right = "auto";
  box.style.left = `${Math.min(Math.max(0, tileDrag.left + dx), Math.max(0, innerWidth - (box.offsetWidth || 0)))}px`;
  box.style.top = `${Math.min(Math.max(0, tileDrag.top + dy), Math.max(0, innerHeight - (box.offsetHeight || 0)))}px`;
  event.stopImmediatePropagation();
}
function dropTile(event) {
  if (!dragPointer(event)) return;
  const drag = tileDrag;
  tileDrag = null;
  if (!drag?.moved) return;
  // A cancelled gesture (the browser took a touch for scrolling) moves nothing and is
  // followed by no click.
  if (event?.type === "pointercancel") {
    updateOverlays();
    return;
  }
  tileDropped = true;
  const { anchor, box } = drag.tile;
  if (!anchor) return;
  const room = shownPart(anchor, anchor.getBoundingClientRect());
  const spot = box.getBoundingClientRect();
  const share = (offset, space) => space > 0 ? offset / space : 0;
  tilePlacement = validPlacement({ x: share(spot.left - room.left, room.width - spot.width), y: share(spot.top - room.top, room.height - spot.height) });
  // An updated or removed extension throws here instead of rejecting.
  try { Promise.resolve(extensionApi.storage?.local?.set({ tilePlacement })).catch(() => {}); } catch (_) {}
  updateOverlays();
}

// The surface this event is aimed at, or null for the page's own events.
function ownSurface(event) {
  for (const node of event.composedPath()) if (surfaceOf.has(node)) return surfaceOf.get(node);
  return null;
}
// The closed root shows a listener outside it only the host. The control an event is for is the
// focused one for a key and for the click the browser makes of it (its `detail` is 0), and the
// one under the pointer for the rest.
function ownControl(event, { root }) {
  let node = event.type.startsWith("key") || !event.detail && event.type === "click" ? root.activeElement : root.elementFromPoint(event.clientX, event.clientY);
  while (node && !ownTiles.has(node)) node = node.parentNode;
  return node || null;
}
// After an update of the extension no control can do what it says; it says so instead.
function activate(control) {
  if (extensionGone()) sayReload();
  else ownTiles.get(control).activate();
}

// Every phase a tile is activated through is resolved here, before the page can see it. The
// phases this swallows are painted here too (a listener on the tile itself would never run
// for them) while the phases the page may keep (enter, leave, cancel) stay on the tile.
function ownTileEvent(event) {
  const surface = ownSurface(event);
  if (!surface) return;
  if (USER_GESTURE_EVENTS.includes(event.type)) noteUserGesture();
  if (event.type === "click") {
    // One submission per user gesture: the click the browser generated for a real press or a
    // keyboard activation, on a control that still offers its action.
    const control = ownControl(event, surface), pressed = pressedControl;
    pressedControl = null;
    // Assistive technology presses a control without the pointer and the focus: the control hears it itself.
    if (!control && !event.detail) return;
    if (tileDropped) tileDropped = false;
    else if (control && (!event.detail || !pressed || pressed === control) && event.isTrusted === true && event.button === 0 && overlayEnabled && !control.disabled) activate(control);
  } else if (event.type.startsWith("key")) {
    // Only the keys a tile or its menu acts on are the tile's; every other key stays the page's event.
    const control = ownControl(event, surface), inMenu = !!tileMenu?.items.includes(control);
    if (event.type === "keydown" && inMenu && event.isTrusted === true) menuKey(event, control);
    if (!OWN_TILE_KEYS.has(event.key) && !(inMenu && MENU_KEYS.has(event.key))) return;
    if (control && OWN_TILE_KEYS.has(event.key) && event.type !== "keypress") paintTile(control, event.type === "keydown" ? "pressed" : "idle");
  } else if (event.type === "pointerdown") {
    tileDropped = false;
    pressedControl = ownControl(event, surface);
    if (pressedControl) paintTile(pressedControl, "pressed");
    const { tile } = ownTiles.get(pressedControl) || {};
    if (tile && event.isTrusted === true && event.button === 0) {
      const box = tile.box.getBoundingClientRect();
      tileDrag = { tile, pointerId: event.pointerId, x: event.clientX, y: event.clientY, left: box.left, top: box.top, moved: false };
      try { pressedControl.setPointerCapture?.(event.pointerId); } catch (_) {}
    }
  }
  else if (event.type === "pointerup") { if (pressedControl) paintTile(pressedControl, "hover"); }
  else if (event.type === "mousedown") event.preventDefault();
  event.stopImmediatePropagation();
}

// A document without a window is a bare test double, never a page the extension ships to.
if (typeof window !== "undefined") {
  listen(window, "pointermove", dragTile);
  for (const type of ["pointerup", "pointercancel"]) listen(window, type, dropTile);
  for (const type of OWN_TILE_TYPES) listen(window, type, ownTileEvent);
}

// The affordance is the application icon: a blue gradient tile with the white arrow over
// the turquoise tray. Its look is inline declarations, which no content security policy of the
// page forbids, so `:hover`, `:active` and `:focus-visible` come from listeners. White on every
// face, and every focus ring, keeps the contrast WCAG AA asks for.
const TILE_FACES = {
  idle: { background: "linear-gradient(135deg,#2369E8,#123E9B)", boxShadow: "inset 0 1px 0 rgba(255,255,255,.28),0 2px 6px rgba(9,36,93,.35)", cursor: "pointer", opacity: "1" },
  hover: { background: "linear-gradient(135deg,#296DE5,#1648B0)", boxShadow: "inset 0 1px 0 rgba(255,255,255,.32),0 3px 10px rgba(9,36,93,.45)", cursor: "pointer", opacity: "1" },
  pressed: { background: "linear-gradient(135deg,#1B57CC,#0F347F)", boxShadow: "inset 0 2px 5px rgba(4,18,48,.45)", cursor: "pointer", opacity: "1" }
};
const TILE_CSS = "position:fixed;display:inline-flex;align-items:stretch;box-sizing:border-box;border:1px solid rgba(255,255,255,.55);border-radius:10px;color:#fff;font:600 13px/1.2 system-ui,sans-serif;white-space:nowrap;visibility:visible;user-select:none;-webkit-user-select:none;touch-action:none";
const BUTTON_CSS = "appearance:none;display:inline-flex;align-items:center;gap:7px;box-sizing:border-box;margin:0;padding-block:7px;padding-inline:10px 9px;border:0;border-radius:9px;background:transparent;color:inherit;font:inherit;text-align:start;outline:none;outline-offset:-4px;touch-action:none";
const SVG_NAMESPACE = "http://www.w3.org/2000/svg";
let tileSequence = 0;

// The tile's menu button and the menu's entries carry their own faces.
const TRIGGER_FACES = {
  idle: { background: "transparent", boxShadow: "none", cursor: "pointer", opacity: "1" },
  hover: { background: "rgba(255,255,255,.18)", boxShadow: "none", cursor: "pointer", opacity: "1" },
  pressed: { background: "rgba(255,255,255,.3)", boxShadow: "none", cursor: "pointer", opacity: "1" }
};
const MENU_ITEM_FACES = {
  idle: { background: "transparent", boxShadow: "none", cursor: "pointer", opacity: "1" },
  hover: { background: "#EEF3FF", boxShadow: "none", cursor: "pointer", opacity: "1" },
  pressed: { background: "#DCE6FF", boxShadow: "none", cursor: "pointer", opacity: "1" }
};
const TRIGGER_CSS = "appearance:none;display:inline-flex;align-items:center;justify-content:center;box-sizing:border-box;margin:0;padding:0 9px;border:0;border-inline-start:1px solid rgba(255,255,255,.35);border-radius:0;border-start-end-radius:9px;border-end-end-radius:9px;background:transparent;color:inherit;outline:none;outline-offset:-4px;touch-action:none";
const MENU_CSS = "position:fixed;display:flex;flex-direction:column;box-sizing:border-box;min-width:190px;padding:4px;border:1px solid rgba(15,23,42,.12);border-radius:10px;background:#fff;color:#1F2937;font:500 13px/1.2 system-ui,sans-serif;white-space:nowrap;visibility:visible;box-shadow:0 10px 28px rgba(15,23,42,.22)";
const MENU_ITEM_CSS = "appearance:none;display:block;box-sizing:border-box;width:100%;margin:0;padding:8px 12px;border:0;border-radius:7px;background:transparent;color:inherit;font:inherit;text-align:start;outline:none;outline-offset:-2px";

function paintTile(control, state) {
  const { faces, painted } = ownTiles.get(control);
  Object.assign(painted.style, faces[state]);
}

// One button of ours: the shield runs `activate` for the user's gesture. `painted` is the element
// that carries its faces, itself unless the tile's box shows them; `tile` is the one it drags.
function createControl(css, ring, { activate, faces, painted, tile }) {
  const control = document.createElement("button");
  control.type = "button";
  control.style.cssText = css;
  ownTiles.set(control, { activate, faces, painted: painted || control, tile });
  // Enter, leave and cancel are the phases the page may keep, so they stay on the tile; the
  // press, the release and the activation keys are the shield's own, and it paints them.
  const surface = painted || control;
  surface.addEventListener("pointerenter", () => paintTile(control, "hover"));
  for (const type of ["pointerleave", "pointercancel"]) surface.addEventListener(type, () => paintTile(control, "idle"));
  // An inline style cannot express `:focus-visible`, so the keyboard ring comes from the focus event.
  control.addEventListener("focus", () => { if (control.matches(":focus-visible")) control.style.outline = `2px solid ${ring}`; });
  control.addEventListener("blur", () => { paintTile(control, "idle"); control.style.outline = "none"; });
  // Reached only by the click the shield could not place.
  control.addEventListener("click", event => { if (event.isTrusted === true && overlayEnabled) activate(control); });
  paintTile(control, "idle");
  return control;
}

// The tile's own menu hides it: on this video or this page until the document goes, or on
// this site through the same stored list the popup's switch writes.
const hiddenMedia = new WeakSet();
let hiddenPage = "";
function pageKey() { return String(location.href).split("#")[0]; }
function pageHidden() { return hiddenPage !== "" && hiddenPage === pageKey(); }
async function hideOnThisSite() {
  if (inPrivateTab) {
    hiddenInPrivate = true;
    applySwitches();
    try {
      const reply = await sendToExtension({ channel: "ssdownload-content", event: "hide-site" });
      if (reply?.ok !== true) throw new Error(reply?.error);
    } catch (_) { showPageStatus(t("pageUiUpdateFailed"), true); }
    return;
  }
  // The stored list alone decides, here a moment before it is written, so the popup's switch undoes the choice.
  hiddenHosts = [...(hiddenHosts || []), siteHost];
  applySwitches();
  if (!siteHost) return;
  try {
    const saved = await extensionApi.storage.local.get({ hiddenHosts: [] });
    const hosts = new Set(Array.isArray(saved.hiddenHosts) ? saved.hiddenHosts : []);
    hosts.add(siteHost);
    await extensionApi.storage.local.set({ hiddenHosts: [...hosts].slice(-500) });
  } catch (_) { showPageStatus(t("pageUiUpdateFailed"), true); }
}
function hideChoices(media) {
  const choices = [];
  if (media) choices.push({ label: media.tagName === "AUDIO" ? t("tileHideAudio") : t("tileHideVideo"), run: () => hiddenMedia.add(media) });
  choices.push({ label: t("tileHidePage"), run: () => { hiddenPage = pageKey(); } });
  choices.push({ label: t("tileHideSite"), hint: t("tileHideSiteHint"), run: hideOnThisSite });
  return choices;
}

// The element with the keyboard focus, inside open shadow roots and our own as well.
function focusedElement() {
  let node = document.activeElement;
  for (;;) {
    const inner = node && (surfaceOf.get(node)?.root || node.shadowRoot)?.activeElement;
    if (!inner) return node;
    node = inner;
  }
}

let tileMenu = null;
// The keyboard focus goes back to where it was when the menu opened, unless it has left the menu since.
function closeTileMenu() {
  if (!tileMenu) return;
  const { tile, node, items, focusBefore } = tileMenu;
  const focused = items.includes(tile.surface.root.activeElement);
  tileMenu = null;
  node.remove();
  tile.options.setAttribute("aria-expanded", "false");
  if (focused) focusBefore?.focus?.({ preventScroll: true });
}
// Under the tile, or above it when the viewport has no room below; never past the right edge.
function placeTileMenu() {
  const box = tileMenu.tile.box.getBoundingClientRect();
  const menu = tileMenu.node;
  const width = menu.offsetWidth || 0, height = menu.offsetHeight || 0;
  const below = box.bottom + 4, above = box.top - 4 - height;
  menu.style.top = `${below + height > innerHeight && above >= 0 ? above : below}px`;
  menu.style.left = `${Math.max(0, Math.min(box.left, innerWidth - width - 8))}px`;
}
function toggleTileMenu(tile, choices) {
  const open = tileMenu?.tile === tile;
  closeTileMenu();
  if (open) return;
  const focusBefore = focusedElement();
  const node = document.createElement("div");
  node.setAttribute("role", "menu");
  node.setAttribute("aria-label", t("tileOptions"));
  node.style.cssText = MENU_CSS;
  node.style.direction = SSDownloadI18n.direction();
  const items = choices.map(choice => {
    const item = createControl(MENU_ITEM_CSS, "#1B57CC", { activate: () => { closeTileMenu(); choice.run(); updateOverlays(); }, faces: MENU_ITEM_FACES });
    item.setAttribute("role", "menuitem");
    item.setAttribute("tabindex", "-1");
    item.textContent = choice.label;
    if (choice.hint) item.title = choice.hint;
    item.addEventListener("focus", () => paintTile(item, "hover"));
    node.appendChild(item);
    return item;
  });
  tile.surface.root.appendChild(node);
  tile.options.setAttribute("aria-expanded", "true");
  tileMenu = { tile, node, items, focusBefore };
  placeTileMenu();
  items[0].focus({ preventScroll: true });
}
// The keys of a menu: the arrows go round, Escape closes it alone (a dialog or a full-screen page
// around it stays) and Tab closes it and moves on.
function menuKey(event, item) {
  const { items } = tileMenu, at = items.indexOf(item);
  const next = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: items.length - 1 }[event.key];
  if (next !== undefined) items.at(next % items.length).focus({ preventScroll: true });
  else if (event.key === "Escape" || event.key === "Tab") closeTileMenu();
  if (MENU_KEYS.has(event.key)) event.preventDefault();
}
if (typeof window !== "undefined") {
  // A press anywhere else on the page, or Escape there, closes the menu; the page keeps that event.
  listen(window, "pointerdown", event => { if (tileMenu && !ownSurface(event)) closeTileMenu(); });
  listen(window, "keydown", event => { if (tileMenu && event.key === "Escape") closeTileMenu(); });
}

// The chevron at the tile's right end opens the hide choices; the rest of the tile downloads.
function createMenuTrigger(tile, choices) {
  const trigger = createControl(TRIGGER_CSS, "#fff", { activate: () => toggleTileMenu(tile, choices()), faces: TRIGGER_FACES, tile });
  trigger.setAttribute("aria-haspopup", "menu");
  trigger.setAttribute("aria-expanded", "false");
  const chevron = document.createElementNS(SVG_NAMESPACE, "svg");
  chevron.setAttribute("viewBox", "0 0 24 24");
  chevron.setAttribute("aria-hidden", "true");
  chevron.setAttribute("focusable", "false");
  chevron.style.cssText = "width:14px;height:14px;display:block;overflow:visible";
  const path = document.createElementNS(SVG_NAMESPACE, "path");
  path.setAttribute("d", "M6 9.5l6 6 6-6");
  path.style.cssText = "fill:none;stroke:#fff;stroke-width:2.6;stroke-linecap:round;stroke-linejoin:round";
  chevron.appendChild(path);
  trigger.appendChild(chevron);
  return trigger;
}

// The tray gradient's id is unique per tile: tiles of one surface share its shadow root.
function downloadGlyph() {
  const element = name => document.createElementNS(SVG_NAMESPACE, name);
  const gradientId = `ssdownload-tray-${++tileSequence}`;
  const glyph = element("svg");
  glyph.setAttribute("viewBox", "0 0 24 24");
  glyph.setAttribute("aria-hidden", "true");
  glyph.setAttribute("focusable", "false");
  glyph.style.cssText = "width:20px;height:20px;display:block;flex:0 0 auto;overflow:visible";
  const defs = element("defs");
  const gradient = element("linearGradient");
  gradient.setAttribute("id", gradientId);
  gradient.setAttribute("gradientUnits", "userSpaceOnUse");
  gradient.setAttribute("x1", "5.4");
  gradient.setAttribute("y1", "15.5");
  gradient.setAttribute("x2", "18.6");
  gradient.setAttribute("y2", "19.9");
  for (const [offset, color] of [["0", "#27D4C1"], ["1", "#16A5B9"]]) {
    const stop = element("stop");
    stop.setAttribute("offset", offset);
    stop.setAttribute("stop-color", color);
    gradient.appendChild(stop);
  }
  defs.appendChild(gradient);
  const tray = element("path");
  tray.setAttribute("d", "M4.4 16.4a1.2 1.2 0 0 1 1.2-1.2h3.4l2.5 2.2q.5.55 1 0l2.5-2.2h3.4a1.2 1.2 0 0 1 1.2 1.2v1.8a2.2 2.2 0 0 1-2.2 2.2H6.6a2.2 2.2 0 0 1-2.2-2.2z");
  tray.style.cssText = `fill:url(#${gradientId});stroke:none`;
  const arrow = element("path");
  arrow.setAttribute("d", "M12 5.2V11.4M6.4 11 12 15.8 17.4 11");
  arrow.style.cssText = "fill:none;stroke:#fff;stroke-width:3.3;stroke-linecap:round;stroke-linejoin:round";
  const accent = element("circle");
  accent.setAttribute("cx", "16.3");
  accent.setAttribute("cy", "17.5");
  accent.setAttribute("r", "0.9");
  accent.style.cssText = "fill:#E8FFFC;stroke:none";
  glyph.appendChild(defs); glyph.appendChild(tray); glyph.appendChild(arrow); glyph.appendChild(accent);
  return glyph;
}

// Both kinds of tile are the same affordance: a box that carries the look and moves, with the
// download button (the application icon and one label) and the button of its menu side by side.
// `anchor` is the element it stands on, `surface` the host that draws it, `size` its measured size
// and `layer` the open dialog, popover or full-screen element around the anchor.
function createTile(submit, choices) {
  const box = document.createElement("div");
  box.style.cssText = TILE_CSS;
  const tile = { box, anchor: null, surface: null, layer: null, size: null, covered: false };
  tile.button = createControl(BUTTON_CSS, "#fff", { activate: submit, faces: TILE_FACES, painted: box, tile });
  tile.label = document.createElement("span");
  tile.button.appendChild(downloadGlyph());
  tile.button.appendChild(tile.label);
  tile.options = createMenuTrigger(tile, choices);
  box.appendChild(tile.button);
  box.appendChild(tile.options);
  return tile;
}
// The texts are written only when they change. The tile follows the language's writing direction,
// which a language change can flip.
function labelTile(tile, text) {
  if (tile.button.title !== usageModeTitle()) tile.button.title = usageModeTitle();
  if (tile.label.textContent === text) return;
  tile.label.textContent = text;
  tile.options.title = t("tileOptions");
  tile.options.setAttribute("aria-label", t("tileOptions"));
  tile.box.style.direction = SSDownloadI18n.direction();
  tile.size = null;
}

// A document that renders its player without a media element of its own (a JS player
// mounted into a container, a player library script, an embed iframe) keeps one
// page-level tile: the same affordance and the same click path as a media-anchored
// tile, carrying the product's own wording for a page candidate and never its address.
// It hands the document itself over, exactly like the context menu's page entry.
const TILE_MARGIN = 8;
let pageOverlay = null;
let pageFrames = [];
function drawnTiles() { return pageOverlay ? [...overlays.values(), pageOverlay] : [...overlays.values()]; }

// The parent a node is rendered in: the slot it fills, or the host of its shadow root.
function flatParent(node) { return node.assignedSlot || node.parentElement || node.getRootNode?.()?.host || null; }
// A form's control named "matches" stands in the place of the form's own function.
function matches(node, selector) { return typeof node.matches === "function" && node.matches(selector); }
// The nearest element around a node, the node included, that matches.
function closestRendered(node, selector) {
  for (let at = node; at; at = flatParent(at)) if (matches(at, selector)) return at;
  return null;
}
const TOP_LAYER = typeof HTMLElement === "function" && HTMLElement.prototype.showPopover ? "dialog:modal, :fullscreen, :popover-open" : "dialog:modal, :fullscreen";

// The ancestors that cut a player off (a carousel, a scrolling panel), with the directions they cut
// in, as the last repaint found them.
let clips = new WeakMap();
function clipsOf(node) {
  if (clips.has(node)) return clips.get(node);
  const found = [];
  let position = null;
  for (let at = flatParent(node); at && at !== document.body && at !== document.documentElement; at = flatParent(at)) {
    position ??= getComputedStyle(node).position;
    const style = getComputedStyle(at);
    // A box placed absolutely or fixed leaves every ancestor up to the one that holds it.
    const holds = style.transform !== "none" || style.filter !== "none" || /strict|content|paint|layout/.test(style.contain) || (position === "absolute" && style.position !== "static");
    if (holds || (position !== "absolute" && position !== "fixed")) {
      const across = style.overflowX !== "visible", down = style.overflowY !== "visible";
      if (across || down) found.push([at, across, down]);
      position = style.position;
    }
    if (matches(at, TOP_LAYER)) break;
  }
  clips.set(node, found);
  return found;
}
// The part of a node's box that is on screen.
function shownPart(node, rect) {
  let left = Math.max(0, rect.left), top = Math.max(0, rect.top);
  let right = Math.min(innerWidth, rect.left + rect.width), bottom = Math.min(innerHeight, rect.top + rect.height);
  if (right > left && bottom > top) {
    for (const [clip, across, down] of clipsOf(node)) {
      const box = clip.getBoundingClientRect();
      if (across) { left = Math.max(left, box.left); right = Math.min(right, box.right); }
      if (down) { top = Math.max(top, box.top); bottom = Math.min(bottom, box.bottom); }
    }
  }
  return { left, top, width: Math.max(0, right - left), height: Math.max(0, bottom - top) };
}
// Where a tile stands on a node: on the part on screen, where it was dragged to or 8 px inside the
// top-left corner. A node that is cut off to less than the tile has no spot, because the tile
// would stand on something else.
function tileSpot({ size }, node) {
  const rect = node.getBoundingClientRect(), room = shownPart(node, rect);
  if (!room.width || !room.height) return null;
  const cut = rect.width - room.width > 1 || rect.height - room.height > 1;
  if (cut && (room.width < size.width || room.height < size.height)) return null;
  const across = Math.max(0, room.width - size.width), down = Math.max(0, room.height - size.height);
  return { left: room.left + (tilePlacement ? tilePlacement.x * across : Math.min(TILE_MARGIN, across)),
    top: room.top + (tilePlacement ? tilePlacement.y * down : Math.min(TILE_MARGIN, down)) };
}

// The detected player container, so the tile stands on the player instead of the viewport
// corner: of the elements behind the `containers` signal, the largest visible one is the film
// player rather than a sidebar list sharing its name.
function largestContainer() {
  let best = null, area = 0;
  for (const node of scanned.containers) {
    const rect = node.getBoundingClientRect?.();
    if (!rect || rect.width < 1 || rect.height < 1 || rect.width * rect.height <= area || node.checkVisibility?.() === false) continue;
    best = node;
    area = rect.width * rect.height;
  }
  return best;
}

// A document that answered 4xx/5xx has no content to resolve, so it is no page
// candidate at all. Chrome reports the status on the document's own navigation timing
// entry; a value this page cannot read is not a block.
function documentBlocked() {
  try {
    const status = Number(globalThis.performance?.getEntriesByType?.("navigation")?.[0]?.responseStatus);
    return Number.isFinite(status) && status >= 400;
  } catch (_) { return false; }
}

// A frame is another document's surface: that document draws the player's own controls
// there, and its own content script stands the tile of that player on the same corner
// this document would anchor to. A tile of this document is painted above the frame it
// covers, so anchoring there would take the click that belongs to the embedded document.
// Only the frame's box is read; what the embedded document draws inside it is never
// guessed, and a frame this document cannot show is no surface at all.
const EMBED_FRAME_SELECTOR = "iframe, frame, embed, object";
function frameOccupies(box) {
  for (const node of pageFrames) {
    const rect = node.getBoundingClientRect?.();
    if (!rect || rect.width < 1 || rect.height < 1 || node.checkVisibility?.() === false) continue;
    if (rect.left < box.right && rect.right > box.left && rect.top < box.bottom && rect.bottom > box.top) return true;
  }
  return false;
}

// The tile stands on the player container, where the tiles were dragged to, while that
// container is on screen and the spot is this document's own surface, and 8 px inside the
// viewport's top-right corner otherwise. An embedded document keeps its own affordance on its
// player, so a document that hosts a frame under the spot keeps its offer on the corner of
// the screen instead: the two tiles never fight over one click, and the page candidate itself
// is unchanged.
function pageTileSpot(tile) {
  const spot = tile.anchor && tileSpot(tile, tile.anchor);
  if (spot && !frameOccupies({ ...spot, right: spot.left + tile.size.width, bottom: spot.top + tile.size.height })) return spot;
  return { top: TILE_MARGIN, right: TILE_MARGIN };
}
function mediaTileSpot(tile) {
  return tileFits(tile.anchor, tile.anchor.getBoundingClientRect()) ? tileSpot(tile, tile.anchor) : null;
}

function placeTile(tile, spot) {
  const { box } = tile;
  box.hidden = !spot;
  box.style.display = spot ? "inline-flex" : "none";
  if (!spot) {
    if (tileMenu?.tile === tile) closeTileMenu();
    return;
  }
  box.style.left = spot.left === undefined ? "auto" : `${spot.left}px`;
  box.style.top = `${spot.top}px`;
  box.style.right = spot.right === undefined ? "auto" : `${spot.right}px`;
}
// Moves the tiles to where their players are now. This is all a scroll frame does: which players
// have a tile, and what stands around them, is the last repaint's answer.
function moveTiles() {
  const moves = drawnTiles().filter(tile => !tile.covered && !(tileDrag?.moved && tileDrag.tile === tile))
    .map(tile => [tile, tile === pageOverlay ? pageTileSpot(tile) : mediaTileSpot(tile)]);
  for (const [tile, spot] of moves) placeTile(tile, spot);
  if (tileMenu) placeTileMenu();
}

// The page tile is the tab's own offer, and the tab is the top-level document: a frame is
// another document's surface, so a document that stands inside one keeps the media tiles
// of its own player and never a second offer for a page that is not its own. The manifest
// injects this script into every frame, so this is the one place the offer is decided.
function topLevelDocument() {
  if (typeof window === "undefined") return true;
  try { return window.top === window.self; } catch (_) { return true; }
}

// The page-level tile exists only while the desktop offers site entries and this document
// has no media element the background would turn into a candidate of its own: an empty
// placeholder that renders no player yet leaves the page address as the candidate, while a
// loaded, playing or preview element is a producer and keeps its own tile. A blocked
// document has no content to resolve at all, and a preview-only document is no candidate
// either; nothing about the page's candidate is decided silently here.
function offersPage() {
  if (siteEntries !== true || usageModes?.video !== true || !topLevelDocument() || documentBlocked()) return false;
  if (scanned.players.some(player => (player.urls.length || player.active || player.played) && !(player.visible === false && !player.active && !player.played))) return false;
  const signals = scanned.signals;
  return !!signals && (signals.embeds.length > 0 || signals.containers === true || signals.playerScripts === true);
}
// An element with no address of its own, never started, is no source producer: its tile
// could only fail, and a document with recognised player markup keeps the page-level tile
// for that case instead.
function offersMedia(node, player) {
  return (node.tagName !== "AUDIO" || usageModes.audio) && (player.urls.length > 0 || player.active || player.played)
    && !player.concealed && !suspectedAd(player) && !hiddenMedia.has(node) && node.checkVisibility?.() !== false;
}

// Puts a tile into the host that belongs to its player: the page's own, or one inside the modal
// dialog, full-screen element or popover the player is in. Everything outside an open modal dialog
// or a full-screen element is inert, and a press outside a popover closes the popover.
const surfaces = new Map();
const tileSizes = new Map();
function hostTile(tile) {
  // A video that fills the screen by itself holds no other element: it is watched without a tile.
  const around = tile === pageOverlay ? tile.anchor || document.documentElement : flatParent(tile.anchor);
  tile.layer = closestRendered(around, TOP_LAYER);
  const parent = tile.layer ? tile.layer.shadowRoot || tile.layer : document.documentElement;
  let surface = surfaces.get(parent);
  if (!surface) {
    surface = createSurface("ssdownloadTile");
    surfaces.set(parent, surface);
    surfaceOf.set(surface.host, surface);
  }
  if (tile.surface !== surface) surface.root.appendChild(tile.box);
  tile.surface = surface;
  if (!surface.host.isConnected) {
    parent.appendChild(surface.host);
    surface.shown = false;
  }
  if (tile.size) return;
  // The label alone decides the size, so it is measured once per label.
  const text = tile.label.textContent;
  tile.box.style.display = "inline-flex";
  tile.size = tileSizes.get(text) || { width: tile.box.offsetWidth || 0, height: tile.box.offsetHeight || 0 };
  if (tile.size.width) tileSizes.set(text, tile.size);
}

function elementAt(x, y) {
  let node = document.elementFromPoint?.(x, y) || null;
  for (;;) {
    const inner = node?.shadowRoot?.elementFromPoint(x, y);
    if (!inner || inner === node) return node;
    node = inner;
  }
}
// A dialog, a popover or a full-screen player shown after the tile lies above it. When the tile's
// player is in it, the tile goes back on top; otherwise the player is covered as well, and the tile
// is withdrawn until a later repaint finds it free.
function uncoverTile(tile) {
  const { surface, layer } = tile;
  const { left, top, width, height } = tile.box.getBoundingClientRect();
  const hit = () => elementAt(left + width / 2, top + height / 2);
  const reached = node => !node || node === surface.host;
  const node = hit();
  if (surface.shown && reached(node)) return;
  if (reached(node) || closestRendered(node, TOP_LAYER) === layer) {
    showOnTop(surface);
    if (reached(hit())) return;
  }
  tile.covered = true;
  placeTile(tile, null);
}

// What the page and the players change in size moves what lies below them, without a scroll.
const sizeChanges = typeof ResizeObserver === "function" ? new ResizeObserver(() => { try { moveTiles(); } catch (_) {} }) : null;
const sizedNodes = new WeakSet();
function followSize(node) {
  if (!sizeChanges || !node || sizedNodes.has(node)) return;
  sizedNodes.add(node);
  sizeChanges.observe(node);
}

let overlayFailures = 0;
function updateOverlays() {
  // Every caller runs through here: a page that refuses any DOM step gets the
  // first failure stated on the page's status surface and later ones are only
  // counted, so no overlay failure can become an unhandled rejection anywhere.
  try { paintOverlays(); }
  catch (_) {
    if (++overlayFailures === 1) { try { showPageStatus(t("pageUiUpdateFailed"), true); } catch (_) {} }
  }
}
// Decides from the last scan which players have a tile, then where each one is drawn.
function paintOverlays() {
  if (!document.createElement) return;
  const on = overlayEnabled && !!usageModes && (usageModes.video || usageModes.audio) && !pageHidden();
  const offered = new Set(on ? scanned.media.filter((node, index) => offersMedia(node, scanned.players[index])) : []);
  for (const [node, tile] of overlays) {
    if (offered.has(node)) continue;
    placeTile(tile, null);
    tile.box.remove();
    overlays.delete(node);
  }
  for (const node of offered) {
    let tile = overlays.get(node);
    if (!tile) {
      tile = createTile(() => handOver(() => ({channel:"ssdownload-content",event:"download-video",mediaKind:node.tagName==="AUDIO"||!usageModes?.video?"audio":"video",playerId:playerIds.get(node)?.id,documentId,pageUrl:pageUrl(),siteNames:siteNames(),players:players(),sources:collectSources()})), () => hideChoices(node));
      tile.anchor = node;
      overlays.set(node, tile);
      followSize(node);
    }
    labelTile(tile, node.tagName === "AUDIO" || audioOnlyMode() ? t("tileAudio") : t("tileVideo"));
  }
  if (on && offersPage()) {
    // The document's own name travels with the gesture: the page candidate is named from
    // this report, so a message without it would leave the candidate to the tab name.
    pageOverlay ||= createTile(() => handOver(() => ({channel:"ssdownload-content",event:"download-page",mediaKind:"video",documentId,pageUrl:pageUrl(),pageTitle:pageTitle(),siteNames:siteNames(),players:players(),sources:collectSources(),playerSignals:collectPlayerSignals()})), () => hideChoices(null));
    pageOverlay.anchor = largestContainer();
    pageFrames = queryMediaRoots(EMBED_FRAME_SELECTOR);
    labelTile(pageOverlay, t("tilePage"));
  } else if (pageOverlay) {
    placeTile(pageOverlay, null);
    pageOverlay.box.remove();
    pageOverlay = null;
  }
  clips = new WeakMap();
  const tiles = drawnTiles();
  for (const tile of tiles) {
    hostTile(tile);
    tile.covered = false;
  }
  for (const [parent, surface] of surfaces) {
    if (tiles.some(tile => tile.surface === surface)) continue;
    surface.host.remove();
    surfaces.delete(parent);
  }
  if (!tiles.length) return;
  followSize(document.documentElement);
  followSize(document.body);
  moveTiles();
  for (const tile of tiles) if (!tile.box.hidden && tileDrag?.tile !== tile) uncoverTile(tile);
}

function absoluteUrl(value) {
  if (!value) return "";
  if (value.startsWith("blob:")) return value;
  try {
    const parsed = new URL(value, document.baseURI);
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.href : "";
  } catch (_) { return ""; }
}

// The http, https and ftp links of this document and its open shadow roots, each address once and
// without its fragment, with the text the page gives it. Links to a place on this page and
// addresses the desktop refuses (too long, or http with a user name) are left out.
function pageLinks(limit) {
  refreshMediaRoots();
  const links = new Map(), own = location.href.split("#", 1)[0];
  for (const link of queryMediaRoots("a[href], area[href]")) {
    let url;
    try { url = new URL(link.getAttribute("href"), link.baseURI); } catch (_) { continue; }
    if (!["http:", "https:", "ftp:"].includes(url.protocol)) continue;
    url.hash = "";
    if (url.href === own || url.href.length > 16384 || (url.protocol !== "ftp:" && (url.username || url.password))) continue;
    if (!links.has(url.href) && links.size === limit) return { links: [...links.values()], truncated: true };
    const label = [link.textContent, link.getAttribute("aria-label"), link.getAttribute("title"), link.getAttribute("alt"), link.querySelector("img[alt]")?.getAttribute("alt")]
      .map(text => String(text || "").replace(/\s+/g, " ").trim()).find(Boolean) || "";
    const known = links.get(url.href);
    if (!known) links.set(url.href, { url: url.href, label: label.slice(0, 200) });
    else if (!known.label) known.label = label.slice(0, 200);
  }
  return { links: [...links.values()], truncated: false };
}

function collectSources() {
  const found = new Map();
  const add = (url, contentType, explicitKind, playerId = null, tracks = []) => {
    const absolute = explicitKind === "webrtc" ? String(url) : absoluteUrl(url);
    if (!absolute || absolute.length>16384) return;
    const kind = explicitKind || (absolute.startsWith("blob:") ? "blob" : "url");
    const key=`${kind}\n${playerId || ""}\n${absolute}`;
    found.set(key, {
      url: absolute,
      contentType: String(contentType || found.get(key)?.contentType || ""),
      kind,
      pageUrl: pageUrl(),
      playerId,
      tracks
    });
  };

  for (const media of queryMediaRoots("video, audio")) {
    const identity=playerIdentity(media);
    const tracks=playerTracks(media,identity.id);
    if (media.srcObject) add(`webrtc:${location.origin}`, "", "webrtc", identity.id, tracks);
    add(media.currentSrc || media.src, media.getAttribute("type") || (media.tagName === "AUDIO" ? "audio/unknown" : "video/unknown"), null, identity.id, tracks);
    for (const source of media.querySelectorAll("source[src]")) add(source.src, source.type || (media.tagName === "AUDIO" ? "audio/unknown" : "video/unknown"), null, identity.id, tracks);
  }
  for (const source of queryMediaRoots("source[src]")) if (!source.closest?.("video,audio")) add(source.src, source.type || "");
  for (const link of document.querySelectorAll('link[rel="preload"][href], link[rel="alternate"][href]')) {
    const type = link.getAttribute("type") || "";
    if (type.startsWith("video/") || type.startsWith("audio/") || /mpegurl|dash\+xml/i.test(type)) add(link.href, type);
  }
  for (const link of document.querySelectorAll('a[download][href]')) {
    const value=absoluteUrl(link.href);
    if(value) found.set(`file\n${value}`,{url:value,kind:"file",contentType:"",filename:link.download||"",pageUrl:pageUrl()});
    if(found.size>=100) break;
  }
  return Array.from(found.values()).slice(0, 100);
}

function report(event) {
  if (retired) return;
  try { reportDocument(event); } catch (_) {}
  // The layout moves players without changing them, so the tiles are placed after every scan.
  updateOverlays();
}
function reportDocument(event) {
  followDocument();
  refreshMediaRoots();
  const sources = collectSources();
  const media = queryMediaRoots("video, audio"), containers = queryMediaRoots(PLAYER_CONTAINER_SELECTOR);
  const currentPlayers = players(media);
  const playerSignals = collectPlayerSignals(containers);
  scanned = { media, players: currentPlayers, signals: playerSignals, containers };
  const signature = JSON.stringify([sources, currentPlayers, location.href, playerSignals]);
  if (event === "scan" && signature === lastScan) return;
  lastScan = signature;
  if (!observeLimitSent && currentPlayers.length && currentPlayers.every(player => player.visible === false && !player.active && !player.played)) {
    observeLimitSent = true;
    sendLogEvent("ext.observe.limit", { level: "warn", outcome: "failed", code: "SSD-EXT-010", detail: observeLimitFacts(currentPlayers) });
  }
  const result = sendToExtension({
    channel: "ssdownload-content",
    event,
    sources, players:currentPlayers, documentId, pageUrl:pageUrl(), pageTitle:pageTitle(), siteNames:siteNames(), playerSignals
  });
  if (result && typeof result.catch === "function") result.catch(() => {});
}

// An unchanged document reports nothing by itself, so it reports once more when the worker may
// hold no record of it: its record made room for others, or it was not the tab's document meanwhile.
function reportAgain() {
  if (!detectionOn) return;
  if (observationCapabilities) sendToExtension({channel:"ssdownload-content",event:"observation-capabilities",documentId,pageUrl:pageUrl(),capabilities:observationCapabilities})?.catch(()=>{});
  lastScan = "";
  report("scan");
}

function scheduleScan() {
  clearTimeout(scanTimer);
  scanTimer = setTimeout(() => { if (detectionOn) report("scan"); }, 350);
}

listen(document, "play", () => report("play"));
listen(document, "loadstart", scheduleScan);
listen(document, "loadedmetadata", scheduleScan);
listen(document, "encrypted", () => report("drm"));
// A page the browser rendered ahead reported from a tab that did not show it yet.
listen(document, "prerenderingchange", reportAgain);
// A full-screen player takes its tile along.
listen(document, "fullscreenchange", updateOverlays);

const pageChanges = new MutationObserver((mutations) => {
  followDocument();
  if (mutations.some((mutation) => (mutation.type === "childList" && [...mutation.addedNodes, ...mutation.removedNodes].some(node => node.nodeType === 1 && (node.matches("video,audio,source,track,a[download],link[rel]") || node.querySelector("video,audio,source,track,a[download],link[rel]")))) || mutation.type === "attributes")) scheduleScan();
});
// `open` is a dialog's: one that opens or closes covers players or shows them.
pageChanges.observe(document, {
  childList: true,
  subtree: true,
  attributes: true,
  attributeFilter: ["src", "href", "download", "open"]
});
pageObservers.push(pageChanges);

try {
  const observer = new PerformanceObserver((list) => {
    const sources = [];
    for (const entry of list.getEntries()) {
      if (["video","audio","fetch","xmlhttprequest"].includes(entry.initiatorType)) {
        const url = absoluteUrl(entry.name);
        if (url) sources.push({ url, contentType: "", kind: "url", pageUrl: pageUrl() });
      }
    }
    if (sources.length) sendToExtension({ channel: "ssdownload-content", event: "resource", sources })?.catch(() => {});
  });
  observer.observe({ type: "resource", buffered: true });
  pageObservers.push(observer);
} catch (_) {}

extensionApi.runtime.onMessage.addListener((message, sender, sendResponse) => {
  // The worker asks for this document's markup at the moment of a handoff. A document
  // with nothing to report (about:blank, a blocked frame, a page without a document
  // element) answers with nothing, so the request goes without the field at all.
  if(message && message.channel==="ssdownload-background" && message.command==="page-html") {
    const html=pageHtml();
    if(sendResponse) sendResponse(html?{html}:{});
    return;
  }
  if(message && message.channel==="ssdownload-background" && message.command==="page-links") {
    if(sendResponse) sendResponse(pageLinks(message.limit));
    return;
  }
  if(message && message.channel==="ssdownload-background" && message.command==="report") reportAgain();
  if(message && message.channel==="ssdownload-background" && message.command==="status") {
    showPageStatus(message.message, message.error===true);
  }
  if(message && message.channel==="ssdownload-background" && message.command==="usage-modes") {
    usageModes=message.status==="ready"&&message.usageModes?{video:message.usageModes.video===true,file:message.usageModes.file===true,audio:message.usageModes.audio===true}:null;
    siteEntries=message.status==="ready"&&message.siteEntries===true;
    usageModeError=String(message.error||"").slice(0,240);
    applySite(message);
    updateOverlays();
  }
});
function applySite(message) {
  if (typeof message?.tabHost === "string" && message.tabHost) siteHost = message.tabHost;
  hiddenInPrivate = message?.hiddenInPrivate === true;
  applySwitches();
}
async function refreshUsageModes() {
  try {
    const result=await sendToExtension({channel:"ssdownload-content",event:"usage-modes"});
    usageModes=result?.status==="ready"&&result.usageModes?{video:result.usageModes.video===true,file:result.usageModes.file===true,audio:result.usageModes.audio===true}:null;
    siteEntries=result?.status==="ready"&&result.siteEntries===true;
    usageModeError=String(result?.error||"").slice(0,240);
    applySite(result);
  } catch(error) { usageModes=null;siteEntries=false;usageModeError=String(error?.message||error).slice(0,240);applySite(null); }
  updateOverlays();
}

// Firefox runs this script again in the open pages after an update; the tiles of the earlier run answer nothing.
for (const node of document.querySelectorAll("[data-ssdownload-tile], [data-ssdownload-status]")) node.remove();
report("scan");
refreshUsageModes();
if (extensionApi.storage?.local) {
  // A site the user hid in the popup keeps discovery but shows no overlay button.
  const storedHosts=hosts=>Array.isArray(hosts)?hosts:[];
  Promise.resolve(extensionApi.storage.local.get({detectionEnabled:true,hiddenHosts:[],tilePlacement:null,[SSDownloadI18n.STORAGE_KEY]:null})).then(saved=>{SSDownloadI18n.setLanguage(saved[SSDownloadI18n.STORAGE_KEY]);tilePlacement=validPlacement(saved.tilePlacement);detectionOn=saved.detectionEnabled!==false;hiddenHosts=storedHosts(saved.hiddenHosts);applySwitches();if(detectionOn){lastScan="";report("scan");}observerControl();updateOverlays();}).catch(()=>{});
  extensionApi.storage.onChanged?.addListener((changes,area)=>{
    if(area!=="local") return;
    // The desktop's language, stored by the worker: tiles are repainted in it at once.
    if(changes[SSDownloadI18n.STORAGE_KEY]) { SSDownloadI18n.setLanguage(changes[SSDownloadI18n.STORAGE_KEY].newValue); updateOverlays(); }
    if(changes.tilePlacement) { tilePlacement=validPlacement(changes.tilePlacement.newValue); updateOverlays(); }
    if(!changes.detectionEnabled && !changes.hiddenHosts) return;
    if(changes.detectionEnabled) detectionOn=changes.detectionEnabled.newValue!==false;
    if(changes.hiddenHosts) hiddenHosts=storedHosts(changes.hiddenHosts.newValue);
    applySwitches();
    // Switching discovery back on must bring the page's sources back: the worker has
    // cleared its discoveries, and a paused player would otherwise never be reported
    // again until the page changed. The captured context rule (only observed request
    // context travels) is unchanged.
    if(detectionOn) { lastScan=""; report("scan"); }
    observerControl();
    updateOverlays();
  });
}
if (typeof window !== "undefined") {
  listen(window,"message",event=>{
    if(event.source!==window || !event.data || !observing()) return;
    if(event.data.channel==="ssdownload-observer-ready") {
      observerControl();
      const capabilities=event.data.capabilities;
      if(capabilities && typeof capabilities==="object") {
        observationCapabilities=capabilities;
        sendToExtension({channel:"ssdownload-content",event:"observation-capabilities",documentId,pageUrl:pageUrl(),capabilities})?.catch(()=>{});
      }
      return;
    }
    const data=event.data;
    if(data.channel==="ssdownload-observed-subtitle") {
      if(typeof data.url!=="string" || data.url.length>16384 || !/^https?:/.test(data.url)) return;
      observeSubtitle(data.url).catch(() => {});
      return;
    }
    if(data.channel==="ssdownload-observed-player") {
      if(typeof data.blob==="string" && data.blob.length<=2048 && data.blob.startsWith("blob:")
        && typeof data.url==="string" && data.url.length<=16384 && /^https?:/.test(data.url)) notePlayerSource(data.blob,data.url);
      return;
    }
    if(data.channel!=="ssdownload-observed-manifest" || typeof data.url!=="string" || data.url.length>16384 || !/^https?:/.test(data.url)) return;
    const roles=new Set(["variant","audio","init","segment","image"]);
    const relations=Array.isArray(data.relations)?data.relations.slice(0,200).flatMap(relation=>{
      if(!relation || !roles.has(relation.role) || typeof relation.url!=="string" || relation.url.length>16384 || !/^https?:/.test(relation.url)) return [];
      return [{url:relation.url,role:relation.role}];
    }):[];
    const children=Array.isArray(data.children)?data.children.filter(u=>typeof u==="string" && u.length<=16384 && /^https?:/.test(u)).slice(0,200):[];
    if(JSON.stringify(relations).length>32768 || JSON.stringify(children).length>32768) return;
    const kind=data.kind==="dash"?"dash":"hls";
    sendToExtension({channel:"ssdownload-content",event:"manifest",documentId,pageUrl:pageUrl(),
      manifest:{url:data.url,kind,relations,children},sources:[{url:data.url,contentType:kind==="dash"?"application/dash+xml":"application/vnd.apple.mpegurl",pageUrl:pageUrl()}]})?.catch(()=>{});
  });
  observerControl();
  // A page restored from the back/forward cache goes on where it stopped; the worker forgot it on the way.
  listen(window, "pageshow", event => { if (event.persisted) reportAgain(); });
  // Scroll fires for every scroller in the page, many times per frame: the tiles move once per frame.
  let moveFrame = 0;
  const moveOnce = () => { moveFrame = 0; try { moveTiles(); } catch (_) {} };
  const scheduleMove = () => {
    if (moveFrame) return;
    moveFrame = typeof requestAnimationFrame === "function" ? requestAnimationFrame(moveOnce) : setTimeout(moveOnce, 16);
  };
  listen(window, "scroll", scheduleMove);
  listen(window, "resize", scheduleMove);
  listen(window, "popstate", scheduleScan);
  // Covers history.pushState and MSE source changes without patching page APIs.
  scanInterval = setInterval(() => { if (extensionGone()) retire(); else if (detectionOn) report("scan"); }, 1500);
}
