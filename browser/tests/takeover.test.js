"use strict";

// Browser downloads the desktop takes over: which ones, with what, and that the user's file is never lost.
const assert = require("node:assert/strict");
const test = require("node:test");
const { openBrowser } = require("./worker-harness");

const received = () => ({ found: true, state: "downloading", received: true });
const failed = () => ({ found: true, state: "failed", received: false, error_code: "SSD-NET-004" });
const refuse = () => ({ ok: false, message: "SSD-NET-004 refused" });
const states = h => h.downloads.list().map(({ url, state, paused }) => [url, state, paused]);

// ---- which downloads are taken over

for (const [label, download] of [
  ["whose first address names the archive", { url: "https://code.example/releases/v1/app.zip", finalUrl: "https://objects.example/asset/1/7f3c?sig=a", mime: "application/octet-stream" }],
  ["whose media type names the archive", { url: "https://files.example/download?id=5", finalUrl: "https://files.example/download?id=5", mime: "application/zip" }],
  ["whose script address hides the document's type", { url: "https://files.example/get.php?id=5", finalUrl: "https://files.example/get.php?id=5", mime: "application/pdf" }]
]) test(`a download ${label} is taken over`, async () => {
  const h = await openBrowser();
  await h.downloads.start(download);
  assert.deepEqual(h.adds().map(({ url }) => url), [download.finalUrl]);
});

for (const [label, download] of [
  ["whose addresses and media type say nothing about the file", { url: "https://files.example/download?id=5", mime: "application/octet-stream" }],
  ["the browser named as a file of another kind", { url: "https://files.example/app.zip", filename: "C:\\Users\\me\\Downloads\\notes.html" }]
]) test(`a download ${label} stays in the browser`, async () => {
  const h = await openBrowser();
  await h.downloads.start(download);
  assert.deepEqual([h.adds(), h.downloads.calls], [[], []]);
});

test("a download the user paused while the desktop was asked what it takes stays the browser's", async () => {
  const h = await openBrowser();
  await h.advance(120000);
  Object.defineProperty(h.desktop, "capabilities", { get() { for (const { id } of h.downloads.list()) h.downloads.change(id, { paused: true, canResume: true }); return {}; } });
  h.desktop.add = refuse;
  await h.downloads.start({ url: "https://files.example/film.mkv" });
  assert.deepEqual(h.adds(), []);
  assert.deepEqual(h.downloads.calls, []);
  assert.deepEqual(states(h), [["https://files.example/film.mkv", "in_progress", true]]);
});

test("a taken-over download names the address it was redirected from beside the final one", async () => {
  const h = await openBrowser();
  await h.downloads.start({ url: "https://files.example/get?id=7", finalUrl: "https://cdn.example/clip.mkv?sig=a" });
  await h.downloads.start({ url: "https://cdn.example/other.mkv" });
  assert.deepEqual(h.adds().map(request => [request.url, request.original_url]), [
    ["https://cdn.example/clip.mkv?sig=a", "https://files.example/get?id=7"],
    ["https://cdn.example/other.mkv", undefined]
  ]);
});

// ---- the desktop's lists

const taken = async (h, download) => {
  const before = h.adds().length;
  await h.downloads.start(download);
  return h.adds().length > before;
};
async function openWith(capabilities, options) {
  const h = await openBrowser({ ...options, running: false });
  Object.assign(h.desktop, { running: true, capabilities });
  await h.advance(6000);
  await h.focusWindow(1);
  return h;
}

