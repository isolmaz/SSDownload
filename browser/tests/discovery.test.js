"use strict";

// What the popup and the context menu offer for a page and what a click hands to the desktop.
const assert = require("node:assert/strict");
const test = require("node:test");
const { openBrowser } = require("./worker-harness");

const HLS = "application/vnd.apple.mpegurl";
const MASTER = "https://cdn.example/film/master.m3u8";
const PAGE = "https://site.example/watch";
const player = (fields = {}) => ({ id: "1", title: "Film", urls: ["blob:https://site.example/film"], active: true, ...fields });

// A film as a page plays it: the player holds a blob address, and its playlist is requested once.
async function openFilm(options) {
  const h = await openBrowser(options);
  await h.network({ url: MASTER, mime: HLS, headers: { Referer: PAGE, Accept: "*/*" } });
  await h.scan({ players: [player()] });
  return h;
}

// ---- the request context of a stream

test("a stream watched for minutes is handed over without the headers of its old request", async () => {
  const h = await openFilm();
  await h.tile("1");
  await h.advance(125000);
  const late = await h.tile("1");
  assert.equal(late.error, undefined);
  await (await h.openPopup()).click(0);
  assert.deepEqual(h.handoffs().map(({ url, headers, referer }) => ({ url, headers, referer })), [
    { url: MASTER, headers: { accept: "*/*" }, referer: PAGE },
    { url: MASTER, headers: {}, referer: null },
    { url: MASTER, headers: {}, referer: null }
  ]);
});

// ---- discovery follows documents

for (const firefox of [false, true]) for (const [label, move] of [
  ["replaces its history state without changing the address", h => h.sameDocument(PAGE)],
  ["pushes another address", h => h.sameDocument(`${PAGE}?t=90`)],
  ["follows a hash link", h => h.sameDocument(`${PAGE}#comments`, { hash: true })],
  ["navigates an embedded frame", h => h.navigate("https://ads.example/two", { frame: 3 })]
]) test(`a film keeps its stream in ${firefox ? "Firefox" : "Chrome"} when the page ${label}`, async () => {
  const h = await openFilm({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 3, url: "https://ads.example/one" }] }] });
  await h.advance(5000);
  await move(h);
  await h.tile("1");
  assert.equal(h.handoffs().at(-1)?.url, MASTER);
});

for (const firefox of [false, true]) test(`a new page ends the film of the page before it in ${firefox ? "Firefox" : "Chrome"}`, async () => {
  const h = await openFilm({ firefox });
  await h.navigate("https://site.example/about");
  await h.scan();
  assert.deepEqual((await h.openPopup()).labels(), []);
});

test("a film opened by pushState is told from the live one that played until then", async () => {
  const h = await openBrowser();
  const [live, film] = ["https://cdn.example/live.m3u8", "https://cdn.example/film.m3u8"];
  await h.scan({ players: [player()] });
  await h.network({ url: live, mime: HLS });
  await h.advance(5000);
  // The live playlist is requested again and again, after the last report of its page as well.
  await h.network({ url: live, mime: HLS });
  await h.advance(1000);
  await h.sameDocument("https://site.example/films/2");
  await h.advance(1000);
  await h.network({ url: film, mime: HLS });
  await h.advance(1000);
  await h.scan({ players: [player({ urls: ["blob:https://site.example/second"] })] });
  await h.tile("1");
  assert.deepEqual(h.handoffs().map(({ url, page_url: page }) => [url, page]), [[film, "https://site.example/films/2"]]);
});

test("a film stays listed while another tab fills up with frames that hold no player", async () => {
  const frames = Array.from({ length: 50 }, (_, index) => ({ frameId: index + 10, url: `https://ads${index}.example/slot` }));
  const h = await openFilm({ tabs: [{ id: 7, url: PAGE, title: "Film" }, { id: 8, url: "https://news.example/", active: false, frames }] });
  for (const { frameId } of frames) { await h.advance(10); await h.scan({ tab: 8, frame: frameId }); }
  assert.deepEqual((await h.openPopup()).labels(), ["Film"]);
});

test("a film whose record made room for other players is reported again when the user looks at its tab", async () => {
  const frames = Array.from({ length: 50 }, (_, index) => ({ frameId: index + 10, url: `https://clips${index}.example/embed` }));
  const h = await openFilm({ tabs: [{ id: 7, url: PAGE, title: "Film" }, { id: 8, url: "https://feed.example/", active: false, frames }] });
  for (const { frameId, url } of frames) {
    await h.advance(10);
    await h.scan({ tab: 8, frame: frameId, players: [player({ title: `Clip ${frameId}`, urls: [`blob:${new URL(url).origin}/clip`] })] });
  }
  await h.restart();
  await h.settle();
  const popup = await h.openPopup();
  assert.deepEqual(popup.labels(), ["Film"]);
  await popup.click(0);
  assert.equal(h.handoffs().at(-1)?.url, MASTER);
});

// ---- the sources of one player

// `steps` tells what the page does; the tile of the last source is clicked after it. A source that `starts` holds no
// data yet, one that `plays` does. Every case runs with one player id for all sources and, as content.js reports
// them, with a new id for each source of the element. Resolves to the address and the suggested name handed over.
const listOf = name => `https://cdn.example/${name}.m3u8`;
async function handedOver(steps) {
  const results = [];
  for (const renumbered of [false, true]) {
    const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "" }] });
    const ids = new Map();
    let id = "1";
    const source = (name, title, played = true) => {
      if (!ids.has(name)) ids.set(name, String(ids.size + 1));
      if (renumbered) id = ids.get(name);
      return player({ id, element: "1", title, urls: [`blob:https://site.example/${name}`], played });
    };
    const report = (title, ...players) => h.scan({ title, players }).then(() => h.advance(500));
    await steps({
      h, source, report,
      starts: (name, title) => report(title, source(name, title, false)),
      plays: (name, title) => report(title, source(name, title)),
      requests: name => h.network({ url: listOf(name), mime: HLS }).then(() => h.advance(500))
    });
    await h.tile(id);
    results.push(h.handoffs().map(({ url, filename }) => [url, filename]));
  }
  assert.deepEqual(results[1], results[0], "the ids of the sources make no difference");
  return results[0];
}
async function watch({ starts, plays, requests }, name, title) {
  await starts(name, title);
  await requests(name);
  await plays(name, title);
}

