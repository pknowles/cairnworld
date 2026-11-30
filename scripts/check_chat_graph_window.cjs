const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser, releaseOnNavigation } = require("./browser_check.cjs");

// A graph of 400 chats in one chain, longer than the window the graph holds. The page shell and the
// inspection routes are the real server's; the player-chat socket is a fake that only says the player can act, as
// in check_chat_graph.cjs.
const world = fixture.long_graph_world_id;
const chain = fixture.long_graph_chats; // oldest first
const late = fixture.long_graph_late; // a child of the oldest chat made after the whole chain: the newest chat
const PAGE = 50;
// The rows a window holds in the graph's scroll area as it is now (`window_rows` in chat_graph_state.rs): two pages
// more than are visible, or twice as many as are visible.
const windowRows = tab => tab.evaluate(() => {
  const visible = Math.ceil(document.querySelector("[data-chat-graph-scroll]").clientHeight / 24) + 1;
  return Math.min(1000, Math.max(visible + 100, 2 * visible));
});
// Opens the graph and waits for its first window.
async function openNewest(tab, settled, base) {
  await tab.goto(`${base}?inspect=chats`);
  await tab.locator("[data-chat]").first().waitFor();
  await settled();
  const rows = await windowRows(tab);
  assert.equal((await chatsShown(tab)).length, rows, "the graph opens with a window sized for its view");
  return rows;
}
const inspectPath = `/world/${world}/inspect/events`;

// Requests for the world's agent list: the graph needs none, because it carries the names of what it shows.
let agentRequests = 0;

