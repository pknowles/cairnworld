const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// Graphs wider than the inspector pane: a chat with 29 children, and one with 300, so that many lines are open at once
// and the drawing needs more width than a pane has. The labels, which open the chats, must stay readable and clickable, and the lines
// beyond the pane must be reachable by scrolling the graph sideways, from wherever in its rows the reader is. The page shell and the inspection routes are
// the real server's; the player-chat socket only says the player can act, as in check_chat_graph_window.cjs.
// The graph the page is on: its world, and its chats with the root first and then the root's children.
let { world_id: world, chats } = fixture.wide_graphs[0];
const MINIMUM_LABEL_WIDTH = 120;
const ROW_TOLERANCE = 1;

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: world, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  const inspectPath = `/world/${world}/inspect/events`;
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
  for (const graph of fixture.wide_graphs) {
    ({ world_id: world, chats } = graph);
    await checkWideGraph(tab, port);
  }
});

async function checkWideGraph(tab, port) {
  // A narrow screen, short and tall. The wide screen is looked at by the link and the dragging below.
  for (const height of [700, 1600]) {
    const width = 375;
    await tab.setViewportSize({ width, height });
    await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
    await tab.locator("[data-chat]").first().waitFor();
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await checkShownDot(tab, chats[chats.length - 1], `${width}px, opened at the newest`);
    await checkLabels(tab, width);
    await checkRowsAlign(tab, width);
    await checkSidewaysScrollbarOnScreen(tab, width);
    await checkFarLanes(tab, width);
  }
  // A link to a chat far to the right brings its dot out too.
  for (const width of [375, 1280]) {
    await tab.setViewportSize({ width, height: 700 });
    await tab.goto(`http://127.0.0.1:${port}/?inspect=chats&chat=${linked()}`);
    await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(linked()));
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await checkShownDot(tab, linked(), `${width}px, linked`);
  }
  // Resizing a page that is open keeps the labels usable.
  await tab.setViewportSize({ width: 375, height: 700 });
  await checkLabels(tab, "resized to 375");
  await checkClick(tab, port, linked());
  await checkDragToResize(tab, port);
}

// A child far to the right.
const linked = () => chats[chats.length - 3];

// The chat the graph was opened at shows its dot: on screen, and not under the labels pinned over the drawing.
async function checkShownDot(tab, chat, where) {
  const found = await tab.evaluate(chat => {
    const box = selector => document.querySelector(selector).getBoundingClientRect();
    const dot = box(`[data-node-chat="${chat}"]`);
    const view = box("[data-chat-graph-scroll]");
    return { dot: [dot.left, dot.right, dot.top, dot.bottom], from: view.left, to: box("[data-chat-graph-labels]").left, top: view.top, bottom: view.bottom };
  }, chat);
  const [left, right, top, bottom] = found.dot;
  assert.ok(left >= found.from - 1 && right <= found.to + 1 && top >= found.top - 1 && bottom <= found.bottom + 1, `${where}: the dot is not in view: ${JSON.stringify(found)}`);
}

// On a wide screen the developer drags the pane's left edge to give a wide graph more room. The width stays for other
// views, leaves the chat on screen however far it is dragged, and a phone's pane keeps the whole screen.
async function checkDragToResize(tab, port) {
  await tab.setViewportSize({ width: 1280, height: 700 });
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  await tab.locator("[data-chat]").first().waitFor();
  const handle = tab.locator("[data-inspect-resize]");
  const widths = () => tab.evaluate(() => ({
    pane: document.querySelector("aside").getBoundingClientRect().width,
    graph: document.querySelector("[data-chat-graph-scroll]")?.clientWidth,
    label: document.querySelector("[data-chat]")?.getBoundingClientRect().width,
    chat: document.querySelector('input[name="text"]').getBoundingClientRect().width,
  }));
  const drag = async by => {
    const box = await handle.boundingBox();
    const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
    await tab.mouse.move(x, y);
    await tab.mouse.down();
    await tab.mouse.move(x + by, y, { steps: 5 });
    await tab.mouse.up();
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  };
  assert.equal(await handle.evaluate(element => getComputedStyle(element).cursor), "col-resize", "the edge looks draggable");
  const before = await widths();
  assert.ok(before.pane <= 449, `the pane opens at its usual width: ${before.pane}px`);
  await drag(-300);
  const wider = await widths();
  assert.ok(Math.abs(wider.pane - before.pane - 300) <= 3, `dragging the edge 300px left widens the pane by that: ${before.pane} to ${wider.pane}`);
  assert.ok(wider.graph - before.graph >= 297 && wider.label >= MINIMUM_LABEL_WIDTH, `and the graph with it: ${JSON.stringify([before, wider])}`);
  // The button is up: moving over the page changes nothing.
  await tab.mouse.move(100, 300);
  assert.equal((await widths()).pane, wider.pane);
  await tab.locator("aside").getByRole("button", { name: "Objects", exact: true }).click();
  await tab.waitForURL(url => new URL(url).searchParams.get("inspect") === "objects");
  assert.equal((await widths()).pane, wider.pane, "another view keeps the width");
  await drag(-2000);
  const widest = await widths();
  assert.ok(widest.pane <= 0.65 * 1280 + 1 && widest.chat >= 120, `the chat stays on screen: ${JSON.stringify(widest)}`);
  await drag(2000);
  const narrowest = (await widths()).pane;
  assert.ok(narrowest >= 319 && narrowest < before.pane, `the pane stays wide enough to use: ${narrowest}px`);
  await tab.setViewportSize({ width: 375, height: 700 });
  assert.equal(await handle.isVisible(), false, "a phone's pane has no edge to drag");
  assert.ok((await widths()).pane >= 320, "and keeps the screen's width");
}