test("a film keeps its playlist when its player starts over before it held any data", async () => {
  assert.deepEqual(await handedOver(async page => {
    await page.starts("a", "Film A");
    await page.requests("a");
    await page.starts("a", "Film A");
    await page.starts("b", "Film A");
    await page.plays("b", "Film A");
  }), [[listOf("a"), "Film A"]]);
});

test("a playlist seen since a player started over comes before the ones it kept", async () => {
  const startedOver = name => handedOver(async page => {
    await page.starts("a", "Film");
    await page.requests("a");
    await page.h.send({ channel: "ssdownload-content", event: "manifest", pageUrl: PAGE, manifest: { url: listOf("a"), relations: [{ url: listOf("a-high"), role: "variant" }] } });
    await page.starts("a", "Film");
    await page.requests(name);
    await page.starts("b", "Film");
    await page.h.restart();
    await page.plays("b", "Film");
  });
  assert.deepEqual(await startedOver("b"), [[listOf("b"), "Film"]]);
  assert.deepEqual(await startedOver("a-high"), [[listOf("a"), "Film"]], "a quality of a kept playlist stays under it");
});

for (const title of ["Film A", "Film B"]) test(`the next film in a player is offered with its own playlist under ${title === "Film A" ? "the same" : "another"} title`, async () => {
  assert.deepEqual(await handedOver(async page => { await watch(page, "a", "Film A"); await watch(page, "b", title); }), [[listOf("b"), title]]);
});

for (const [when, steps, title] of [
  ["under the same title", async page => { await watch(page, "a", "Film A"); await page.starts("b", "Film A"); }, "Film A"],
  ["under another title", async page => { await watch(page, "a", "Film A"); await page.starts("b", "Film B"); }, "Film B"],
  ["under another title after one that held no data", async page => { await page.starts("a", "Film A"); await page.requests("a"); await page.starts("a", "Film A"); await page.starts("b", "Film B"); }, "Film B"],
  // An element whose source was taken away reports it once more, without data.
  ["after one that was taken away", async page => { await watch(page, "a", "Film A"); await page.starts("a", "Film A"); await page.h.restart(); await page.starts("a", "Film A"); await page.starts("b", "Film A"); }, "Film A"]
]) test(`the next film in a player is offered as its page when no playlist of its own was seen, ${when}`, async () => {
  assert.deepEqual(await handedOver(steps), [[PAGE, title]]);
});

test("a film at another address does not get the playlist of one that held no data", async () => {
  assert.deepEqual(await handedOver(async page => {
    await page.starts("a", "Film");
    await page.requests("a");
    await page.starts("a", "Film");
    await page.h.sameDocument("https://site.example/films/2");
    await page.starts("b", "Film");
  }), [["https://site.example/films/2", "Film"]]);
});

for (const [how, ...titles] of [["counts its viewers", "Live, 12 watching", "Live, 15 watching"], ["gets its title late", "", "Film A"], ["has a title that names nothing", "video", "video"]]) {
  test(`a live stream that ${how} keeps the playlist it goes on requesting through a new source`, async () => {
    assert.deepEqual((await handedOver(async page => {
      await watch(page, "a", titles[0]);
      await page.plays("a", titles[1]);
      await page.requests("a");
      await page.starts("b", titles[1]);
      await page.requests("a");
      await page.plays("b", titles[1]);
    })).map(([url]) => url), [listOf("a")]);
  });
}

test("an advertisement in the film's player under the film's title lends it no playlist", async () => {
  const film = page => watch(page, "a", "Film A"), advertisement = page => watch(page, "ad", "Film A");
  assert.deepEqual(await handedOver(async page => { await advertisement(page); await film(page); }), [[listOf("a"), "Film A"]], "before the film");
  const back = again => handedOver(async page => {
    await film(page);
    await advertisement(page);
    await page.starts("b", "Film A");
    if (again) await page.requests("a");
    await page.plays("b", "Film A");
  });
  assert.deepEqual(await back(true), [[listOf("a"), "Film A"]], "the film goes on and requests its playlist again");
  assert.deepEqual(await back(false), [[PAGE, "Film A"]], "the film goes on without a request");
});

