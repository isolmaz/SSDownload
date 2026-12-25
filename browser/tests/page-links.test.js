"use strict";

// The links of a page the user asks for: what is collected, what reaches the desktop, and when nothing does.
const assert = require("node:assert/strict");
const test = require("node:test");
const { openBrowser } = require("./worker-harness");

const ENTRY = "Download all links of this page…";
const LINKS = [{ url: "https://files.example/a.zip", label: "First part" }, { url: "ftp://ftp.example/pub/b.iso", label: "" }];

// A browser whose desktop knows the hand-over, on a page with these links.
async function openPage(links = LINKS, options = {}) {
  const h = await openBrowser({ running: false, ...options });
  Object.assign(h.desktop, { running: true, capabilities: { page_links: true } });
  if (links) h.links(links);
  await h.advance(6000);
  await h.focusWindow(1);
  return h;
}
const requests = h => h.calls("page_links").map(action => action.request);

for (const firefox of [false, true]) test(`the page's menu hands its links to the desktop (${firefox ? "Firefox" : "Chrome"})`, async () => {
  const h = await openPage(LINKS, { firefox });
  assert.ok(h.menuFor().includes(ENTRY) && h.menuFor({ frame: true }).includes(ENTRY));
  assert.equal(h.menuFor({ link: true }).includes(ENTRY), false, "a link has its own entry");
  assert.equal(h.tabMessages.some(message => message.command === "page-links"), false, "nothing is read before the click");
  await h.click(h.entry(ENTRY));
  assert.deepEqual(requests(h), [{ page_url: "https://site.example/watch", links: LINKS, truncated: false }]);
  assert.deepEqual(h.adds(), [], "nothing is downloaded by the click");
});

test("an older desktop, one without file downloads and a switched-off extension offer no page links", async () => {
  const offered = async h => [Boolean(h.entry(ENTRY)), (await h.openPopup()).offersPageLinks()];
  const older = await openBrowser();
  older.links(LINKS);
  assert.deepEqual(await offered(older), [false, false]);
  const h = await openPage();
  assert.deepEqual(await offered(h), [true, true]);
  h.desktop.capabilities.usage_modes = { video: true, file: false, audio: true };
  await h.advance(61000);
  await h.focusWindow(1);
  assert.deepEqual(await offered(h), [false, false]);
});

test("a click in a frame lists the frame's links under the frame's address", async () => {
  const frameUrl = "https://list.example/files";
  const h = await openPage(LINKS, { tabs: [{ id: 7, url: "https://site.example/watch", title: "Film", frames: [{ frameId: 3, url: frameUrl }] }] });
  h.links([{ url: "https://list.example/c.zip", label: "C" }], { frame: 3 });
  await h.click(h.entry(ENTRY), { frameId: 3, frameUrl });
  assert.deepEqual(requests(h), [{ page_url: frameUrl, links: [{ url: "https://list.example/c.zip", label: "C" }], truncated: false }]);
});

test("a click in a blob: frame lists the frame's links under the address of the frame's site", async () => {
  const frameUrl = "blob:https://list.example/2f1c7a52-0b1e-4c0e-9a43-6d2b8f3e5a10";
  const h = await openPage(LINKS, { tabs: [{ id: 7, url: "https://site.example/watch", title: "Film", frames: [{ frameId: 3, url: frameUrl }] }] });
  h.links(LINKS, { frame: 3 });
  await h.click(h.entry(ENTRY), { frameId: 3, frameUrl });
  assert.deepEqual(requests(h), [{ page_url: "https://list.example/", links: LINKS, truncated: false }]);
});

// The desktop takes only an http or https page address.
test("a tab that shows a blob: page lists its links under the address of its site", async () => {
  const h = await openPage(LINKS, { tabs: [{ id: 7, url: "blob:https://site.example/2f1c7a52-0b1e-4c0e-9a43-6d2b8f3e5a10", title: "Files" }] });
  await h.click(h.entry(ENTRY));
  const popup = await h.openPopup();
  assert.equal(popup.offersPageLinks(), true);
  await popup.pageLinks();
  assert.deepEqual(requests(h), Array(2).fill({ page_url: "https://site.example/", links: LINKS, truncated: false }));
});

test("each http, https and ftp address is handed over once, without its fragment", async () => {
  const h = await openPage([
    { url: "https://files.example/a.zip#top", label: "A" }, { url: "https://files.example/a.zip", label: "A again" },
    { url: "javascript:alert(1)", label: "script" }, { url: "file:///C:/secret.txt", label: "file" }, { url: "mailto:me@site.example", label: "mail" },
    { url: `https://files.example/${"x".repeat(17000)}`, label: "long" }, null, { url: 5 }, { url: "https://me:secret@files.example/c.zip", label: "login" },
    { url: "http://files.example/b.zip", label: `${"y".repeat(199)}\u{1f600}` }
  ]);
  await h.click(h.entry(ENTRY));
  assert.deepEqual(requests(h)[0].links, [{ url: "https://files.example/a.zip", label: "A" }, { url: "http://files.example/b.zip", label: `${"y".repeat(199)}\ufffd` }]);
});

test("a page with too many or too large links hands over what fits and says so", async () => {
  const many = await openPage(Array.from({ length: 2500 }, (_, index) => ({ url: `https://files.example/${index}.zip`, label: "" })));
  await many.click(many.entry(ENTRY));
  assert.deepEqual([requests(many)[0].links.length, requests(many)[0].truncated], [2000, true]);
  const large = await openPage(Array.from({ length: 200 }, (_, index) => ({ url: `https://files.example/${index}/${"x".repeat(15000)}`, label: "" })));
  await large.click(large.entry(ENTRY));
  const [request] = requests(large);
  assert.equal(request.truncated, true);
  assert.ok(request.links.length > 10 && Buffer.byteLength(JSON.stringify(request)) < 1000 * 1000, "the message stays below the desktop's limit");
});

test("no cookie travels with the links, also not from a site the user allowed", async () => {
  const h = await openPage();
  h.cookies.push({ name: "sid", value: "secret", domain: "files.example", path: "/", storeId: "0", secure: true, hostOnly: true });
  await h.click(h.entry("Allow session cookies for this site"));
  await h.click(h.entry(ENTRY));
  assert.equal(requests(h).length, 1);
  assert.equal(JSON.stringify(requests(h)).includes("secret"), false);
});

test("a page without links, or without the extension's script, says why nothing opens", async () => {
  const empty = await openPage([]);
  await empty.click(empty.entry(ENTRY));
  const unread = await openPage(null);
  await unread.click(unread.entry(ENTRY));
  assert.deepEqual([empty, unread].map(h => [requests(h), h.notices()]), [
    [[], ["No link that can be downloaded was found on this page."]],
    [[], ["This page is no longer being tracked. Reload the page and try again."]]
  ]);
});

test("the popup hands over the links of the tab and shows a refusal", async () => {
  const h = await openPage();
  const popup = await h.openPopup();
  await popup.pageLinks();
  assert.deepEqual(requests(h).map(request => request.links), [LINKS]);
  h.links([]);
  await popup.pageLinks();
  assert.equal(popup.status(), "No link that can be downloaded was found on this page.");
  assert.equal(requests(h).length, 1);
});