// Every label is wide enough to read and none is hidden behind the drawing.
async function checkLabels(tab, width) {
  const widths = await tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(label => label.getBoundingClientRect().width));
  const labelled = await tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(label => +label.dataset.chat));
  assert.ok(labelled.length >= Math.min(chats.length, 100), `${width}px: the window's chats have labels: ${labelled.length}`);
  const elements = await tab.evaluate(() => document.querySelectorAll("[data-chat-graph] *").length);
  assert.ok(elements < 10000, `${width}px: 300 lines are drawn with ${elements} elements`);
  assert.ok(Math.min(...widths) >= MINIMUM_LABEL_WIDTH, `${width}px: the narrowest label is ${Math.min(...widths)}px, needs ${MINIMUM_LABEL_WIDTH}`);
  const pane = await tab.evaluate(() => {
    const box = document.querySelector("aside").getBoundingClientRect();
    return { left: box.left, right: box.right };
  });
  const outside = await tab.evaluate(pane => [...document.querySelectorAll("[data-chat]")]
    .filter(label => { const box = label.getBoundingClientRect(); return box.left < pane.left || box.right > pane.right + 1; }).length, pane);
  assert.equal(outside, 0, `${width}px: every label is inside the pane`);
}

// Each chat's dot is level with its label whatever the drawing's width.
async function checkRowsAlign(tab, width) {
  const offsets = await tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(label => {
    const dot = document.querySelector(`[data-node-chat="${label.dataset.chat}"]`).getBoundingClientRect();
    const box = label.getBoundingClientRect();
    return Math.abs((dot.top + dot.bottom) / 2 - (box.top + box.bottom) / 2);
  }));
  assert.ok(Math.max(...offsets) <= ROW_TOLERANCE, `${width}px: a dot is ${Math.max(...offsets)}px from its label's row`);
}

// The sideways scrollbar is at the bottom edge of whatever scrolls the drawing sideways. That edge is on screen wherever
// in the window's rows the reader is, so the far lines can be reached without scrolling to the window's end.
async function checkSidewaysScrollbarOnScreen(tab, width) {
  for (const place of [0, 0.5]) {
    const edge = await tab.evaluate(place => {
      let element = document.querySelector("[data-chat-graph] svg");
      while (!["auto", "scroll"].includes(getComputedStyle(element).overflowX)) element = element.parentElement;
      // The same area scrolls down the rows, as far as there are any beyond it.
      element.scrollTop = (element.scrollHeight - element.clientHeight) * place;
      return { bottom: element.getBoundingClientRect().bottom, screen: window.innerHeight };
    }, place);
    assert.ok(edge.bottom <= edge.screen + 1, `${width}px, ${place} of the way down: the sideways scrollbar is at ${edge.bottom}px of a ${edge.screen}px screen`);
  }
}

// The lines past the pane are reached by scrolling the graph sideways, which moves no label: they stay at its right
// edge, and the drawing's far side comes out from under them.
async function checkFarLanes(tab, width) {
  const lanes = tab.locator("[data-chat-graph-scroll]");
  const before = await tab.evaluate(() => document.querySelector("[data-chat]").getBoundingClientRect().left);
  const reach = await lanes.evaluate(element => {
    element.scrollLeft = element.scrollWidth;
    return { scrolled: element.scrollLeft, wide: element.scrollWidth, shown: element.clientWidth };
  });
  assert.equal(reach.scrolled + reach.shown >= reach.wide - 1, true, `${width}px: the drawing scrolls to its far edge`);
  const after = await tab.evaluate(() => document.querySelector("[data-chat]").getBoundingClientRect().left);
  assert.ok(Math.abs(after - before) <= 1, `${width}px: scrolling the drawing moves no label: ${before}px to ${after}px`);
  // The loaded chat furthest to the right comes out from under the labels by scrolling to it.
  const furthest = await tab.evaluate(() => {
    const view = document.querySelector("[data-chat-graph-scroll]");
    const dots = [...view.querySelectorAll("[data-node-chat]")];
    const dot = dots.reduce((far, dot) => dot.cx.baseVal.value > far.cx.baseVal.value ? dot : far);
    const labels = view.querySelector("[data-chat-graph-labels]");
    view.scrollLeft = 0;
    view.scrollLeft = dot.getBoundingClientRect().left - view.getBoundingClientRect().left - (labels.getBoundingClientRect().left - view.getBoundingClientRect().left) / 2;
    const box = dot.getBoundingClientRect();
    return { column: dot.cx.baseVal.value, seen: box.right <= labels.getBoundingClientRect().left + 1 && box.left >= view.getBoundingClientRect().left - 1 };
  });
  const lines = Math.min(chats.length, 100) - 8;
  assert.ok(furthest.column > lines * 16 && furthest.seen, `${width}px: a dot over ${lines} lines to the right can be scrolled into view: ${JSON.stringify(furthest)}`);
  await lanes.evaluate(element => { element.scrollLeft = 0; });
}

// Clicking a label opens its chat's history, whatever the width.
async function checkClick(tab, port, chat) {
  await tab.locator(`[data-chat="${chat}"]`).click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&chat=${chat}`);
}
