const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// A graph of 400 chats in one chain, longer than the window the graph holds (150 rows). The page shell and the
// inspection routes are the real server's; the player-chat socket is a fake that only says the player can act, as
// in check_chat_graph.cjs.
const world = fixture.long_graph_world_id;
const chain = fixture.long_graph_chats; // oldest first
const WINDOW = 150;
const PAGE = 50;
const inspectPath = `/world/${world}/inspect/events`;

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: world, developer_mode: true, history: [] } : undefined;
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
  // The graph is open, its socket has said it is listening, and no window request is on its way or started in the
  // two frames after the last one ended.
  const settled = async () => {
    await tab.waitForFunction(() => window.__inspectMessages.length > 0);
    for (;;) {
      if (inflight.size > 0) await new Promise(resolve => { idle = resolve; });
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      if (inflight.size === 0) return;
    }
  };
  // Where every chat is, as the server fixed it: the page must draw each chat there in every window it shows.
  const placed = await realPositions();

  await tab.goto(`${base}?inspect=chats`);
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, PAGE);
  await settled();
  const opened = requests.length;
  let seen = await chatsShown(tab);
  assert.equal(seen.at(-1), chain.at(-1), "opened at the newest chat");
  await checkDots(tab, placed);

  // Scrolling to the top reads a window with a page more at that end. The graph never holds more than its window,
  // and once full the newest chats are the ones dropped.
  for (let page = 1; page <= 5; page++) {
    const before = JSON.stringify(seen);
    await Promise.all([
      tab.waitForResponse(response => response.url().includes("/inspect/chats?") && response.url().includes("from=")),
      tab.evaluate(() => { document.querySelector("aside").scrollTop = 0; }),
    ]);
    await tab.waitForFunction(before => JSON.stringify([...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat)) !== before, before);
    seen = await chatsShown(tab);
    assert.equal(seen.length, Math.min(PAGE * (page + 1), WINDOW), `after ${page} older pages the graph holds at most its window`);
    assert.deepEqual(seen, [...seen].sort((a, b) => a - b), "the chats are in order, oldest at the top");
    await checkDots(tab, placed);
  }
  assert.ok(!seen.includes(chain.at(-1)), "the newest chats were dropped when older pages were added");
  assert.equal(requests.length - opened, 5, "one request for each older page");
  const elements = await tab.evaluate(() => document.querySelectorAll("[data-chat-graph] *").length);
  assert.ok(elements < WINDOW * 12, `the drawing holds the window and not the history: ${elements} elements`);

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
  await tab.evaluate(() => { const pane = document.querySelector("aside"); pane.scrollTop = pane.scrollHeight; });
  await heldRoute;
  const anchor = await firstLabelOnScreen(tab);
  release();
  await tab.waitForFunction(before => JSON.stringify([...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat)) !== before, beforeNewer);
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const moved = await tab.evaluate(anchor => {
    const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
    const pane = document.querySelector("aside");
    return label ? label.getBoundingClientRect().top - pane.getBoundingClientRect().top - anchor.offset : null;
  }, anchor);
  assert.notEqual(moved, null, "the chat that was on screen is still drawn");
  assert.ok(Math.abs(moved) <= 2, `what was on screen moved by ${moved}px when a newer page was added`);
  assert.ok((await chatsShown(tab)).length <= WINDOW);
  await checkDots(tab, placed);

  // A link to a chat deep in the history reads one window around it, not the pages between the newest chat and it.
  for (const target of [chain[200], chain[0]]) {
    requests = [];
    await tab.goto(`${base}?inspect=chats&chat=${target}`);
    await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(target));
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.deepEqual(requests[0], `?limit=${PAGE}&around=${target}`, "one request for the chats around the linked chat");
    assert.ok(requests.slice(1).every(search => search.includes("from=")), "and only windows from a row after it, however deep the chat is");
    const shown = await chatsShown(tab);
    assert.ok(shown.length <= WINDOW && shown.includes(target));
    await checkDots(tab, placed);
  }
});

// The row and column of every chat, from the real route, in windows of 200.
async function realPositions() {
  const positions = new Map();
  for (let from = 0; ; from += 200) {
    const response = await fetch(`${fixture.base}/world/${world}/inspect/chats?limit=200&from=${from}`, { headers: { cookie: fixture.cookie } });
    assert.equal(response.status, 200, await response.clone().text());
    const window = await response.json();
    for (const chat of window.chats) positions.set(chat.chat_id, [chat.column * 16 + 8, (chat.row + 0.5) * 24]);
    if (window.end_row > window.latest_row) return positions;
  }
}

// Every dot on the page is where the server fixed its chat, in whatever window the page holds.
async function checkDots(tab, placed) {
  const dots = await tab.locator("svg circle[data-node-chat]").evaluateAll(circles => circles.map(circle => [Number(circle.dataset.nodeChat), Number(circle.getAttribute("cx")), Number(circle.getAttribute("cy"))]));
  assert.ok(dots.length > 0);
  for (const [chat, x, y] of dots) assert.deepEqual([x, y], placed.get(chat), `chat ${chat} is drawn where the server placed it`);
}

async function chatsShown(tab) {
  return tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat));
}

// The first chat label that is on screen and how far below the pane's top it is.
async function firstLabelOnScreen(tab) {
  return tab.evaluate(() => {
    const pane = document.querySelector("aside");
    const top = pane.getBoundingClientRect().top;
    for (const label of document.querySelectorAll("[data-chat]")) {
      const offset = label.getBoundingClientRect().top - top;
      if (offset + 24 > 0) return { chat: label.dataset.chat, offset };
    }
    throw new Error("no chat label is on screen");
  });
}
