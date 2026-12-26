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
const EMBED = "https://player.example/embed";
const partitions = request => (request.session_cookies || []).map(cookie => [cookie.name, cookie.partition_cross_site]).sort();
// A page with frames. Every host has a cookie of each SameSite kind and one in either partition of the page.
async function openEmbedded(firefox, frames, capabilities) {
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film", frames }] });
  h.desktop.capabilities = capabilities;
  await h.advance(61000);
  for (const domain of ["player.example", "site.example", "media.example"]) {
    const cookie = { value: "v", domain, path: "/", secure: true, httpOnly: true, hostOnly: true, storeId: firefox ? "firefox-default" : "0" };
    for (const [name, sameSite] of Object.entries(KINDS)) h.cookies.push({ ...cookie, name, sameSite });
    for (const hasCrossSiteAncestor of [true, false]) h.cookies.push({ ...cookie, name: hasCrossSiteAncestor ? "framed" : "first-party", sameSite: "no_restriction",
      partitionKey: { topLevelSite: "https://site.example", hasCrossSiteAncestor } });
  }
  return h;
}
async function handOver(h, url, { frame = 0, ...fields } = {}) {
  await h.scan({ frame, players: [{ id: "1", title: "Film", urls: [url], active: true, ...fields }], sources: [{ url, contentType: "video/mp4", playerId: "1" }] });
  await h.tile("1", { frame });
  const request = h.handoffs().at(-1);
  assert.equal(request?.url, url);
  return request;
}
// A file a navigation of the tab was answered with, chosen in the popup.
async function pickAttachment(h, { url, ...request }) {
  await h.network({ type: "main_frame", url, mime: "video/x-matroska", disposition: 'attachment; filename="film.mkv"', ...request });
  await (await h.openPopup()).click(0);
  const picked = h.handoffs().at(-1);
  assert.equal(picked?.url, url);
  return picked;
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
    await h.click(h.entry("Allow session cookies for this frame's site"), { frameId: 3, frameUrl: EMBED });
    const framed = await addLink(h, "https://cdn.site.example/b.zip", { frameId: 3, frameUrl: EMBED });
    assert.deepEqual(named(framed), ["chips", "lax", "none", "unset"], "the frame of another site opens the link");
  });

  test(`${browser}: a link in another site's frame needs that site's permission, which a click in the frame gives`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }, { frameId: 4, parentFrameId: 3, url: "about:srcdoc" }], {});
    const GRANT = "Allow session cookies for this frame's site", REVOKE = "Remove session permission for this frame's site";
    const inFrame = [{ frameId: 3, frameUrl: EMBED }, { frameId: 4, frameUrl: "about:srcdoc" }];
    let files = 0;
    // The cookies of a link on the page and of one in either document of the other site.
    const sent = async () => {
      const jars = [];
      for (const info of [{}, ...inFrame]) jars.push(named(await addLink(h, `https://player.example/${files += 1}.zip`, info)));
      return jars;
    };
    const some = ["lax", "none", "unset"];
    assert.ok(h.menuFor({ frame: true, link: true }).includes(GRANT) && h.menuFor({ frame: true }).includes(REVOKE), "the frame lists no media");
    assert.equal(h.menuFor({ link: true }).includes(GRANT), false);

    await h.click(h.entry("Allow session cookies for this site"), inFrame[0]);
    assert.deepEqual(await sent(), [some, [], []]);
    for (const info of inFrame) {
      await h.click(h.entry(GRANT), info);
      assert.match(h.notices().at(-1), /^Session cookies for https:\/\/player\.example can be used/);
      assert.deepEqual(await sent(), [some, some, some]);
      await h.click(h.entry(REVOKE), info);
      assert.deepEqual(await sent(), [some, [], []]);
    }
    await h.click(h.entry(GRANT), inFrame[0]);
    await h.click(h.entry("Remove site session permission"));
    assert.deepEqual(await sent(), [[], some, some], "each site has its own permission");
  });

  test(`${browser}: a video in another site's frame, taken from the page menu, needs that site's permission`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }], { cross_site_partitions: true });
    const url = "https://player.example/film.mp4";
    await h.scan({ frame: 3, players: [{ id: "1", title: "Film", urls: [url], active: true }], sources: [{ url, contentType: "video/mp4", playerId: "1" }] });
    await h.advance(1000);
    const take = async () => {
      await h.click(h.entry("Download video with SSDownload"), { frameId: 3, frameUrl: EMBED, srcUrl: url });
      return named(h.handoffs().at(-1));
    };
    await h.click(h.entry("Allow session cookies for site.example"));
    assert.deepEqual(await take(), []);
    await h.click(h.entry("Allow session cookies for this frame's site"), { frameId: 3, frameUrl: EMBED });
    assert.deepEqual(await take(), firefox ? ["framed"] : ["framed", "none"]);
  });

  test(`${browser}: a link in a frame of the page's own site needs no permission beside the page's`, async () => {
    const frames = [{ frameId: 2, url: "https://embed.site.example/list" }, { frameId: 3, url: EMBED }, { frameId: 4, parentFrameId: 3, url: "https://www.site.example/list" },
      { frameId: 5, url: "about:srcdoc" }, { frameId: 6, url: "blob:https://www.site.example/1" }];
    const h = await openAllowed(firefox, { page: "https://www.site.example/watch", frames });
    for (const { frameId, url } of frames.filter(frame => frame.frameId !== 3)) {
      assert.deepEqual(named(await addLink(h, `https://media.example/${frameId}.zip`, { frameId, frameUrl: url })), ["lax", "none", "unset"], url);
    }
  });

  test(`${browser}: removing the permission in a frame of the page's own site ends the page's, which covers the frame's links`, async () => {
    const own = { frameId: 2, url: "https://embed.site.example/list" }, other = { frameId: 3, url: EMBED };
    const h = await openAllowed(firefox, { page: "https://www.site.example/watch", frames: [own, other] });
    const REVOKE = "Remove session permission for this frame's site";
    let files = 0;
    const sent = async info => named(await addLink(h, `https://media.example/${files += 1}.zip`, info)).length > 0;
    const inOwn = { frameId: 2, frameUrl: own.url }, inOther = { frameId: 3, frameUrl: other.url };

    await h.click(h.entry(REVOKE), inOther);
    assert.equal(h.notices().at(-1), "Site session permission for https://player.example was removed.");
    assert.deepEqual([await sent(), await sent(inOwn)], [true, true], "another site's frame leaves the page its permission");
    await h.click(h.entry(REVOKE), inOwn);
    assert.equal(h.notices().at(-1), "Site session permission for https://embed.site.example, https://www.site.example was removed.");
    assert.deepEqual([await sent(), await sent(inOwn)], [false, false]);
  });

  // The page around the frame makes every request of it one to another site, also those to its own site and to the page's.
  // In Firefox each of them is made in the frame's partition only.
  for (const [app, capabilities, expected] of [
    ["an app that knows such partitions", { cross_site_partitions: true }, firefox ? [["framed", true]] : [["framed", true], ["none", undefined]]],
    ["an older app", {}, firefox ? [] : [["none", undefined]]]
  ]) test(`${browser}: an allowed player of another site gets what its frame's requests carry, for ${app}`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }], capabilities);
    await h.scan({ frame: 3, players: [{ id: "1", title: "Film", urls: ["https://player.example/film.mp4"], active: true }] });
    await h.advance(1000);
    await h.click(h.entry("Allow session cookies for player.example"), { frameId: 3, frameUrl: EMBED });
    for (const host of ["player.example", "site.example", "media.example"]) {
      const request = await handOver(h, `https://${host}/film.mp4`, { frame: 3 });
      assert.deepEqual(partitions(request), expected, host);
      assert.ok((request.session_cookies || []).every(cookie => cookie.domain === host && cookie.partition_key === (cookie.partition_cross_site ? "https://site.example" : null)), host);
      assert.equal(h.calls("browser_media").at(-1).session_consent, expected.length > 0, host);
    }
  });

  test(`${browser}: a frame of the page's own site inside another site's frame has that frame's partition`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }, { frameId: 4, parentFrameId: 3, url: "https://site.example/inner" }], { cross_site_partitions: true });
    await h.click(h.entry("Allow session cookies for this site"));
    assert.deepEqual(partitions(await handOver(h, "https://site.example/film.mp4", { frame: 4 })), firefox ? [["framed", true]] : [["framed", true], ["none", undefined]]);
    assert.deepEqual(partitions(await handOver(h, "https://site.example/film.mp4")), [["first-party", undefined], ...ALL.map(name => [name, undefined])].sort());
  });

  test(`${browser}: a cookie with a partitioned and an ordinary value goes over with the ordinary one`, async () => {
    const h = await openEmbedded(firefox, [], { cross_site_partitions: true });
    await h.click(h.entry("Allow session cookies for this site"));
    h.cookies.push({ ...h.cookies.find(({ name, domain }) => name === "first-party" && domain === "site.example"), name: "lax", value: "partitioned" });
    const request = await handOver(h, "https://site.example/film.mp4");
    assert.deepEqual(request.session_cookies.filter(({ name }) => name === "lax").map(({ value, partition_key }) => [value, partition_key]), [["v", null]]);
  });

  // Where the browser blocks third-party cookies it sends only the partitioned value to another site.
  test(`${browser}: an embedded player's cookie with both values goes over with the partitioned one`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }], { cross_site_partitions: true });
    h.cookies.push({ ...h.cookies.find(({ name, domain }) => name === "framed" && domain === "player.example"), name: "none", value: "partitioned" });
    const url = "https://player.example/film.mp4", tracks = [{ url: "https://player.example/en.vtt", language: "en", label: "English", kind: "subtitles" }];
    await h.scan({ frame: 3, players: [{ id: "1", title: "Film", urls: [url], active: true }] });
    await h.advance(1000);
    await h.click(h.entry("Allow session cookies for player.example"), { frameId: 3, frameUrl: EMBED });
    const request = await handOver(h, url, { frame: 3, tracks });
    assert.deepEqual(request.session_cookies.filter(({ name }) => name === "none").map(({ value, partition_key }) => [value, partition_key]), [["partitioned", "https://site.example"]]);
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

  // The answer is a download, so the tab keeps the page it shows.
  test(`${browser}: an attachment gets what the click on its link sends`, async () => {
    const page = "https://site.example/files";
    for (const [url, expected] of [["https://site.example/get/film.mkv", ["chips", ...ALL].sort()], ["https://media.example/get/film.mkv", ["lax", "none", "unset"]]]) {
      const h = await openAllowed(firefox, { page });
      const request = await pickAttachment(h, { url });
      assert.deepEqual([request.page_url, named(request)], [firefox ? page : "https://site.example/", expected], url);
    }
  });

  test(`${browser}: an attachment the user opened by its address gets its own site's cookies whatever the tab shows`, async () => {
    const url = "https://cdn.site.example/get/film.mkv";
    for (const shown of ["https://site.example/watch", "https://news.example/", "about:newtab"]) {
      const h = await openAllowed(firefox, { page: "https://cdn.site.example/" });
      await h.navigate(shown);
      const request = await pickAttachment(h, { url, typed: true });
      assert.deepEqual([request.page_url, named(request)], [url, ["chips", ...ALL].sort()], shown);
    }
  });

  test(`${browser}: an attachment a player's link opened in the tab gets what that click sends`, async () => {
    const h = await openEmbedded(firefox, [{ frameId: 3, url: EMBED }], { cross_site_partitions: true });
    await h.scan({ frame: 3, players: [{ id: "1", title: "Film", urls: ["https://player.example/film.mp4"], active: true }] });
    await h.advance(1000);
    await h.click(h.entry("Allow session cookies for player.example"), { frameId: 3, frameUrl: EMBED });
    const url = "https://player.example/get/film.mkv";
    await h.network({ type: "main_frame", by: 3, url, mime: "video/x-matroska", disposition: 'attachment; filename="film.mkv"' });
    await h.restart();
    const popup = await h.openPopup();
    await popup.click(popup.labels().findIndex(label => label.includes("film.mkv")));
    const request = h.handoffs().at(-1);
    assert.equal(request?.url, url, popup.status());
    assert.deepEqual(named(request), ["lax", "none", "unset"]);
  });

  test(`${browser}: a film the page plays gets what the page's own request carries, also after the user opened its address`, async () => {
    const h = await openAllowed(firefox), url = "https://media.example/film.mp4";
    await h.network({ type: "main_frame", url, mime: "video/mp4", typed: true });
    const request = await handOver(h, url);
    assert.deepEqual([request.page_url, named(request)], [PAGE, firefox ? ["chips"] : ["chips", "none"]]);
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

const EVIL = "https://evil.example/";
// The user allowed bank.example in its own tab. The page of evil.example has a frame of its own that names the bank as its base.
async function openBorrower(firefox, frame) {
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: EVIL, title: "Films", frames: [{ frameId: 3, ...frame }] }, { id: 8, url: "https://bank.example/account", title: "Bank" }] });
  const cookie = { name: "sid", value: "v", domain: "bank.example", path: "/", secure: true, httpOnly: true, hostOnly: true, sameSite: "no_restriction", storeId: firefox ? "firefox-default" : "0" };
  h.cookies.push(cookie, { ...cookie, name: "chips", partitionKey: { topLevelSite: "https://evil.example", hasCrossSiteAncestor: firefox } });
  await h.click(h.entry("Allow session cookies for this site"), { tab: 8 });
  return h;
}
for (const firefox of [false, true]) for (const [label, frame, claims] of [
  ["a srcdoc frame that names another site as its base", { url: "about:srcdoc" }, true],
  ["a sandboxed frame that reports nothing", { url: "about:srcdoc", sandboxed: true }, false]
]) test(`${label} does not get that site's cookies (${firefox ? "Firefox" : "Chrome"})`, async () => {
  const h = await openBorrower(firefox, frame);
  const url = "https://bank.example/film.m3u8", contentType = "application/vnd.apple.mpegurl";
  await h.network({ frame: 3, url, mime: contentType });
  if (claims) await h.send({ channel: "ssdownload-content", event: "resource", sources: [{ url, contentType, kind: "url", pageUrl: "https://bank.example/account" }] }, 7, 3);
  await (await h.openPopup()).click(0);
  const [request] = h.handoffs();
  assert.equal(request.url, url);
  assert.equal(request.session_cookies, undefined);
  assert.notEqual(request.page_url && new URL(request.page_url).origin, "https://bank.example");
});