// A film behind a recognised pre-roll. The advertisement plays in the `film`'s own element or in its `own`, from a
// `spot`; the film's playlists are requested at the times in `seen`. `move` opens the next film while the advertisement
// plays (`tab` moves the page around the player's `frame`), `again` reports the advertisement once more after that. Resolves to what the film's button hands over.
const NEXT = "https://site.example/films/2";
const SPOTS = {
  file: { url: "https://ads.example/spot.mp4", mime: "video/mp4" },
  "redirected file": { url: "https://ads.example/spot", redirect: "https://media.example/9/spot", mime: "video/mp4" },
  "file nobody saw": { url: "https://ads.example/spot.mp4", unseen: true },
  mse: { url: "blob:https://site.example/spot", stream: "https://media.example/spot.m3u8", mime: HLS },
  hls: { url: "https://media.example/spot.m3u8", mime: HLS },
  dash: { url: "https://media.example/spot.mpd", mime: "application/dash+xml" },
  "HLS without a file name": { url: "https://media.example/spot", mime: HLS },
  "redirected HLS": { url: "https://media.example/spot", redirect: "https://media.example/9/spot.m3u8", mime: HLS }
};
async function afterAdvert({ firefox = false, element = "own", spot = "file", seen = {}, move = null, again = false, adverts = 1, waiting = {}, frame = 0, loaded = true } = {}) {
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film A", frames: [{ frameId: 3, url: "https://video.example/embed" }] }] });
  let title = "Film A";
  const numbered = number => number ? `?${number}` : "";
  const requests = async when => { for (const name of seen[when] ?? []) await h.network({ url: listOf(name), mime: HLS, frame }); };
  const report = async (...players) => { await h.advance(500); await h.scan({ frame, title, players }); await h.advance(500); };
  const film = (fields = {}) => player({ id: "film", element: "film", title, urls: [], active: false, ...fields });
  const advert = number => player({ id: `advert-${number}`, element: element === "own" ? "over" : "film", title, urls: [SPOTS[spot].url + numbered(number)], played: loaded, adSignals: ["ad-container", "skip-control"] });
  const showing = number => element === "own" ? [film(waiting), advert(number)] : [advert(number)];
  if (frame) await h.scan();
  await report(film(waiting));
  await requests("before");
  for (let number = 0; number < adverts; number += 1) {
    const { url, stream, redirect, mime, unseen } = SPOTS[spot];
    if (!unseen) await h.network({ url: stream ?? url + numbered(number), redirect: redirect && redirect + numbered(number), mime, type: stream ? "xmlhttprequest" : "media", frame });
    await report(...showing(number));
  }
  await requests("during");
  if (seen.during) await report(...showing(adverts - 1));
  if (move) {
    title = "Film B";
    if (move !== "title") await h.sameDocument(NEXT);
    await requests("moved");
    if (again) await report(...showing(adverts - 1));
    await requests("later");
  }
  await requests("after");
  await report(film({ urls: ["blob:https://site.example/film-plays"], active: true, played: true, ...(waiting.urls ? { urls: waiting.urls } : {}) }));
  const { error } = await h.tile("film", { frame });
  return error ?? h.handoffs().at(-1).url;
}

for (const firefox of [false, true]) test(`a film keeps the playlist it requested before advertisements that play files in ${firefox ? "Firefox" : "Chrome"}`, async () => {
  const at = options => afterAdvert({ firefox, ...options });
  for (const element of ["own", "film"]) {
    assert.equal(await at({ element, seen: { before: ["film"] } }), listOf("film"), element);
    assert.equal(await at({ element, seen: { during: ["film"] } }), listOf("film"), `${element}, requested meanwhile`);
    assert.equal(await at({ element, adverts: 3, seen: { before: ["film"] } }), listOf("film"), `${element}, several`);
    assert.equal(await at({ element, seen: { before: ["film"], after: ["next"] } }), listOf("next"), `${element}, one requested after them comes first`);
    assert.equal(await at({ element }), PAGE, `${element}, none requested`);
    assert.equal(await at({ element, seen: { before: ["film", "other"] } }), PAGE, `${element}, two that nothing tells apart`);
  }
  assert.equal(await at({ spot: "redirected file", adverts: 2, seen: { before: ["film"] } }), listOf("film"), "redirected");
  const started = { urls: ["blob:https://site.example/film"], played: true };
  assert.equal(await at({ seen: { before: ["film"] }, waiting: started }), listOf("film"), "in the middle of the film");
});

for (const spot of ["file nobody saw", "mse", "hls", "dash", "HLS without a file name", "redirected HLS"]) test(`the stream of an advertisement never becomes the film's (${spot})`, async () => {
  for (const element of ["own", "film"]) {
    for (const seen of [{}, { before: ["film"] }, { during: ["film"] }]) for (const loaded of [true, false]) {
      assert.equal(await afterAdvert({ element, spot, seen, loaded }), PAGE, JSON.stringify([element, seen, loaded]));
    }
    assert.equal(await afterAdvert({ element, spot, seen: { after: ["film"] } }), listOf("film"), `${element}, requested after it`);
  }
});

// The film's player switches to the quality `high` after the last report that shows it, as `requested` tells; then an
// advertisement plays a file in the film's own element, and the film goes on without a request.
async function afterMidRoll(requested) {
  const h = await openBrowser(), spot = SPOTS.file;
  const lists = async (name, ...parts) => {
    await h.network({ url: listOf(name), mime: HLS });
    await h.send({ channel: "ssdownload-content", event: "manifest", pageUrl: PAGE, manifest: { url: listOf(name), relations: parts.map(part => ({ url: listOf(part), role: "variant" })) } });
  };
  const shows = async fields => { await h.advance(500); await h.scan({ players: [player({ element: "film", played: true, ...fields })] }); await h.advance(500); };
  await lists("film", "low", "high");
  await shows({ id: "1" });
  await requested(lists);
  await h.network({ url: spot.url, mime: spot.mime, type: "media" });
  await shows({ id: "2", urls: [spot.url], adSignals: ["ad-container", "skip-control"] });
  await shows({ id: "3", urls: ["blob:https://site.example/film-goes-on"] });
  await h.advance(1000);
  const { error } = await h.tile("3");
  return { handed: error ?? h.handoffs().at(-1).url, known: h.storage.session.discovery.media.flatMap(([, items]) => items.map(([, item]) => item.url)) };
}

test("a playlist that is dropped takes its qualities along", async () => {
  assert.equal((await afterMidRoll(lists => lists("high"))).handed, PAGE);
});

test("a playlist that stays keeps the qualities a dropped one lists as well", async () => {
  for (const [name, requested] of [["another", async lists => { await lists("another", "high"); await lists("high"); }], ["film", async lists => { await lists("high"); await lists("film", "low", "high"); }]]) {
    const { handed, known } = await afterMidRoll(requested);
    assert.equal(handed, listOf(name));
    assert.ok(known.includes(listOf("high")), name);
  }
});