const server = createServer((request, response) => {
  const path = new URL(request.url, "http://localhost").pathname;
  if (path.endsWith("/inspect/agents")) agentRequests++;
  const data = path === "/" ? { world_id: world, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  if (request.url === inspectPath) {
    return forwardWebSocket(server, inspectPath)(request, socket, head);
  }
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

checkBrowser(server, async (tab, port) => {
  // Records what the page's live inspection socket says, so the check can wait for the change the server sends when
  // the socket becomes active: the graph reads again after it, or reads after it was sent, whichever way round
  // the page's mounting and the socket go.
  await tab.addInitScript(() => {
    const OriginalWebSocket = window.WebSocket;
    window.__inspectMessages = [];
    window.WebSocket = class extends OriginalWebSocket {
      constructor(url, protocols) {
        super(url, protocols);
        if (String(url).includes("/inspect/events")) this.addEventListener("message", event => window.__inspectMessages.push(event.data));
      }
    };
  });
  const base = `http://127.0.0.1:${port}/`;
  let requests = [];
  const inflight = new Set();
  let idle = null;
  const done = request => {
    inflight.delete(request);
    if (inflight.size === 0 && idle) {
      idle();
      idle = null;
    }
  };
  tab.on("request", request => {
    const url = new URL(request.url());
    if (!url.pathname.endsWith("/inspect/chats")) return;
    requests.push(url.search);
    inflight.add(request);
  });
  tab.on("requestfinished", done);
  tab.on("requestfailed", done);
  releaseOnNavigation(tab, inflight, done);
  // Resolves when no window request is on its way; fails, naming them, if one is still on its way after 20 s, which
  // is far longer than any answer takes and is a request that will never end.
  const requestsEnd = () => new Promise((resolve, reject) => {
    const deadline = setTimeout(() => reject(new Error(`window requests still on their way after 20 s: ${[...inflight].map(request => request.url())}`)), 20000);
    idle = () => { clearTimeout(deadline); resolve(); };
  });
  // The graph is open, its socket has said it is listening, no window request is on its way, and the graph no longer
  // says it is loading: a request can end well before a busy page has taken its reply and asked for what follows. Two
  // frames after that, the page has drawn and scrolled.
  const idleGraph = () => !document.querySelector('aside [role="status"]')?.textContent;
  const settled = async () => {
    await tab.waitForFunction(() => window.__inspectMessages.length > 0);
    for (;;) {
      if (inflight.size > 0) await requestsEnd();
      await tab.waitForFunction(idleGraph);
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      if (inflight.size === 0 && await tab.evaluate(idleGraph)) return;
    }
  };
  // Where every chat is, as the server fixed it: the page must draw each chat there in every window it shows.
  const placed = await realPositions();

  const rows = await openNewest(tab, settled, base);
  const opened = requests.length;
  let seen = await chatsShown(tab);
  assert.equal(seen.at(-1), late, "opened at the newest chat");
  await checkDots(tab, placed);

  // Scrolling to the top reads a window with a page more at that end. The graph never holds more than its window,
  // so the newest chats are the ones dropped.
  for (let page = 1; page <= 5; page++) {
    const before = JSON.stringify(seen);
    await Promise.all([
      tab.waitForResponse(response => response.url().includes("/inspect/chats?") && response.url().includes("from=")),
      tab.evaluate(() => { document.querySelector("[data-chat-graph-scroll]").scrollTop = 0; }),
    ]);
    await tab.waitForFunction(before => JSON.stringify([...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat)) !== before, before);
    seen = await chatsShown(tab);
    assert.equal(seen.length, rows, `after ${page} older pages the graph holds its window`);
    assert.equal(chain.indexOf(seen[0]), chain.indexOf(JSON.parse(before)[0]) - PAGE, "a page is added at the top");
    assert.deepEqual(seen, [...seen].sort((a, b) => a - b), "the chats are in order, oldest at the top");
    await checkDots(tab, placed);
  }
  assert.ok(!seen.includes(late), "the newest chats were dropped when older pages were added");
  assert.equal(requests.length - opened, 5, "one request for each older page");
  const elements = await tab.evaluate(() => document.querySelectorAll("[data-chat-graph] *").length);
  assert.ok(elements < rows * 12, `the drawing holds the window and not the history: ${elements} elements`);

  // Scrolling to the bottom reads a window with a page more there, and what was on screen stays where it was.
  let release;
  const held = new Promise(resolve => { release = resolve; });
  let reached;
  const heldRoute = new Promise(resolve => { reached = resolve; });
  let holding = true;
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), async route => {
    if (holding) {
      holding = false;
      reached(route);
      await held;
    }
    await route.continue();
  });
  const beforeNewer = JSON.stringify(seen);
  await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = pane.scrollHeight; });
  await heldRoute;
  const anchor = await firstLabelOnScreen(tab);
  release();
  await tab.waitForFunction(before => JSON.stringify([...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat)) !== before, beforeNewer);
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    const pane = document.querySelector("[data-chat-graph-scroll]");
    return label ? label.getBoundingClientRect().top - pane.getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.notEqual(moved, null, "the chat that was on screen is still drawn");
  assert.ok(Math.abs(moved) <= 2, `what was on screen moved by ${moved}px when a newer page was added`);
  assert.ok((await chatsShown(tab)).length <= rows);
  await checkDots(tab, placed);

  // A link to a chat deep in the history reads one window around it, not the pages between the newest chat and it.
  for (const target of [chain[200], chain[0]]) {
    requests = [];
    await tab.goto(`${base}?inspect=chats&chat=${target}`);
    await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(target));
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.deepEqual(requests[0], `?limit=${await windowRows(tab)}&around=${target}`, "one request for the chats around the linked chat");
    assert.ok(requests.slice(1).every(search => search.includes("from=")), "and only windows from a row after it, however deep the chat is");
    const shown = await chatsShown(tab);
    assert.ok(shown.length <= rows && shown.includes(target));
    await checkDots(tab, placed);
  }

  // The edge from the oldest chat to its late child is 400 rows long. In a window around the middle of the chain it is
  // one vertical line through the window, whose ends are far outside it, and the drawing clips it.
  await tab.goto(`${base}?inspect=chats&chat=${chain[200]}`);
  await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(chain[200]));
  await checkLongEdgeIsClipped(tab, chain[200]);
  await readingOlderChats(tab, settled, base);
  await heldReplyAfterScrollingUp(tab, settled, base);
  for (const asked of ["top", "bottom"]) await heldPageAfterScrollingAway(tab, settled, base, asked);
  await backFromHistory(tab, settled, base);
  await forwardAfterBrowserBack(tab, settled, base);
  await resizing(tab, settled, base, () => requests);
  await pagesLoadWhileChatsKeepComing(tab, settled, base);
  for (const from of ["bottom", "middle"]) await scrollBeforeThePlaceIsPutBack(tab, settled, base, from);
  // The graph, opened, linked to, scrolled and updated live above, asked for no agent list. The Agents tab does ask,
  // so the count can tell the difference.
  assert.equal(agentRequests, 0, "the graph reads no agent list");
  const listRead = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/agents"));
  await tab.goto(`${base}?inspect=agents`);
  await listRead;
  assert.equal(agentRequests, 1, "the Agents tab reads the list once when it opens");
});