test("the desktop's file types decide by the name, the address and the media type", async () => {
  const h = await openWith({ takeover_extensions: ["ts", "zip", "mkv"] });
  for (const [download, expected] of [
    [{ url: "https://files.example/clip.ts" }, true],
    [{ url: "https://files.example/get", filename: "C:\\Users\\me\\Downloads\\CLIP.TS" }, true],
    [{ url: "https://files.example/manual.pdf" }, false],
    [{ url: "https://files.example/get?id=1", mime: "application/zip" }, true],
    [{ url: "https://files.example/get?id=2", mime: "application/pdf" }, false],
    [{ url: "https://files.example/get?id=3", mime: "video/x-matroska" }, true],
    [{ url: "https://files.example/get?id=4", mime: "video/mp4" }, false],
    // The type names no file type, and the list leaves videos out.
    [{ url: "https://files.example/get?id=5", mime: "video/3gpp" }, false],
    // The address the file comes from decides before the linked one, and both before the media type.
    [{ url: "https://files.example/a.zip", finalUrl: "https://files.example/login.html", mime: "text/html; charset=utf-8" }, false],
    [{ url: "https://files.example/a.zip", finalUrl: "https://files.example/login", mime: "text/html" }, false],
    [{ url: "https://files.example/get?id=6", finalUrl: "https://cdn.example/a.rar", mime: "application/zip" }, false],
    [{ url: "https://files.example/a.zip", finalUrl: "https://cdn.example/a.pdf", mime: "application/octet-stream" }, false],
    [{ url: "https://files.example/a.zip", finalUrl: "https://files.example/get.php?id=7", mime: "application/octet-stream" }, true]
  ]) assert.equal(await taken(h, download), expected, JSON.stringify(download));
});

test("a media type that names no single file type counts while the list has every type of its kind", async () => {
  const h = await openBrowser();
  assert.equal(await taken(h, { url: "https://files.example/get?id=1", mime: "video/3gpp" }), true);
  assert.equal(await taken(h, { url: "https://files.example/get?id=2", mime: "audio/amr" }), true);
  assert.equal(await taken(h, { url: "https://files.example/get?id=3", mime: "audio/x-mpegurl" }), false);
});

test("the downloads of a listed site and its subdomains stay in the browser", async () => {
  const h = await openWith({ takeover_excluded_hosts: ["bank.example", "xn--bcher-kva.example", "::1"] });
  for (const [download, expected] of [
    [{ url: "https://bank.example/statement.pdf" }, false],
    [{ url: "https://files.bank.example/statement.pdf" }, false],
    [{ url: "https://cdn.example/statement.pdf", referrer: "https://www.bank.example/account" }, false],
    [{ url: "https://bank.example/get?id=1", finalUrl: "https://cdn.example/statement.pdf" }, false],
    [{ url: "https://bücher.example/book.epub" }, false],
    [{ url: "http://[::1]/book.epub" }, false],
    [{ url: "https://notbank.example/statement.pdf" }, true],
    [{ url: "https://cdn.example/statement.pdf", referrer: "https://site.example/bank.example" }, true]
  ]) assert.equal(await taken(h, download), expected, JSON.stringify(download));
  assert.equal(h.downloads.calls.some(([method]) => method === "resume"), false, "a download that stays is not touched");
});

test("a new worker knows the desktop's lists before the desktop answers", async () => {
  const h = await openWith({ takeover_extensions: ["ts"], takeover_excluded_hosts: ["bank.example"] });
  h.desktop.running = false;
  await h.restart();
  await h.settle();
  const asked = () => h.calls("capabilities").length;
  for (const [url, asks] of [["https://files.example/manual.pdf", false], ["https://bank.example/clip.ts", false], ["https://files.example/clip.ts", true]]) {
    await h.advance(6000);
    const before = asked();
    await h.downloads.start({ url });
    assert.equal(asked() > before, asks, url);
  }
});

test("lists that changed in the desktop, or are gone with an older one, replace the kept ones", async () => {
  const h = await openWith({ takeover_extensions: ["ts", "pdf"] });
  h.desktop.capabilities = { takeover_extensions: ["ts"] };
  await h.advance(61000);
  assert.equal(await taken(h, { url: "https://files.example/manual.pdf" }), false);
  h.desktop.capabilities = {};
  await h.advance(61000);
  await h.focusWindow(1);
  assert.equal(await taken(h, { url: "https://files.example/manual.pdf" }), true);
  assert.equal(await taken(h, { url: "https://files.example/clip.ts" }), false);
});

