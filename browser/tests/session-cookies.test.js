"use strict";

// Which cookies of an allowed site reach the desktop: those the browser would send with the same request, and no others.
const assert = require("node:assert/strict");
const test = require("node:test");
const { openBrowser } = require("./worker-harness");

const PAGE = "https://site.example/watch";
const KINDS = { none: "no_restriction", unset: "unspecified", lax: "lax", strict: "strict" };
const ALL = Object.keys(KINDS).sort();
const named = request => (request.session_cookies || []).map(cookie => cookie.name).sort();

// A tab whose site the user allowed. Every host of the fixture has one cookie of each SameSite kind, and `chips` in the page's partition.
async function openAllowed(firefox, { page = PAGE, frames = [] } = {}) {
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: page, title: "Film", frames }] });
  const storeId = firefox ? "firefox-default" : "0";
  for (const domain of ["site.example", "cdn.site.example", "media.example"]) {
    const cookie = { value: "v", domain, path: "/", secure: true, httpOnly: true, hostOnly: true, storeId };
    for (const [name, sameSite] of Object.entries(KINDS)) h.cookies.push({ ...cookie, name, sameSite });
    h.cookies.push({ ...cookie, name: "chips", sameSite: "no_restriction",
      partitionKey: { topLevelSite: "https://site.example", hasCrossSiteAncestor: firefox && domain === "media.example" } });
  }
  await h.click(h.entry("Allow session cookies for this site"));
  return h;
}
async function handOver(h, url, { frame = 0, ...fields } = {}) {
  await h.scan({ frame, players: [{ id: "1", title: "Film", urls: [url], active: true, ...fields }], sources: [{ url, contentType: "video/mp4", playerId: "1" }] });
  await h.tile("1", { frame });
  const request = h.handoffs().at(-1);
  assert.equal(request?.url, url);
  return request;
}
async function addLink(h, linkUrl, info = {}) {
  await h.click(h.entry("Download link with SSDownload"), { linkUrl, ...info });
  return h.adds().at(-1);
}

for (const firefox of [false, true]) {
  const browser = firefox ? "Firefox" : "Chrome";

  test(`${browser}: a video on another site gets only what the page's own request carries there`, async () => {
    const h = await openAllowed(firefox);
    assert.deepEqual(named(await handOver(h, "https://cdn.site.example/film.mp4")), ["chips", ...ALL].sort());
    // Firefox partitions the other site's cookies by the page.
    assert.deepEqual(named(await handOver(h, "https://media.example/film.mp4")), firefox ? ["chips"] : ["chips", "none"]);
  });

  test(`${browser}: a link to another site gets what the click on it sends`, async () => {
    const h = await openAllowed(firefox, { frames: [{ frameId: 3, url: "https://player.example/embed" }] });
    await h.scan();
    await h.scan({ frame: 3 });
    assert.deepEqual(named(await addLink(h, "https://cdn.site.example/a.zip")), ["chips", ...ALL].sort());
    assert.deepEqual(named(await addLink(h, "https://media.example/a.zip")), ["lax", "none", "unset"]);
    const framed = await addLink(h, "https://cdn.site.example/b.zip", { frameId: 3, frameUrl: "https://player.example/embed" });
    assert.equal(named(framed).includes("strict"), false, "the frame of another site opens the link");
  });

  test(`${browser}: an allowed player of another site gets what its frame's requests carry`, async () => {
    const embed = "https://player.example/embed";
    const h = await openBrowser({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 3, url: embed }] }] });
    for (const domain of ["player.example", "site.example", "media.example"]) {
      const cookie = { value: "v", domain, path: "/", secure: true, httpOnly: true, hostOnly: true, storeId: firefox ? "firefox-default" : "0" };
      for (const [name, sameSite] of Object.entries(KINDS)) h.cookies.push({ ...cookie, name, sameSite });
      for (const hasCrossSiteAncestor of [true, false]) h.cookies.push({ ...cookie, name: `partitioned-${hasCrossSiteAncestor}`, sameSite: "no_restriction",
        partitionKey: { topLevelSite: "https://site.example", hasCrossSiteAncestor } });
    }
    await h.scan({ frame: 3, players: [{ id: "1", title: "Film", urls: ["https://player.example/film.mp4"], active: true }] });
    await h.advance(1000);
    await h.click(h.entry("Allow session cookies for player.example"), { frameId: 3, frameUrl: embed });
    // The page around the frame makes every request of it one to another site, also those to its own site and to the page's.
    for (const host of ["player.example", "site.example", "media.example"]) {
      const request = await handOver(h, `https://${host}/film.mp4`, { frame: 3 });
      assert.deepEqual((request.session_cookies || []).map(cookie => [cookie.name, cookie.domain, cookie.partition_key]), firefox ? [] : [["none", host, null]], host);
      assert.equal(h.calls("browser_media").at(-1).session_consent, !firefox, host);
    }
  });

  test(`${browser}: a sandboxed frame gets no cookies of the page around it`, async () => {
    const video = "https://cdn.site.example/film.mp4";
    for (const url of ["about:srcdoc", "https://site.example/embed"]) {
      const own = await openAllowed(firefox, { frames: [{ frameId: 3, url }] });
      assert.deepEqual(named(await handOver(own, video, { frame: 3 })), ["chips", ...ALL].sort(), url);
      const sandboxed = await openAllowed(firefox, { frames: [{ frameId: 3, url, sandboxed: true }] });
      assert.deepEqual(named(await handOver(sandboxed, video, { frame: 3 })), [], `sandboxed ${url}`);
    }
  });

  test(`${browser}: a cookie the video and its subtitles share travels once`, async () => {
    const h = await openAllowed(firefox);
    const tracks = Array.from({ length: 32 }, (_, index) => ({ url: `https://cdn.site.example/${index}.vtt`, language: "en", label: `${index}`, kind: "subtitles" }));
    for (let index = 0; index < 20; index += 1) h.cookies.push({ ...h.cookies.find(({ domain }) => domain === "cdn.site.example"), name: `c${index}` });
    const request = await handOver(h, "https://cdn.site.example/film.mp4", { tracks });
    assert.equal(request.external_subtitles.length, 32);
    assert.equal(request.session_cookies.length, 25);
    assert.equal(new Set(named(request)).size, 25);
  });
}

test("a handover says that it carries cookies when only a subtitle needs them", async () => {
  const h = await openAllowed(true);
  await handOver(h, "https://plain.example/film.mp4", { tracks: [{ url: "https://cdn.site.example/en.vtt", language: "en", label: "English", kind: "subtitles" }] });
  const [{ session_consent: consent, request }] = h.calls("browser_media");
  assert.deepEqual([consent, named(request)], [true, ["chips", ...ALL].sort()]);
});

test("a video the browser opened as a sandboxed document of its own keeps the cookies of that request", async () => {
  const page = "https://site.example/film.mp4";
  const h = await openAllowed(true);
  await h.navigate(page);
  h.sandbox();
  assert.deepEqual(named(await handOver(h, page)), ["chips", ...ALL].sort());
});