// The long edge's line is in the window, whole, and shows only inside the drawing.
async function checkLongEdgeIsClipped(tab, target) {
  const found = await tab.evaluate(([late, target]) => {
    const pieces = [...document.querySelectorAll(`svg path[data-edge-piece^="${late}-0-"][data-layer="vertical"]`)];
    const svg = document.querySelector("[data-chat-graph] svg");
    const [, top, , height] = svg.getAttribute("viewBox").split(" ").map(Number);
    const spans = pieces.map(piece => {
      const [, y1, y2] = /^M[\d.]+ ([\d.]+)V([\d.]+)$/.exec(piece.getAttribute("d")).map(Number);
      return { y1, y2, x: Number(/^M([\d.]+) /.exec(piece.getAttribute("d"))[1]) };
    });
    const through = spans.find(span => Math.min(span.y1, span.y2) < top && Math.max(span.y1, span.y2) > top + height);
    // Where the line is at the linked chat's row, hit-tested at the place it is drawn on screen.
    let hit = null;
    if (through) {
      document.querySelector(`[data-chat="${target}"]`).scrollIntoView({ block: "center" });
      const row = Number(document.querySelector(`circle[data-node-chat="${target}"]`).getAttribute("cy"));
      const point = new DOMPoint(through.x, row).matrixTransform(svg.getScreenCTM());
      hit = document.elementFromPoint(point.x, point.y)?.dataset?.edgePiece ?? null;
    }
    return { pieces: pieces.length, through: Boolean(through), hit, overflow: getComputedStyle(svg).overflow, svgHeight: svg.getBoundingClientRect().height, rows: document.querySelectorAll("[data-chat]").length, top, height };
  }, [late, String(target)]);
  assert.ok(found.through, `the long edge has a vertical line through the window, both ends outside it: ${JSON.stringify(found)}`);
  assert.ok(found.hit?.startsWith(`${late}-0-`), `the long edge is drawn in the window: ${JSON.stringify(found)}`);
  assert.equal(found.overflow, "hidden", "the drawing clips what is outside its window");
  assert.ok(Math.abs(found.svgHeight - found.rows * 24) < 1, `the drawing is as tall as the window's rows, not as long as the edge: ${JSON.stringify(found)}`);
}