test("a file that answers a form stays in the browser, also behind a redirect", async () => {
  const h = await openBrowser();
  const xlsx = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
  await h.network({ type: "main_frame", method: "POST", url: "https://site.example/export.xlsx", mime: xlsx });
  await h.downloads.start({ url: "https://site.example/export.xlsx", mime: xlsx });
  await h.network({ type: "main_frame", method: "POST", url: "https://site.example/export", status: 303 });
  await h.network({ type: "main_frame", url: "https://site.example/files/result.xlsx", mime: xlsx });
  await h.downloads.start({ url: "https://site.example/export", finalUrl: "https://site.example/files/result.xlsx", mime: xlsx });
  assert.deepEqual(h.adds(), []);
  assert.deepEqual(h.downloads.calls, [], "the browser's downloads are not touched");
});

test("a file that answers a form stays in the browser when the worker stopped before the download began", async () => {
  // Firefox announces a download only once the user has chosen where to save it.
  const h = await openBrowser({ firefox: true });
  await h.network({ type: "main_frame", method: "POST", url: "https://site.example/export.pdf", mime: "application/pdf" });
  await h.restart();
  await h.downloads.start({ url: "https://site.example/export.pdf", mime: "application/pdf" });
  assert.deepEqual([h.adds(), h.downloads.calls], [[], []]);
});

for (const firefox of [false, true]) test(`a download carries SameSite=Strict cookies only within its page's site (${firefox ? "Firefox" : "Chrome"})`, async () => {
  const page = "https://www.site.example/files";
  const storeId = firefox ? "firefox-default" : "0";
  const cookie = (name, domain, sameSite, hostOnly = true) => ({ name, value: "v", domain, path: "/", secure: true, hostOnly, sameSite, storeId });
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: page, title: "Files" }] });
  await h.click(h.entry("Allow session cookies for this site"));
  h.cookies.push(cookie("lax", "files.example", "lax"), cookie("strict", "files.example", "strict"),
    cookie("shared", ".site.example", "lax", false), cookie("own", "cdn.site.example", "strict"));
  await h.downloads.start({ url: "https://files.example/a.zip", referrer: page });
  await h.downloads.start({ url: "https://cdn.site.example/b.zip", referrer: page });
  assert.deepEqual(h.adds().map(request => request.session_cookies.map(({ name }) => name).sort()), [["lax"], ["own", "shared"]]);
});

for (const [label, tabs, download, expected] of [
  ["whose tab is open", ["https://www.site.example/files#list"], { url: "https://files.site.example/a.zip", referrer: "https://www.site.example/files" }, ["lax", "strict"]],
  ["with another tab of its site", ["https://account.site.example/"], { url: "https://files.site.example/a.zip", referrer: "https://www.site.example/files" }, ["lax", "strict"]],
  ["whose tab is gone", ["https://news.example/"], { url: "https://files.site.example/a.zip", referrer: "https://www.site.example/files" }, ["lax"]],
  ["at another customer of a hosting domain", ["https://alice.pages.example/"], { url: "https://bob.pages.example/a.zip", referrer: "https://alice.pages.example/" }, ["lax"]],
  ["at another customer of a hosting domain whose own page is open", ["https://pages.example/", "https://pages.example:8443/"], { url: "https://bob.pages.example/a.zip", referrer: "https://alice.pages.example/" }, ["lax"]],
  ["with another scheme", ["http://www.site.example/files"], { url: "https://files.site.example/a.zip", referrer: "http://www.site.example/files" }, ["lax"]]
]) test(`in Chrome a page ${label} ${expected.includes("strict") ? "proves" : "does not prove"} that a sibling host is its site`, async () => {
  const { origin } = new URL(download.referrer), domain = new URL(download.url).hostname;
  const h = await openBrowser({ tabs: [{ id: 6, url: download.referrer, title: "Files" }, ...tabs.map((url, index) => ({ id: 7 + index, url, title: "Files", active: false }))] });
  await h.click(h.entry("Allow session cookies for this site"), { tab: 6 });
  assert.equal(h.storage.local.sessionScopes[0].site, origin);
  await h.navigate("https://start.example/", { tab: 6 });
  for (const sameSite of ["lax", "strict"]) h.cookies.push({ name: sameSite, value: "v", domain, path: "/", secure: true, hostOnly: true, sameSite, storeId: "0" });
  await h.downloads.start(download);
  assert.deepEqual(h.adds().map(request => request.session_cookies.map(({ name }) => name).sort()), [expected]);
});