test("the playlist of a film never survives a move to the next one during the advertisement", async () => {
  for (const element of ["own", "film"]) for (const again of [false, true]) {
    const label = JSON.stringify([element, again]);
    assert.equal(await afterAdvert({ element, move: "address", again, seen: { before: ["a"] } }), NEXT, label);
    assert.equal(await afterAdvert({ element, move: "address", again, seen: { before: ["a"], after: ["b"] } }), listOf("b"), label);
    assert.notEqual(await afterAdvert({ element, move: "address", again, seen: { before: ["a"], moved: ["b"] } }), listOf("a"), label);
    assert.equal(await afterAdvert({ element, move: "title", again, seen: { before: ["a"] } }), PAGE, `${label}, under another title`);
    assert.equal(await afterAdvert({ element, move: "tab", again, frame: 3, seen: { before: ["a"] } }), "https://video.example/embed", `${label}, the page around the player moved`);
  }
});

test("a page that moved before its film was requested keeps the film's playlist", async () => {
  assert.equal(await afterAdvert({ move: "address", again: true, seen: { later: ["b"] } }), listOf("b"));
});

test("a click on the film's button gives the advertisement no title of the page", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "My film | Site" }] });
  const film = id => player({ id, title: "My film", urls: [`https://cdn.example/${id}.mp4`] });
  const advert = player({ id: "ad", title: "My film", urls: ["https://ads.example/spot.mp4"], adSignals: ["ad-server"] });
  for (const { urls: [url] } of [film("1"), film("2"), advert]) await h.network({ url, type: "media", mime: "video/mp4" });
  await h.scan({ title: "My film", players: [film("1"), film("2"), advert] });
  await h.advance(1000);
  await h.tile("1");
  assert.equal(h.handoffs().at(-1).filename, "My film", "one film of several takes it");
  await h.advance(1000);
  await h.click(h.entry(/\bad\b/i));
  assert.deepEqual([h.handoffs().at(-1).url, h.handoffs().at(-1).filename], [advert.urls[0], null]);
});

test("an advertisement never carries the title of the page and is taken by explicit choice alone", async () => {
  const clip = { url: "https://ads.example/clip.mp4", type: "media", mime: "video/mp4" };
  for (const [frame, title] of [[0, "Film"], [3, "Film"], [3, ""]]) {
    const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 3, url: "https://video.example/embed/1" }] }] });
    await h.network({ ...clip, frame });
    await h.scan({ frame, title, players: [player({ title, urls: [clip.url], adSignals: ["ad-server"] })] });
    assert.match(String((await h.tile("1", { frame })).error), /\bad\b/i);
    await h.advance(1000);
    const entry = h.entry(/^1\. /);
    assert.doesNotMatch(entry.title, /Film/);
    await h.click(entry);
    assert.deepEqual(h.handoffs().map(({ url, filename }) => [url, filename]), [[clip.url, null]]);
  }
});

// ---- a page with several players

// A player as content.js reports it; `source` is the address video.js names for the element's blob.
const clip = (id, fields = {}) => player({ id, element: id, title: `Clip ${id}`, urls: [`blob:https://site.example/${id}`], active: false, played: true, ...fields });
const named = (id, fields) => clip(id, { source: listOf(id), ...fields });
// Opens a page, reports `players` before and after the browser requests the playlists of `requested`, and
// resolves to what the tile of the player `asked` hands over.
async function askedFor(asked, players, requested, options) {
  const h = await openBrowser(options);
  await h.scan({ players });
  for (const name of requested) await h.network({ url: listOf(name), mime: HLS });
  await h.advance(500);
  await h.scan({ players });
  const { error } = await h.tile(asked);
  return error ?? h.handoffs().at(-1)?.url;
}

for (const firefox of [false, true]) test(`every player of a page that loads all its playlists at once gets its own in ${firefox ? "Firefox" : "Chrome"}`, async () => {
  // All are requested around one click, in no order that tells which one plays.
  const ids = ["a", "b", "c", "d", "e"], players = ids.map(id => named(id, { active: id === "b" }));
  for (const id of ids) assert.equal(await askedFor(id, players, ["c", "b", "a", "e", "d", "next"], { firefox }), listOf(id));
});

test("a player that names no source is offered as its page, however clear the requests look", async () => {
  // One player plays, and the one playlist that was requested after its play is another's.
  assert.equal(await askedFor("a", [clip("a", { active: true }), clip("b", { played: false })], ["b"]), PAGE);
  assert.equal(await askedFor("a", [clip("a", { active: true }), clip("b")], ["a", "b"]), PAGE, "two played players");
  assert.equal(await askedFor("b", [named("a", { active: true }), clip("b")], ["a", "next"]), PAGE, "beside one that names its source");
});

test("a source a player names but the document never requested is not handed over", async () => {
  assert.equal(await askedFor("a", [named("a", { active: true }), named("b")], ["b", "next"]), PAGE);
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 3, url: "https://embed.example/player" }] }] });
  await h.network({ url: listOf("a"), mime: HLS, frame: 3 });
  await h.scan({ players: [named("a", { active: true }), named("b")] });
  await h.tile("a");
  assert.equal(h.handoffs().at(-1)?.url, PAGE, "requested by another document");
});

test("a lone player hands over the source it names, not the preloaded playlist of the next video", async () => {
  assert.equal(await askedFor("a", [named("a", { active: true })], ["a", "next"]), listOf("a"));
  assert.match(await askedFor("a", [clip("a", { active: true })], ["a", "next"]), /Several streams/);
});

test("an advertisement before the film and the film each hand over what they play", async () => {
  const film = named("film"), advertisement = named("ad", { element: "film", active: true });
  const h = await openBrowser();
  await h.network({ url: listOf("film"), mime: HLS });
  await h.network({ url: listOf("ad"), mime: HLS });
  await h.scan({ players: [advertisement, named("b")] });
  await h.tile("ad");
  assert.equal(h.handoffs().at(-1)?.url, listOf("ad"));
  await h.network({ url: listOf("film"), mime: HLS });
  await h.scan({ players: [{ ...film, active: true }, named("b")] });
  await h.tile("film");
  assert.equal(h.handoffs().at(-1)?.url, listOf("film"));
  // One in an element of its own over the film names nothing and does not get the film.
  assert.equal(await askedFor("over", [clip("over", { active: true }), named("a")], ["a"]), PAGE);
});