// A reader of older chats in a full window at the newest end keeps what they are reading when a chat is made: the
// window is not slid under them, and the chat made is loaded when they scroll down to it.
async function readingOlderChats(tab, settled, base) {
  const rows = await openNewest(tab, settled, base);
  await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = pane.scrollHeight / 2; });
  await settled();
  const before = await chatsShown(tab);
  assert.equal(before.length, rows);
  assert.equal(before.at(-1), late, "a full window that ends at the newest chat");
  const anchor = await firstLabelOnScreen(tab);
  const heard = await tab.evaluate(() => window.__inspectMessages.filter(message => message.includes("data_changed")).length);
  const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources: [] }) });
  assert.equal(response.status, 200);
  const made = await response.json();
  await tab.waitForFunction(count => window.__inspectMessages.filter(message => message.includes("data_changed")).length > count, heard);
  await settled();
  assert.deepEqual(await chatsShown(tab), before, "the rows the reader is reading are not slid away by a chat made");
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `what the reader was reading moved by ${moved}px`);
  // Scrolling down to the bottom loads the chat that was made.
  await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = pane.scrollHeight; });
  await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`), String(made));
}

// A reply to a read made while the reader was at the bottom slides a full window to the newest rows, dropping the
// oldest. The reader may have scrolled up while it was on its way: what they are reading must stay drawn and still.
async function heldReplyAfterScrollingUp(tab, settled, base) {
  await openNewest(tab, settled, base);
  let release;
  const held = new Promise(resolve => { release = resolve; });
  let reached;
  const arrived = new Promise(resolve => { reached = resolve; });
  const hold = async route => {
    reached();
    await held;
    await route.continue();
  };
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), hold);
  const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources: [] }) });
  assert.equal(response.status, 200);
  await arrived;
  await tab.evaluate(() => { document.querySelector("[data-chat-graph-scroll]").scrollTop = 0; });
  const anchor = await firstLabelOnScreen(tab);
  release();
  await settled();
  await tab.unroute(url => url.pathname.endsWith("/inspect/chats"), hold);
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `what the reader scrolled up to read moved by ${moved}px (null: no longer drawn)`);
}

// A page asked for at one end of a full window drops as many rows from the other. The reader may have scrolled to that
// other end while the page was on its way: what they are reading then must stay drawn and still. Rows far from what
// is on screen are meant to be dropped; the rows on screen never are. `asked` is the end that asks for the page.
async function heldPageAfterScrollingAway(tab, settled, base, asked) {
  if (asked === "top") {
    await openNewest(tab, settled, base);
  } else {
    // A window with newer chats still to load.
    await tab.goto(`${base}?inspect=chats&chat=${chain[200]}`);
    await tab.locator(`[data-chat="${chain[200]}"]`).waitFor();
    await settled();
  }
  const scrollTo = end => tab.evaluate(end => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = end === "top" ? 0 : end === "bottom" ? pane.scrollHeight : pane.scrollHeight / 2; }, end);
  await scrollTo("middle");
  await settled();
  let release;
  const held = new Promise(resolve => { release = resolve; });
  let reached;
  const arrived = new Promise(resolve => { reached = resolve; });
  let holding = true;
  const hold = async route => {
    if (holding) {
      holding = false;
      reached();
      await held;
    }
    await route.continue();
  };
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), hold);
  await scrollTo(asked);
  await arrived;
  await scrollTo(asked === "top" ? "bottom" : "top");
  const anchor = await firstLabelOnScreen(tab);
  release();
  await settled();
  await tab.unroute(url => url.pathname.endsWith("/inspect/chats"), hold);
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `what the reader scrolled to while the page asked at the ${asked} was on its way moved by ${moved}px (null: no longer drawn)`);
}

// Back from a chat's history returns to what was being read, though chats have been made meanwhile: the same first
// chat at the same pixel offset, in a window read around it, however deep it was and however the pane had been
// scrolled.
async function backFromHistory(tab, settled, base) {
  const target = chain[200];
  await tab.goto(`${base}?inspect=chats&chat=${target}`);
  await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(target));
  await settled();
  await tab.evaluate(() => { document.querySelector("[data-chat-graph-scroll]").scrollTop -= 137; });
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const anchor = await firstLabelOnScreen(tab);
  await tab.locator(`[data-chat="${chain[205]}"]`).click();
  await tab.waitForURL(url => new URL(url).searchParams.get("inspect") === "history");
  await makeChats(3);
  await tab.goBack();
  await tab.waitForFunction(() => document.querySelectorAll("[data-chat]").length > 0);
  await settled();
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `Back returned ${moved === null ? "to a window without" : `${moved}px from`} the chat that was being read`);
}

async function makeChats(count) {
  for (let made = 0; made < count; made++) {
    const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources: [] }) });
    assert.equal(response.status, 200);
  }
}

// Leaving the graph by the browser's Back button, not by a link, and coming Forward again returns to the chat and
// pixel offset that were being read: the position is kept as it is read, not only when a link is followed.
async function forwardAfterBrowserBack(tab, settled, base) {
  await tab.goto(`${base}?inspect=objects`);
  await tab.locator("aside").getByRole("button", { name: "GM chats", exact: true }).click();
  await tab.locator("[data-chat]").first().waitFor();
  await settled();
  await Promise.all([
    tab.waitForResponse(response => response.url().includes("/inspect/chats?") && response.url().includes("from=")),
    tab.evaluate(() => { document.querySelector("[data-chat-graph-scroll]").scrollTop = 0; }),
  ]);
  await settled();
  await tab.evaluate(() => new Promise(resolve => {
    const pane = document.querySelector("[data-chat-graph-scroll]");
    pane.addEventListener("scrollend", resolve, { once: true });
    pane.scrollTop += 321;
  }));
  const anchor = await firstLabelOnScreen(tab);
  await tab.goBack();
  await tab.waitForURL(url => new URL(url).searchParams.get("inspect") === "objects");
  await makeChats(3);
  await tab.goForward();
  await tab.waitForURL(url => new URL(url).searchParams.get("inspect") === "chats");
  await tab.waitForFunction(() => document.querySelectorAll("[data-chat]").length > 0);
  await settled();
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `Forward returned ${moved === null ? "to a window without" : `${moved}px from`} the chat that was being read`);
}

// A taller view takes a larger window and keeps on screen what was being read; one at the newest chats stays at
// them. A much taller one also brings the edges of the window into view, so pages load while the window is resized.
async function resizing(tab, settled, base, requested) {
  const size = tab.viewportSize();
  await tab.setViewportSize({ width: size.width, height: 500 });
  await tab.goto(`${base}?inspect=chats&chat=${chain[200]}`);
  await tab.locator(`[data-chat="${chain[200]}"]`).waitFor();
  await settled();
  const small = await windowRows(tab);
  // Not so much taller that the rows below what is being read run out: nothing moves.
  const anchor = await firstLabelOnScreen(tab);
  const before = requested().length;
  await tab.setViewportSize({ width: size.width, height: 1300 });
  const taller = await windowRows(tab);
  assert.ok(taller > small, `a taller view holds more rows: ${small} to ${taller}`);
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, taller);
  await settled();
  assert.deepEqual(requested().slice(before), [`?limit=${taller}&around=${anchor.chat}`], "one window around what was being read");
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.ok(moved !== null && Math.abs(moved) <= 2, `resizing moved what was being read by ${moved}px`);
  // Taller than the rows loaded: the window ends at its new size, whatever loads while it is resized.
  await tab.setViewportSize({ width: size.width, height: 3000 });
  const tall = await windowRows(tab);
  assert.ok(tall > taller + PAGE);
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, tall);
  await settled();
  // At the newest chats, a resize stays at them.
  await openNewest(tab, settled, base);
  await tab.setViewportSize({ width: size.width, height: 500 });
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, small);
  await settled();
  await tab.setViewportSize({ width: size.width, height: 3000 });
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, tall);
  await settled();
  assert.ok(await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); return pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; }), "a graph at its bottom stays there when resized");
  await tab.setViewportSize(size);
}

// Chats made faster than the graph can read them, so that every reply finds the graph already out of date, must not
// stop scrolling from loading: each reply here is given to the page only after another chat has been made and the
// page told of it, so a read again is always waiting to follow.
async function pagesLoadWhileChatsKeepComing(tab, settled, base) {
  await openNewest(tab, settled, base);
  await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = pane.scrollHeight / 2; });
  await settled();
  const heard = () => tab.evaluate(() => window.__inspectMessages.filter(message => message.includes("data_changed")).length);
  const makeChat = async () => {
    const before = await heard();
    const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources: [] }) });
    assert.equal(response.status, 200);
    await tab.waitForFunction(before => window.__inspectMessages.filter(message => message.includes("data_changed")).length > before, before);
  };
  let coming = true;
  const overtaken = async route => {
    if (!coming) return route.continue();
    const response = await route.fetch();
    await makeChat();
    await route.fulfill({ response });
  };
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), overtaken);
  await makeChat();
  const ends = () => tab.evaluate(() => { const labels = [...document.querySelectorAll("[data-chat]")]; return [Number(labels[0].dataset.chat), Number(labels[labels.length - 1].dataset.chat)]; });
  for (const [end, index, further] of [["top", 0, (now, then) => now < then], ["bottom", 1, (now, then) => now > then]]) {
    for (let page = 1; page <= 2; page++) {
      const before = (await ends())[index];
      await tab.evaluate(end => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = end === "top" ? 0 : pane.scrollHeight; }, end);
      const deadline = Date.now() + 8000;
      while (!further((await ends())[index], before)) {
        assert.ok(Date.now() < deadline, `scrolling to the ${end} loaded nothing while chats kept coming (page ${page})`);
        await tab.evaluate(() => new Promise(requestAnimationFrame));
      }
    }
  }
  coming = false;
  await settled();
  await tab.unroute(url => url.pathname.endsWith("/inspect/chats"), overtaken);
}

// A reader may scroll after new rows are given to the page and before the frame that keeps their place: the scroll
// stands, whether they were in the middle or following the newest chats. Here that frame is held back until the
// reader has scrolled.
async function scrollBeforeThePlaceIsPutBack(tab, settled, base, from) {
  await openNewest(tab, settled, base);
  if (from === "middle") await tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); pane.scrollTop = pane.scrollHeight / 2; });
  await settled();
  await tab.evaluate(() => {
    const original = window.requestAnimationFrame.bind(window);
    window.__frames = [];
    window.requestAnimationFrame = callback => { window.__frames.push(callback); return 0; };
    window.__releaseFrames = () => { window.requestAnimationFrame = original; for (const callback of window.__frames.splice(0)) original(callback); };
  });
  const answered = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/chats"));
  assert.equal((await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources: [] }) })).status, 200);
  await answered;
  await tab.waitForFunction(() => window.__frames.length > 0);
  const scrolled = await tab.evaluate(() => {
    const pane = document.querySelector("[data-chat-graph-scroll]");
    pane.scrollTop -= 400;
    const at = pane.scrollTop;
    window.__releaseFrames();
    return at;
  });
  await settled();
  const now = await tab.evaluate(() => document.querySelector("[data-chat-graph-scroll]").scrollTop);
  assert.ok(Math.abs(now - scrolled) <= 2, `the reader's scroll from the ${from} to ${scrolled}px was undone: the graph is at ${now}px`);
}