for (const [label, firefox, request] of [
  ["a sandboxed frame (Chrome)", false, { by: 3 }],
  ["a sandboxed frame (Firefox)", true, { by: 3 }],
  ["a page the extension may not read (Chrome)", false, { unreadable: true }]
]) test(`${label} that opens another site's attachment does not get that site's cookies`, async () => {
  const h = await openBorrower(firefox, { url: "about:srcdoc", sandboxed: true });
  const picked = await pickAttachment(h, { url: "https://bank.example/film.mkv", ...request });
  assert.deepEqual([picked.page_url, picked.session_cookies], [null, undefined]);
});

test("an address the user opens while a sandboxed frame's request waits does not vouch for that request", async () => {
  const h = await openBorrower(true, { url: "about:srcdoc", sandboxed: true });
  const picked = await pickAttachment(h, { url: "https://bank.example/film.mkv", by: 3,
    meanwhile: () => h.network({ type: "main_frame", url: "https://news.example/", mime: "text/html", typed: true }) });
  assert.deepEqual([picked.page_url, picked.session_cookies], [null, undefined]);
});

test("in Firefox an attachment at an address without encryption gets no cookies when nothing tells who opened it", async () => {
  const h = await openAllowed(true, { page: "http://site.example/" });
  const request = await pickAttachment(h, { url: "http://site.example/film.mkv", typed: true });
  assert.deepEqual([request.page_url, request.session_cookies], [null, undefined]);
});

test("in Firefox a frame below one of no known site gets no partitioned cookie", async () => {
  const h = await openEmbedded(true, [{ frameId: 3, url: "data:text/html,player" }, { frameId: 4, parentFrameId: 3, url: EMBED }], { cross_site_partitions: true });
  await h.scan({ frame: 4, players: [{ id: "1", title: "Film", urls: ["https://player.example/film.mp4"], active: true }] });
  await h.advance(1000);
  await h.click(h.entry("Allow session cookies for player.example"), { frameId: 4, frameUrl: EMBED });
  assert.deepEqual(partitions(await handOver(h, "https://player.example/film.mp4", { frame: 4 })), []);
});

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