test("a player that names a quality hands over the playlist the quality belongs to", async () => {
  const h = await openBrowser(), players = [named("a", { source: listOf("a-high"), active: true }), named("b")];
  for (const name of ["a", "a-high", "b"]) await h.network({ url: listOf(name), mime: HLS });
  await h.send({ channel: "ssdownload-content", event: "manifest", pageUrl: PAGE, manifest: { url: listOf("a"), relations: [{ url: listOf("a-high"), role: "variant" }] } });
  await h.scan({ players });
  await h.tile("a");
  assert.equal(h.handoffs().at(-1)?.url, listOf("a"));
});

test("a silent endless preview that names its source adds no entry", async () => {
  const h = await openBrowser();
  for (const name of ["a", "b"]) await h.network({ url: listOf(name), mime: HLS });
  await h.scan({ players: [named("a", { active: true }), named("b", { loop: true, muted: true })] });
  assert.equal((await h.openPopup()).labels().length, 1);
});

// ---- manifests that hold no film

for (const firefox of [false, true]) test(`a manifest of thumbnails is no stream of the player in ${firefox ? "Firefox" : "Chrome"}`, async () => {
  const thumbnails = "https://cdn.example/opaque/thumbnails", DASH = "application/dash+xml";
  const h = await openBrowser({ firefox });
  await h.network({ url: thumbnails, mime: DASH });
  await h.send({ channel: "ssdownload-content", event: "manifest", pageUrl: PAGE, manifest: { url: thumbnails, kind: "dash", relations: [{ url: thumbnails, role: "image" }] },
    sources: [{ url: thumbnails, contentType: DASH, pageUrl: PAGE }] });
  assert.deepEqual((await h.openPopup()).labels(), [], "before the player starts");
  await h.scan({ players: [player()] });
  await h.tile("1");
  assert.equal(h.handoffs().at(-1)?.url, PAGE, "the film's own manifest is not requested yet");
  await h.restart();
  await h.network({ url: MASTER, mime: HLS });
  await h.tile("1");
  assert.equal(h.handoffs().at(-1)?.url, MASTER);
});

// ---- an answer the worker hears of late

// Firefox can report an answer to the worker after the page has listed the finished request.
const lateAnswer = async (answer, before = async () => {}) => {
  const h = await openBrowser({ firefox: true }), url = "https://ads.example/cdn/manifest/film.m3u8?vmap=1";
  await h.network({ url: MASTER, mime: HLS });
  await h.scan({ players: [player()] });
  await h.network({ url, ...answer, meanwhile: async () => {
    await before(h, url);
    await h.send({ channel: "ssdownload-content", event: "resource", pageUrl: PAGE, sources: [{ url, contentType: "", kind: "url", pageUrl: PAGE }] });
  } });
  const { error } = await h.tile("1");
  return error ?? h.handoffs().at(-1)?.url;
};
for (const [what, answer] of [["an advertisement schedule", { mime: "application/xml" }], ["no content", { status: 204 }]]) {
  test(`${what} at a manifest address is no stream of the player, also when the answer is heard of late`, async () => {
    assert.equal(await lateAnswer(answer), MASTER);
  });
}

test("a second stream heard of late still has to be chosen", async () => {
  for (const answer of [{ mime: HLS }, { status: 304 }, { status: 403, mime: "text/html" }]) assert.match(await lateAnswer(answer), /Several streams/, JSON.stringify(answer));
  const read = (h, url) => h.send({ channel: "ssdownload-content", event: "manifest", pageUrl: PAGE, manifest: { url, relations: [] }, sources: [{ url, contentType: HLS, pageUrl: PAGE }] });
  assert.match(await lateAnswer({ mime: "application/xml" }, read), /Several streams/, "the page read a playlist there, whatever its type says");
});

test("beside a second player a new source ends what was seen before, for both", async () => {
  const beside = (name, fields) => player({ id: `other-${name}`, element: "9", title: "Films", urls: [`blob:https://site.example/other-${name}`], played: true, ...fields });
  const next = async page => {
    await page.report("Films", beside("one"), page.source("a", "Films"));
    await page.requests("a");
    await page.report("Films", beside("one"), page.source("a", "Films"));
  };
  assert.deepEqual(await handedOver(async page => {
    await next(page);
    await page.report("Films", beside("one"), page.source("b", "Films"));
    await page.report("Films", beside("one", { active: false, concealed: true }), page.source("b", "Films"));
  }), [[PAGE, "Films"]], "the playlist can be either player's");
  assert.deepEqual(await handedOver(async page => {
    await next(page);
    await page.report("Films", beside("two"), page.source("a", "Films"));
    await page.requests("a");
    await page.report("Films", page.source("a", "Films"));
  }), [[listOf("a"), "Films"]], "the player that stays requests its playlist again");
});

// ---- what the lists offer

test("audio played without an element in the page is offered in the popup and the picker entry", async () => {
  const episode = "https://cdn.example/episode-12.mp3";
  const h = await openBrowser({ tabs: [{ id: 7, url: "https://podcast.example/", title: "Podcast" }] });
  await h.scan();
  await h.advance(1000);
  await h.network({ url: episode, type: "media", mime: "audio/mpeg" });
  await h.advance(1000);
  assert.ok(h.entry("Choose source (1)…"), "the source menu lists it as well");
  const popup = await h.openPopup();
  assert.equal(popup.labels().length, 1);
  await popup.click(0);
  await h.click(h.entry("Open the download picker…"));
  assert.deepEqual(h.handoffs().map(({ url, kind }) => [url, kind]), [[episode, "audio"], [episode, "audio"]]);
});

// Two cameras in one player: both playlists belong to it, and each is requested again while it plays.
const CAMERAS = ["https://live.example/camera-one.m3u8", "https://live.example/camera-two.m3u8"];
async function openCameras() {
  const h = await openBrowser();
  await h.scan({ players: [player()] });
  for (const url of CAMERAS) await h.network({ url, mime: HLS });
  return h;
}