// ---- a worker that stops before the desktop has answered

const FILM = { url: "https://files.example/film.mkv", filename: "C:\\Users\\me\\Downloads\\film.mkv", bytesReceived: 4096 };
// The desktop is still starting, say, when the browser ends the worker that asked it.
async function stoppedWhileAsking(options) {
  const h = await openBrowser(options);
  h.desktop.add = () => new Promise(() => {});
  await h.downloads.start(FILM);
  assert.equal(h.adds().length, 1, "the desktop was asked");
  return h;
}

for (const [label, prepare] of [
  ["never got it", h => { h.desktop.status = () => ({ found: false }); }],
  ["is not running", h => { h.desktop.running = false; }]
]) test(`a paused download goes on in the browser when the desktop ${label}`, async () => {
  const h = await stoppedWhileAsking();
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]]);
  prepare(h);
  await h.restart();
  await h.settle();
  assert.deepEqual(states(h), [[FILM.url, "in_progress", false]]);
  const calls = h.downloads.calls.length;
  await h.restart();
  await h.settle();
  assert.equal(h.downloads.calls.length, calls, "it is the browser's download from then on");
});

for (const firefox of [false, true]) test(`a download the desktop took over goes from ${firefox ? "Firefox" : "Chrome"} although its worker never heard the answer`, async () => {
  const h = await stoppedWhileAsking({ firefox });
  await h.restart();
  await h.settle();
  assert.deepEqual(states(h), [[FILM.url, "in_progress", !firefox]], "the job has no byte yet");
  h.desktop.status = received;
  await h.advance(60000);
  assert.deepEqual(states(h), []);
});

// ---- a download the user is asked about in the app first

// The app's window ends with the app: only a job survives it.
const askFirst = ({ request_id }) => ({ ok: true, message: "OK", result: { request_id } });
const windowOpen = () => ({ found: true, received: false });
const queued = () => ({ found: true, state: "queued", received: false });
const unknown = () => ({ found: false, received: false });
const RETURNED = ["SSDownload could not receive this file, so the browser continues the download."];
async function askedAbout(options) {
  const h = await openBrowser(options);
  Object.assign(h.desktop, { add: askFirst, status: windowOpen });
  await h.downloads.start(FILM);
  assert.equal(h.adds().length, 1);
  return h;
}

for (const [label, end] of [
  ["was closed and started again", h => { h.desktop.status = unknown; }],
  ["is closed", h => { h.desktop.running = false; }]
]) for (const [when, wait] of [["at once", 0], ["after a while", 60000]]) test(`a download the app was asking about goes on in the browser when the app ${label} ${when}`, async () => {
  const h = await askedAbout();
  await h.advance(wait);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]], "the window is open");
  end(h);
  await h.advance(60000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", false]]);
  assert.deepEqual(h.notices(), RETURNED);
  assert.deepEqual(h.storage.local.takeovers, []);
});

// The user has answered in the app, a job waits there, and the app is closed for a while.
async function answeredThenClosed() {
  const h = await askedAbout();
  await h.advance(5000);
  h.desktop.status = queued;
  await h.advance(60000);
  h.desktop.running = false;
  await h.advance(120000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]], "a closed app keeps its jobs");
  h.desktop.running = true;
  return h;
}