// The row and column of every chat, and the group each line is drawn in, from the real route, in windows of 200.
async function realPositions() {
  const positions = new Map();
  positions.groups = new Map();
  for (let from = 0; ; from += 200) {
    const response = await fetch(`${fixture.base}/world/${world}/inspect/chats?limit=200&from=${from}`, { headers: { cookie: fixture.cookie } });
    assert.equal(response.status, 200, await response.clone().text());
    const window = await response.json();
    for (const chat of window.chats) positions.set(chat.chat_id, [chat.column * 16 + 8, (chat.row + 0.5) * 24]);
    for (const edge of window.edges) positions.groups.set(`${edge.chat_id}-${edge.ordinal}`, edge.group_id);
    if (window.end_row > window.latest_row) return positions;
  }
}

// Every dot on the page is where the server fixed its chat, and every piece of a line is in the group the server says
// travels along that line, in whatever window the page holds.
async function checkDots(tab, placed) {
  const dots = await tab.locator("svg circle[data-node-chat]").evaluateAll(circles => circles.map(circle => [Number(circle.dataset.nodeChat), Number(circle.getAttribute("cx")), Number(circle.getAttribute("cy"))]));
  assert.ok(dots.length > 0);
  for (const [chat, x, y] of dots) assert.deepEqual([x, y], placed.get(chat), `chat ${chat} is drawn where the server placed it`);
  const pieces = await tab.locator("svg path[data-edge-piece]").evaluateAll(paths => paths.map(path => [path.dataset.edgePiece.split("-").slice(0, 2).join("-"), Number(path.dataset.group)]));
  assert.ok(pieces.length > 0);
  for (const [edge, group] of pieces) {
    if (placed.groups.has(edge)) assert.equal(group, placed.groups.get(edge), `line ${edge} keeps its group's colour in this window`);
  }
  assert.ok(pieces.some(([edge]) => placed.groups.has(edge)), "the window's lines are among those compared");
}

async function chatsShown(tab) {
  return tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat));
}

// The first chat label that is on screen and how far below the pane's top it is.
async function firstLabelOnScreen(tab) {
  return tab.evaluate(() => {
    const pane = document.querySelector("[data-chat-graph-scroll]");
    const top = pane.getBoundingClientRect().top;
    for (const label of document.querySelectorAll("[data-chat]")) {
      const offset = label.getBoundingClientRect().top - top;
      if (offset + 24 > 0) return { chat: label.dataset.chat, offset };
    }
    throw new Error("no chat label is on screen");
  });
}