test("the popup hands over the source that was clicked although the list has changed its order", async () => {
  const h = await openCameras();
  const popup = await h.openPopup();
  assert.equal(new Set(popup.labels()).size, 2, "the user can tell the two apart");
  await h.network({ url: CAMERAS[0], mime: HLS });
  await popup.click(0);
  assert.deepEqual(h.handoffs().map(({ url }) => url), [CAMERAS[0]]);
});

test("a source chosen from the menu after the worker stopped is the one that is handed over", async () => {
  const h = await openCameras();
  await h.advance(1000);
  const second = h.entry(/^2\. Film/);
  await h.restart();
  await h.click(second);
  assert.deepEqual(h.handoffs().map(({ url }) => url), [CAMERAS[1]]);
  assert.deepEqual(h.notices(), []);
  assert.deepEqual(h.entry(/^2\. Film/), second, "the new worker's own menu lists it under the same ID");
});

test("the source menu follows the user to another window", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film A", windowId: 1 }, { id: 8, url: "https://other.example/watch", title: "Film B", windowId: 2 }] });
  await h.scan({ tab: 7, players: [player({ title: "Film A" })] });
  await h.scan({ tab: 8, players: [player({ title: "Film B", urls: ["blob:https://other.example/film"] })] });
  await h.advance(1000);
  assert.ok(h.entry("1. Film A"));
  await h.focusWindow(2);
  await h.click(h.entry("1. Film B"), { tab: 8 });
  assert.deepEqual(h.handoffs().map(({ url }) => url), ["https://other.example/watch"]);
});

test("Firefox offers the page's entries on an overlay inside an embedded player", async () => {
  const h = await openBrowser({ firefox: true });
  await h.scan({ players: [player()] });
  await h.advance(1000);
  const offered = h.menuFor({ frame: true });
  for (const title of ["Download page with SSDownload", "Open the download picker…", "Choose source (1)…", "Allow session cookies for this site", "Open SSDownload"]) {
    assert.ok(offered.includes(title), title);
  }
});

test("the popup says that the page plays protected media", async () => {
  const h = await openBrowser();
  await h.scan({ event: "drm", players: [player()] });
  assert.match((await h.openPopup()).status(), /does not support DRM-protected streams/);
});

// ---- the lines for the app's log

const logged = h => h.calls("log").flatMap(({ request }) => request.events.map(({ event }) => event));
const FILE = { url: "https://files.example/film.mkv" };
async function handSomethingOver(h) {
  await h.click(h.entry("Download link with SSDownload"), { linkUrl: "https://files.example/a.zip" });
  await h.downloads.start(FILE);
  await h.advance(6000);
}

test("in Firefox no log line leaves the browser without the permission for technical data, and nothing else is missing", async () => {
  const allowed = await openBrowser({ firefox: true }), refused = await openBrowser({ firefox: true, technicalData: false });
  for (const h of [allowed, refused]) await handSomethingOver(h);
  assert.ok(logged(allowed).includes("ext.session") && logged(allowed).includes("ext.takeover.ok"));
  assert.deepEqual(logged(refused), []);
  const rest = h => h.nativeCalls().filter(({ type }) => type !== "log").map(({ type, request }) => [type, request?.url]);
  assert.deepEqual(rest(refused), rest(allowed));
  assert.equal(refused.adds().length, 2);
});

test("in Firefox the log follows a change of the permission at once", async () => {
  const h = await openBrowser({ firefox: true });
  await h.advance(6000);
  const before = logged(h).length;
  await h.click(h.entry("Download link with SSDownload"), { linkUrl: "https://files.example/a.zip" });
  await h.allowTechnicalData(false);
  await handSomethingOver(h);
  assert.equal(logged(h).length, before, "not even a line that was waiting is sent");
  await h.restart();
  await h.advance(6000);
  assert.equal(logged(h).length, before, "a new worker knows it too");
  await h.allowTechnicalData(true);
  await h.downloads.start(FILE);
  await h.advance(6000);
  assert.deepEqual(logged(h).slice(before), ["ext.takeover.ok"]);
});

test("in Firefox no log line is sent before the browser has told whether it may, nor one from between two changes", async () => {
  let tell;
  const h = await openBrowser({ firefox: true, technicalData: false, permissionsKnown: new Promise(resolve => { tell = resolve; }) });
  await h.advance(6000);
  assert.deepEqual(logged(h), []);
  tell();
  await h.settle();
  await h.allowTechnicalData(true);
  const link = () => h.click(h.entry("Download link with SSDownload"), { linkUrl: "https://files.example/a.zip" });
  await link();
  await h.allowTechnicalData(false);
  await link();
  await h.allowTechnicalData(true);
  await h.advance(6000);
  assert.deepEqual(logged(h), []);
});

for (const [before, after] of [[true, false], [false, true]]) test(`in Firefox the user's change counts over an older answer that arrives later (${before} to ${after})`, async () => {
  let tell;
  const h = await openBrowser({ firefox: true, technicalData: before, permissionsKnown: new Promise(resolve => { tell = resolve; }) });
  await h.allowTechnicalData(after);
  tell();
  await h.settle();
  await handSomethingOver(h);
  assert.equal(logged(h).includes("ext.takeover.ok"), after);
});

test("Chrome asks for no data permission and keeps its log lines", async () => {
  const h = await openBrowser({ technicalData: false });
  await handSomethingOver(h);
  assert.ok(logged(h).includes("ext.takeover.ok"));
});

// ---- subtitles

for (const firefox of [false, true]) test(`the worker knows a subtitle by the request the document made (${firefox ? "Firefox" : "Chrome"})`, async () => {
  const h = await openFilm({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 2, url: "https://ads.example/" }] }] });
  const known = async (url, frame = 0) => (await h.send({ channel: "ssdownload-content", event: "subtitle", url }, 7, frame))?.observed === true;
  const url = "https://cdn.example/film.en.vtt";
  assert.equal(await known(url), false);
  await h.network({ url, mime: "text/vtt" });
  assert.deepEqual([await known(url), await known(url, 2), await known(`${url}?other`)], [true, false, false]);
});