test("a download the user confirmed in the app arrives once, also when the app is restarted before its first byte", async () => {
  const h = await answeredThenClosed();
  await h.advance(60000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]]);
  h.desktop.status = received;
  await h.advance(60000);
  assert.deepEqual(states(h), []);
  assert.deepEqual(h.notices(), []);
});

test("a download of the list the user chose instead is forgotten when the app restarts, so the browser continues", async () => {
  const h = await answeredThenClosed();
  h.desktop.status = unknown;
  await h.advance(60000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", false]]);
  assert.deepEqual(h.notices(), RETURNED);
  assert.deepEqual(h.storage.local.takeovers, []);
});

test("a job that the app named at once and that is gone leaves the copy as it is", async () => {
  const h = await openBrowser();
  h.desktop.add = ({ request_id }) => ({ ok: true, message: "OK", result: { request_id, job_ids: ["job"] } });
  h.desktop.status = unknown;
  await h.downloads.start(FILM);
  await h.advance(60000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]]);
  assert.deepEqual(h.notices(), []);
});

test("a worker that never heard that the app asks the user learns it from the first question", async () => {
  const h = await stoppedWhileAsking();
  h.desktop.status = windowOpen;
  await h.restart();
  await h.settle();
  assert.deepEqual(states(h), [[FILM.url, "in_progress", true]]);
  h.desktop.status = unknown;
  await h.advance(60000);
  assert.deepEqual(states(h), [[FILM.url, "in_progress", false]]);
});

// ---- Firefox

// A file its server gives out once, to the request the browser has already made.
const ONCE = { url: "https://files.example/once/film.mkv", filename: "C:\\Users\\me\\Downloads\\film.mkv", server: { ranges: false, repeatable: false } };

test("in Firefox a download the desktop refuses goes on, whether or not it has received a byte", async () => {
  const h = await openBrowser({ firefox: true });
  h.desktop.add = refuse;
  await h.downloads.start(ONCE);
  await h.downloads.start({ ...ONCE, url: "https://files.example/once/second.mkv", bytesReceived: 4096 });
  assert.equal(h.adds().length, 2, "both were offered to the desktop");
  assert.deepEqual(states(h), [[ONCE.url, "in_progress", false], ["https://files.example/once/second.mkv", "in_progress", false]]);
});

test("in Firefox a download whose job fails before its first byte goes on", async () => {
  const h = await openBrowser({ firefox: true });
  h.desktop.status = failed;
  await h.downloads.start({ ...ONCE, bytesReceived: 4096 });
  await h.advance(60000);
  assert.equal(h.calls("add_status").length, 1, "the job's end settles the handover");
  assert.deepEqual(states(h), [[ONCE.url, "in_progress", false]]);
  assert.deepEqual(h.notices(), ["SSDownload could not receive this file, so the browser continues the download."]);
});

test("in Firefox the browser's copy goes once the desktop has the file, and stays when it was finished first", async () => {
  const h = await openBrowser({ firefox: true });
  await h.downloads.start({ ...ONCE, bytesReceived: 4096 });
  const finished = await h.downloads.start({ ...ONCE, url: "https://files.example/once/short.mkv" });
  h.downloads.change(finished, { state: "complete" });
  h.desktop.status = received;
  await h.advance(60000);
  assert.deepEqual(states(h), [["https://files.example/once/short.mkv", "complete", false]]);
  assert.equal(h.downloads.calls.some(([method]) => method === "pause"), false);
});

