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

test("a taken-over download names the address it was redirected from beside the final one", async () => {
  const h = await openBrowser();
  await h.downloads.start({ url: "https://files.example/get?id=7", finalUrl: "https://cdn.example/clip.mkv?sig=a" });
  await h.downloads.start({ url: "https://cdn.example/other.mkv" });
  assert.deepEqual(h.adds().map(request => [request.url, request.original_url]), [
    ["https://cdn.example/clip.mkv?sig=a", "https://files.example/get?id=7"],
    ["https://cdn.example/other.mkv", undefined]
  ]);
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