const PRIVATE = ["http://localhost/a.vtt", "http://app.localhost:8080/a.vtt", "http://127.0.0.1/a.vtt", "http://0x7f.1/a.vtt", "http://10.0.0.1/a.vtt", "http://172.16.0.1/a.vtt",
  "http://192.168.1.1/a.vtt", "http://169.254.169.254/a.vtt", "http://100.64.0.1/a.vtt", "http://0.0.0.0/a.vtt", "http://[::1]/a.vtt", "http://[::]/a.vtt", "http://[fd12::1]/a.vtt",
  "http://[fe80::1]/a.vtt", "http://[::ffff:127.0.0.1]/a.vtt", "http://[64:ff9b::192.168.1.1]/a.vtt", "http://router/a.vtt", "http://nas.local./a.vtt"];
const PUBLIC = ["https://cdn.example/a.vtt", "http://172.32.0.1/a.vtt", "http://192.0.3.1/a.vtt", "http://[2606:4700::1]/a.vtt", "http://[::ffff:8.8.8.8]/a.vtt", "https://local.example/a.vtt"];
for (const [page, offered] of [[PAGE, PUBLIC], ["http://192.168.1.5/watch", [...PRIVATE, ...PUBLIC]], ["http://localhost:8080/watch", [...PRIVATE, ...PUBLIC]]]) {
  test(`a page at ${new URL(page).host} names the subtitles it could load itself`, async () => {
    const h = await openBrowser({ tabs: [{ id: 7, url: page, title: "Film" }] });
    const film = "https://cdn.example/film.mp4", tracks = [...PRIVATE, ...PUBLIC].map(url => ({ url, language: "en", label: "", kind: "subtitles" }));
    await h.scan({ players: [player({ urls: [film], tracks })], sources: [{ url: film, contentType: "video/mp4", playerId: "1" }] });
    await h.tile("1");
    assert.deepEqual(h.handoffs().at(-1).external_subtitles.map(({ url }) => url), offered.map(url => new URL(url).href));
  });
}

// ---- session cookies

test("the cookies of an embedded player's site are allowed by that site's name", async () => {
  const embed = "https://player.site.example/embed/1";
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 2, url: embed }] }] });
  h.cookies.push({ name: "sid", value: "fixture", domain: "player.site.example", path: "/", storeId: "0", secure: true, hostOnly: true });
  await h.scan({ frame: 2, players: [player({ urls: ["blob:https://player.site.example/film"] })] });
  await h.advance(1000);
  await h.click(h.entry("Allow session cookies for player.site.example"), { frameId: 2, frameUrl: embed });
  await h.tile("1", { frame: 2 });
  await h.click(h.entry("Remove session permission for player.site.example"));
  await h.tile("1", { frame: 2 });
  assert.deepEqual(h.handoffs().map(({ url, session_cookies: jar }) => [url, jar?.map(cookie => cookie.name)]), [[embed, ["sid"]], [embed, undefined]]);
  assert.ok(h.entry("Allow session cookies for site.example"), "the tab's own site is told apart by its name");
});

test("cookies allowed in an incognito tab are not remembered beyond the browser session", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", incognito: true }] });
  h.cookies.push({ name: "sid", value: "fixture", domain: "site.example", path: "/", storeId: "1", secure: true, hostOnly: true });
  await h.scan({ players: [player()] });
  await h.click(h.entry("Allow session cookies for this site"));
  assert.equal(JSON.stringify(h.storage.local).includes("site.example"), false, "nothing on disk names the site");
  await h.tile("1");
  assert.deepEqual(h.handoffs().at(-1)?.session_cookies?.map(cookie => cookie.name), ["sid"]);
});

test("cookies allowed in an incognito tab leave the site's regular tabs as they were", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film" }, { id: 8, url: PAGE, title: "Film", active: false, incognito: true }] });
  await h.scan({ players: [player()] });
  await h.click(h.entry("Allow session cookies for this site"), { tab: 8 });
  const reply = await h.tile("1");
  assert.equal(reply.error, undefined);
  assert.equal(h.handoffs().at(-1)?.session_cookies, undefined);
});

for (const firefox of [false, true]) test(`cookie consent of a private window that is on the disk is dropped at the start (${firefox ? "Firefox" : "Chrome"})`, async () => {
  const storeId = firefox ? "firefox-private" : "1";
  const h = await openBrowser({ firefox, tabs: [{ id: 7, url: PAGE, title: "Film", incognito: true, ...(firefox ? { cookieStoreId: storeId } : {}) },
    { id: 8, url: "https://news.example/", active: false }] });
  h.cookies.push({ name: "sid", value: "fixture", domain: "site.example", path: "/", storeId, secure: true, hostOnly: true });
  await h.click(h.entry(/^Allow session cookies/), { tab: 8 });
  h.storage.local.sessionScopes.push({ site: "https://site.example", storeId, grantedAt: 1 });
  await h.restartBrowser();
  assert.deepEqual(h.storage.local.sessionScopes.map(scope => scope.site), ["https://news.example"]);
  await h.scan({ players: [player()] });
  await h.tile("1");
  assert.equal(h.handoffs().length, 1);
  assert.equal(h.handoffs()[0].session_cookies, undefined);
});