test("after a restart of Firefox another download that has the old number is left alone", async () => {
  const h = await openBrowser({ firefox: true });
  const earlier = await h.downloads.start({ url: "https://files.example/earlier.raw", filename: "earlier.raw" });
  await h.downloads.start({ ...ONCE, bytesReceived: 4096 });
  await h.advance(10);
  const own = await h.downloads.start({ url: "https://files.example/disk.raw", filename: "disk.raw", bytesReceived: 4096 });
  h.downloads.change(own, { state: "interrupted", paused: true, canResume: true });
  h.downloads.remove(earlier);
  h.desktop.status = received;
  await h.restartBrowser();
  await h.advance(60000);
  assert.equal(h.downloads.list().find(({ url }) => url.endsWith("/disk.raw"))?.paused, true, "the user's own paused download is still there");
});

test("a download in a Firefox container is handed over with that container's cookies", async () => {
  const h = await openBrowser({ firefox: true, tabs: [
    { id: 7, url: "https://site.example/page", title: "Files", cookieStoreId: "firefox-container-1" },
    { id: 8, url: "https://news.example/", active: false }
  ] });
  const cookie = storeId => ({ name: "sid", value: storeId, domain: "files.example", path: "/", storeId, secure: true, hostOnly: true });
  h.cookies.push(cookie("firefox-container-1"), cookie("firefox-default"));
  await h.click(h.entry("Allow session cookies for this site"));
  await h.downloads.start({ ...ONCE, referrer: "https://site.example/page", cookieStoreId: "firefox-container-1" });
  assert.deepEqual(h.adds().map(({ session_cookies: jar }) => jar?.map(value => value.value)), [["firefox-container-1"]]);
});

for (const [label, change] of [
  ["finished", { state: "complete" }],
  ["was cancelled", { state: "interrupted", canResume: false, error: "USER_CANCELED" }],
  ["was paused by the user", { state: "interrupted", paused: true, canResume: true, error: "USER_CANCELED" }]
]) test(`in Firefox a download that ${label} while the desktop was asked what it takes is not handed over`, async () => {
  const h = await openBrowser({ firefox: true });
  await h.advance(120000);
  Object.defineProperty(h.desktop, "capabilities", { get() { for (const { id } of h.downloads.list()) h.downloads.change(id, change); return {}; } });
  await h.downloads.start({ ...ONCE, bytesReceived: 4096 });
  assert.equal(h.downloads.list()[0].state, change.state, "the desktop was asked");
  assert.deepEqual(h.adds(), []);
  await h.advance(60000);
  assert.deepEqual(h.downloads.calls, []);
});

// Version 1.12.1 paused its copy in Firefox as well, and its entries name no start time.
async function withEarlierEntry(status, host = "files.example") {
  const h = await openBrowser({ firefox: true });
  const downloadId = await h.downloads.start({ url: "https://files.example/film.raw", filename: "film.raw", bytesReceived: 4096 });
  h.downloads.change(downloadId, { state: "interrupted", paused: true, canResume: true, error: "USER_CANCELED" });
  h.storage.local.takeovers = [{ downloadId, requestId: "earlier", host }];
  h.desktop.status = status;
  await h.restart();
  await h.settle();
  return h;
}

test("in Firefox a paused copy of an earlier version goes on when its job failed", async () => {
  let status = () => ({ found: true, state: "queued", received: false });
  const h = await withEarlierEntry(id => status(id));
  assert.deepEqual(states(h), [["https://files.example/film.raw", "interrupted", true]], "its job still waits");
  status = failed;
  await h.advance(60000);
  assert.deepEqual(states(h), [["https://files.example/film.raw", "in_progress", false]]);
  assert.deepEqual(h.notices(), ["SSDownload could not receive this file, so the browser continues the download."]);
  assert.deepEqual(h.storage.local.takeovers, []);
});

test("in Firefox an entry of an earlier version never touches a download of another server nor deletes one", async () => {
  for (const [status, host] of [[failed, "other.example"], [received, "files.example"]]) {
    const h = await withEarlierEntry(status, host);
    await h.advance(60000);
    assert.deepEqual(states(h), [["https://files.example/film.raw", "interrupted", true]]);
    assert.deepEqual(h.storage.local.takeovers, []);
  }
});