test("a site hidden in an incognito tab is hidden there alone, and only until the browser closes", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", incognito: true }, { id: 8, url: PAGE, title: "Film", active: false }] });
  const asked = tab => h.send({ channel: "ssdownload-content", event: "usage-modes" }, tab);
  const popup = await h.openPopup();
  await popup.hideSite(true);
  assert.equal(JSON.stringify(h.storage.local).includes("site.example"), false, "nothing on disk names the site");
  assert.equal((await h.openPopup()).siteHidden(), true);
  assert.deepEqual([(await asked(7)).hiddenInPrivate, (await asked(8)).hiddenInPrivate], [true, false]);
  assert.equal(h.tabMessages.filter(message => message.command === "usage-modes" && message.tabId === 7).at(-1)?.hiddenInPrivate, true, "the open page hears it at once");

  await (await h.openPopup()).hideSite(false);
  assert.equal((await asked(7)).hiddenInPrivate, false);
  await h.send({ channel: "ssdownload-content", event: "hide-site" });
  assert.equal((await asked(7)).hiddenInPrivate, true, "the tile's own menu does the same");
  assert.equal(JSON.stringify(h.storage.local).includes("site.example"), false);

  await h.restartBrowser();
  assert.equal((await asked(7)).hiddenInPrivate, false);
});

test("a site a regular tab hid can be shown again from an incognito tab", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", incognito: true }] });
  h.storage.local.hiddenHosts = ["site.example"];
  const popup = await h.openPopup();
  assert.equal(popup.siteHidden(), true);
  await popup.hideSite(false);
  assert.equal(popup.siteHidden(), false);
  assert.deepEqual(h.storage.local.hiddenHosts, []);
});

// ---- what browsing alone sends

test("browsing alone tells the desktop neither a page nor the host of its media", async () => {
  const h = await openBrowser({ tabs: [{ id: 7, url: PAGE, title: "Film", frames: [{ frameId: 2, url: "https://player.example/embed" }] }] });
  await h.network({ url: "https://cdn.example/clip.mp4", type: "media", mime: "video/mp4" });
  await h.scan({ players: [player({ urls: [], active: false, visible: false })] });
  await h.scan({ frame: 2, players: [player({ urls: [], active: false, visible: false })] });
  await h.advance(10000);
  const told = JSON.stringify(h.nativeCalls());
  for (const host of ["site.example", "player.example", "cdn.example"]) assert.equal(told.includes(host), false, host);
});

test("only a page whose player gave no source tells the desktop so, not every page of a new worker", async () => {
  const limits = async fields => {
    const h = await openBrowser();
    await h.restart();
    // The page reports what its scripts can observe before its first scan.
    await h.send({ channel: "ssdownload-content", event: "observation-capabilities", documentId: "doc-7", pageUrl: PAGE, capabilities: { performanceResourceUrl: true, responseCloning: true } });
    await h.scan(fields);
    await h.sameDocument(`${PAGE}#comments`, { hash: true });
    await h.scan(fields);
    await h.advance(10000);
    return h.calls("log").flatMap(action => action.request.events).filter(entry => entry.event === "ext.observe.limit").map(entry => entry.detail);
  };
  assert.deepEqual(await limits({}), []);
  assert.deepEqual(await limits({ signals: { embeds: [], hiddenEmbeds: ["https://player.example/embed/1"], containers: false, playerScripts: false } }), [],
    "a hidden embed is no player that failed");
  const [detail, ...more] = await limits({ players: [player({ urls: [], active: false, visible: false })] });
  assert.match(detail, /players=1\b/);
  assert.deepEqual(more, []);
});

test("a page's log lines stay in the browser while detection is off and in incognito tabs", async () => {
  const line = { channel: "ssdownload-content", event: "log", events: [{ event: "ext.observe.limit", level: "warn", outcome: "failed", code: "SSD-EXT-010", detail: "players=1" }] };
  const delivered = async (options, before) => {
    const h = await openBrowser(options);
    await before?.(h);
    await h.send(line);
    await h.advance(10000);
    return h.calls("log").flatMap(action => action.request.events).filter(entry => entry.event === "ext.observe.limit").length;
  };
  assert.equal(await delivered({}), 1);
  assert.equal(await delivered({ tabs: [{ id: 7, url: PAGE, incognito: true }] }), 0, "incognito");
  assert.equal(await delivered({}, async h => { h.storage.local.detectionEnabled = false; await h.restart(); await h.settle(); }), 0, "detection off");
});

test("no process is started for the log of a desktop that is closed", async () => {
  const hidden = player({ urls: [], active: false, visible: false });
  const closed = await openBrowser({ running: false });
  await closed.scan({ players: [hidden] });
  await closed.advance(20000);
  assert.equal(closed.calls("log").length, 0);

  // Closed since the last answer: the one attempt that finds it out is not repeated.
  const closing = await openBrowser();
  await closing.advance(10000);
  const before = closing.calls("log").length;
  closing.desktop.running = false;
  await closing.scan({ players: [hidden] });
  await closing.advance(10000);
  assert.equal(closing.calls("log").length - before, 1);
});

test("a playlist the page has already described is not requested a second time", async () => {
  const h = await openFilm();
  const low = "https://cdn.example/film/low.m3u8";
  await h.scan({ event: "manifest", players: [player()], manifest: { url: MASTER, kind: "hls", relations: [{ url: low, role: "variant" }], children: [low] },
    sources: [{ url: MASTER, contentType: HLS, pageUrl: PAGE }] });
  await h.advance(10000);
  assert.deepEqual(h.fetches, []);
});

test("a playlist seen in an incognito tab is never requested by the worker", async () => {
  const h = await openFilm({ tabs: [{ id: 7, url: PAGE, title: "Film", incognito: true }] });
  await h.advance(10000);
  assert.deepEqual(h.fetches, []);
});

// ---- a link added again

test("a link is added again an hour later, and a quick repeat says that it is queued already", async () => {
  const h = await openBrowser();
  const add = () => h.click(h.entry("Download link with SSDownload"), { linkUrl: "https://files.example/report.pdf" });
  await add();
  await add();
  assert.equal(h.adds().length, 1);
  assert.deepEqual(h.notices(), ["This download is already in the queue."]);
  await h.advance(3600000);
  await add();
  assert.equal(h.adds().length, 2);
  assert.notEqual(h.adds()[1].request_id, h.adds()[0].request_id);
});
