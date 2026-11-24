const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// The page shell and the inspection routes are the real server's. The player-chat socket is a fake that only
// says the player can act, as in check_developer_mode.cjs; the graph does not use it.
const chatPath = `/world/${fixture.world_id}/characters/2/ws`;
const inspectPath = `/world/${fixture.world_id}/inspect/events`;

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: fixture.world_id, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  if (request.url === inspectPath) {
    return forwardWebSocket(server, inspectPath)(request, socket, head);
  }
  assert.equal(request.url, chatPath);
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

checkBrowser(server, async (tab, port) => {
  const page = await realChats();
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  const graph = tab.locator("[data-chat-graph]");
  await appears(tab, graph);
  await showsEveryChat(tab, page);
  const drawing = await readDrawing(graph);
  checkLanes(drawing, page);
  await checkAlignment(tab, graph, page);
  await checkGroupLines(tab, graph, page, drawing);
  // Kept for looking at: the drawing is easier to judge as a picture than in assertions.
  await tab.locator("aside").screenshot({ path: "target/tmp/chat-graph.png" });
  await checkNavigation(tab, port, page);
  await checkNewChatsAppear(tab, port, page);
  await checkHistoryCrossing(tab, port, page);
  await checkShowInGraph(tab, port, page);
});

// Waits for `locator`, and when it never appears says what the page showed instead.
async function appears(tab, locator) {
  try {
    await locator.waitFor({ timeout: 20000 });
  } catch (error) {
    const aside = await tab.locator("aside").first().innerText().catch(() => "(no aside)");
    throw new Error(`${error.message}
URL: ${tab.url()}
aside text: ${aside}
page: ${(await tab.content()).slice(0, 4000)}`);
  }
}

// What the graph must show, from the real route and independent of how the page draws it.
async function realChats() {
  const response = await fetch(`${fixture.base}/world/${fixture.world_id}/inspect/chats`, { headers: { cookie: fixture.cookie } });
  assert.equal(response.status, 200, await response.clone().text());
  const page = await response.json();
  assert.ok(page.nodes.length >= 3, `the fixture's split leaves a source chat and two new ones: ${JSON.stringify(page.nodes)}`);
  const joined = page.nodes.filter(node => node.sources.length > 0);
  assert.ok(joined.length >= 2, "two chats continue the chat that was split");
  return page;
}

// Every chat has one label, saying which group it is in by name, and none is repeated. The oldest is at the
// top and the newest at the bottom, as in a chat.
async function showsEveryChat(tab, page) {
  for (const node of page.nodes) await appears(tab, tab.locator(`[data-chat="${node.chat_id}"]`));
  assert.equal(await tab.locator("[data-chat]").count(), page.nodes.length, "one row for each chat, none repeated");
  for (const node of page.nodes) {
    const label = await tab.locator(`[data-chat="${node.chat_id}"]`).innerText();
    assert.ok(label.startsWith(`chat ${node.chat_id}  ${node.interaction_group_name} (group ${node.interaction_group_id})`), label);
  }
  const shown = await tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(button => Number(button.dataset.chat)));
  assert.deepEqual(shown, page.nodes.map(node => node.chat_id).reverse(), "the oldest chat is at the top and the newest at the bottom");
}

// The page's own SVG: its size, its shapes and the joins each cell declares.
function readDrawing(graph) {
  return graph.locator("svg").evaluate(svg => {
    const [, , width, height] = svg.getAttribute("viewBox").split(" ").map(Number);
    return {
      width, height,
      circles: svg.querySelectorAll("circle").length,
      paths: svg.querySelectorAll("path").length,
      text: svg.querySelectorAll("text").length,
      cells: [...svg.querySelectorAll("g[data-y]")].map(g => ({
        x: Number(g.dataset.x), y: Number(g.dataset.y),
        joins: (g.dataset.joins ?? "").split(" ").filter(Boolean),
        chat: g.dataset.nodeChat === undefined ? null : Number(g.dataset.nodeChat),
        stubUp: g.dataset.stubUp === "true", stubDown: g.dataset.stubDown === "true",
      })),
    };
  });
}

// The drawing is real SVG, and its lanes lead exactly where the server says the chats continue. The lanes
// are traced here from the joins each cell of the page's own SVG declares, not from the Rust that drew
// them, and compared with the chats' real sources.
function checkLanes(drawing, page) {
  assert.equal(drawing.text, 0, "the graph is drawn with shapes, not characters");
  assert.equal(drawing.circles, page.nodes.length, "one dot for each chat");
  assert.ok(drawing.paths >= page.nodes.length, "lines are drawn as paths");
  const traced = traceLanes(drawing.cells, drawing.height / 24);
  const real = new Map(page.nodes.map(node => [node.chat_id, new Set(node.sources.map(source => source.chat_id))]));
  assert.deepEqual([...traced.order], page.nodes.map(node => node.chat_id), "the chats run down the drawing newest first");
  for (const [chat, sources] of real) {
    assert.deepEqual([...traced.sources.get(chat)].sort(), [...sources].sort(), `chat ${chat}: the lanes drawn from it lead to its real sources`);
  }
  assert.equal(traced.open, 0, "no lane runs off the bottom of a graph that is fully loaded");
  assert.deepEqual(traced.unused, [], "every line drawn belongs to a real edge");
}

// Each label is level with the dot of its chat.
async function checkAlignment(tab, graph, page) {
  for (const node of page.nodes) {
    const dot = await graph.locator(`g[data-node-chat="${node.chat_id}"] circle`).boundingBox();
    const label = await tab.locator(`[data-chat="${node.chat_id}"]`).boundingBox();
    const middle = dot.y + dot.height / 2;
    assert.ok(middle > label.y && middle < label.y + label.height, `chat ${node.chat_id}: the dot at ${middle} is not level with its label ${label.y}..${label.y + label.height}`);
  }
}

// Every chat's dot is the same grey; the line from a chat to its one source is in the colour of the chat's own group (the
// group that travels along it, after a split too), the same for every chat of a group and different between groups. There is no strip of group bars beside the drawing.
async function checkGroupLines(tab, graph, page) {
  const dots = await graph.locator("g[data-node-chat] circle").evaluateAll(circles => circles.map(circle => getComputedStyle(circle).fill));
  assert.equal(new Set(dots).size, 1, "every chat's dot is the same colour");
  const lineColors = new Map();
  // A chat that merges several has a line in each source group's colour, so only chats with one source are compared.
  for (const node of page.nodes.filter(node => node.sources.length === 1)) {
    const color = await graph.locator(`g[data-node-chat="${node.chat_id}"] path[data-join="stub_down"]`).evaluate(path => getComputedStyle(path).stroke);
    const seen = lineColors.get(node.interaction_group_id);
    assert.ok(seen === undefined || seen === color, `chat ${node.chat_id}: a group's lines are all one colour`);
    lineColors.set(node.interaction_group_id, color);
  }
  assert.equal(new Set(lineColors.values()).size, lineColors.size, "different groups have different line colours");
  assert.equal(await graph.locator("rect[data-group-bar]").count(), 0, "there is no strip of group bars");
  assert.equal(await tab.locator("[data-group-swatch]").count(), 0, "there is no separate list of groups");
}

// Selecting a chat opens that chat's own history, and the graph can be opened again.
async function checkNavigation(tab, port, page) {
  const newest = page.nodes[0];
  const label = tab.locator(`[data-chat="${newest.chat_id}"]`);
  await label.hover();
  assert.equal(await label.evaluate(element => getComputedStyle(element).cursor), "pointer", "a chat looks clickable");
  assert.equal(await label.getAttribute("title"), (await label.textContent()).trim(), "the whole label is there to read when the line is cut short");
  await label.click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&chat=${newest.chat_id}`);
  await tab.locator("aside").getByRole("button", { name: "GM chats", exact: true }).click();
  await tab.locator("[data-chat-graph]").waitFor();
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, page.nodes.length);
  assert.equal(await tab.locator("[data-chat]").count(), page.nodes.length, "opening it again draws each chat once");
}

// The history of the chat that was split carries on into one of the two chats that continue it, with a
// crossing between them in the same list. The crossing links the chat the path did not follow, which opens
// its own history.
async function checkHistoryCrossing(tab, port, page) {
  const source = page.nodes.find(node => page.nodes.filter(other => other.sources.some(from => from.chat_id === node.chat_id)).length === 2);
  assert.ok(source, "the fixture's split chat is continued by two chats");
  const successors = page.nodes.filter(node => node.sources.some(from => from.chat_id === source.chat_id)).map(node => node.chat_id);
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${source.chat_id}`);
  // The path goes on through the chats after it too, each with its own crossing.
  const crossing = tab.locator(`aside [data-crossing^="${source.chat_id}-"]`);
  await crossing.waitFor();
  // Above the very first message of the history, the starting members are listed.
  const start = tab.locator(`aside [data-start="${source.chat_id}"]`);
  assert.equal(await start.count(), 1, "the first chat of the history says who was in it");
  assert.match(await start.innerText(), /Start of chat \d+[\s\S]*\S/, "the start names the chat");
  assert.ok(!(await start.innerText()).includes("no characters"), `the start lists its members: ${await start.innerText()}`);
  assert.equal(await crossing.count(), 1, "one crossing out of the split chat, into the chat the path follows");
  const alternatives = crossing.locator("[data-alternative-chat]");
  assert.equal(await alternatives.count(), 1, "the other chat that continues the split chat is linked");
  const other = Number(await alternatives.getAttribute("data-alternative-chat"));
  const followed = successors.find(chat => chat !== other);
  assert.ok(followed, `the linked chat is one of the split chat's successors: ${successors}`);
  assert.equal(await crossing.getAttribute("data-crossing"), `${source.chat_id}-${followed}`, "the crossing names the chat the path continues into");
  const entries = await tab.locator("aside li[id^=history-entry-]").evaluateAll(rows => rows.map(row => row.id));
  assert.equal(new Set(entries).size, entries.length, "no entry is shown twice");
  const background = () => alternatives.evaluate(element => getComputedStyle(element).backgroundColor);
  const resting = await background();
  await alternatives.hover();
  assert.notEqual(await background(), resting, "the link to the other chat reacts to the pointer");
  assert.ok(!(await alternatives.innerText()).includes("no characters"), `the link says who goes: ${await alternatives.innerText()}`);
  await alternatives.click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&chat=${other}`);
  await tab.locator("aside h3").getByText(/ chat history$/).waitFor();
}

// Chats made while the graph is open appear below the ones drawn, with nothing to press, and nothing already
// drawn moves to another lane. The graph opens scrolled to its bottom, and a pane at its bottom follows a new
// chat; one scrolled up stays where it was.
async function checkNewChatsAppear(tab, port, page) {
  const size = tab.viewportSize();
  await tab.setViewportSize({ width: size.width, height: 160 });
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  await appears(tab, tab.locator("[data-chat-graph]"));
  assert.equal(await tab.getByRole("button", { name: "Refresh" }).count(), 0, "nothing needs refreshing");
  const lanes = () => tab.evaluate(() => Object.fromEntries([...document.querySelectorAll("[data-node-chat]")].map(node => [node.dataset.nodeChat, node.dataset.x])));
  const drawn = () => tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(button => button.dataset.chat));
  const aside = tab.locator("aside").first();
  const atBottom = () => aside.evaluate(element => element.scrollHeight - element.scrollTop - element.clientHeight <= 24);
  const makeChat = async () => {
    const response = await fetch(`${fixture.base}/browser/gm_chat`, { method: "POST" });
    assert.equal(response.status, 200);
    return String(await response.json());
  };

  await tab.waitForFunction(() => { const pane = document.querySelector("aside"); return pane.scrollHeight > pane.clientHeight && pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; });
  const held = await drawn();
  const lanesHeld = await lanes();
  const first = await makeChat();
  await appears(tab, tab.locator(`[data-chat="${first}"]`));
  assert.deepEqual(await drawn(), [...held, first], "the new chat is the newest, below the ones drawn");
  const lanesNow = await lanes();
  for (const [chat, lane] of Object.entries(lanesHeld)) {
    assert.equal(lanesNow[chat], lane, `chat ${chat} stayed in its lane`);
  }
  await tab.waitForFunction(chat => { const row = document.querySelector(`[data-chat="${chat}"]`).getBoundingClientRect(); return row.bottom <= document.querySelector("aside").getBoundingClientRect().bottom + 1; }, first);
  assert.ok(await atBottom(), "a pane at its bottom follows the new chat");

  // Scrolled up: a chat added below leaves what is on screen where it was.
  await aside.evaluate(element => { element.scrollTop = 0; });
  const label = tab.locator(`[data-chat="${held[0]}"]`);
  const offset = () => label.evaluate(element => element.getBoundingClientRect().top - element.closest("aside").getBoundingClientRect().top);
  const placed = await offset();
  const second = await makeChat();
  await appears(tab, tab.locator(`[data-chat="${second}"]`));
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.ok(Math.abs(await offset() - placed) <= 2, "a chat added below does not move the chats on screen");
  assert.ok(await aside.evaluate(element => element.scrollTop === 0), "a pane scrolled to the top stays there");
  await tab.setViewportSize(size);
}

// From the oldest chat's history, "Show in graph" scrolls the graph to that chat. The graph pages one chat at a
// time, so finding it takes several requests: the first is held while the progress is looked at. A chat that is
// not in the graph is said not to be.
async function checkShowInGraph(tab, port, page) {
  const oldest = String(page.nodes.at(-1).chat_id);
  // A pane too short to show the whole graph, so reaching the chat takes scrolling.
  const size = tab.viewportSize();
  await tab.setViewportSize({ width: size.width, height: 160 });
  let holding = true;
  let firstHeld;
  const held = new Promise(resolve => { firstHeld = resolve; });
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), async route => {
    const url = new URL(route.request().url());
    url.searchParams.set("limit", "1");
    if (holding && url.searchParams.has("before")) {
      holding = false;
      firstHeld({ route, url: url.toString() });
      return;
    }
    await route.continue({ url: url.toString() });
  });

  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${oldest}`);
  await tab.locator("aside").getByRole("button", { name: "Show in graph" }).click();
  assert.equal(tab.url(), `http://127.0.0.1:${port}/?inspect=chats&chat=${oldest}`, "the graph's URL names the chat to show");
  const { route, url } = await held;
  await appears(tab, tab.getByRole("status").filter({ hasText: `Finding chat ${oldest}` }));
  assert.equal(await tab.locator(`[data-chat="${oldest}"]`).count(), 0, "the chat is not drawn before its page has loaded");
  await route.continue({ url });

  const label = tab.locator(`[data-chat="${oldest}"]`);
  await appears(tab, label);
  await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), oldest);
  await tab.waitForFunction(() => !document.querySelector('[role="status"]'));
  assert.ok(await label.evaluate(element => {
    const row = element.getBoundingClientRect();
    const pane = element.closest("aside");
    return pane.scrollHeight > pane.clientHeight && row.top >= pane.getBoundingClientRect().top - 1 && row.bottom <= pane.getBoundingClientRect().bottom + 1;
  }), "the pane is too short for the whole graph, and the graph is scrolled to the chat");

  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats&chat=999999999`);
  await appears(tab, tab.getByText("Chat 999999999 is not in the graph."));
  await tab.setViewportSize(size);
}

// The joins of `cell` that carry a line which came in from `entered`, and where each goes next. A merge
// runs from the top of a cell to a side, a fork from a side to the bottom, and a line never goes up.
function continues(cell, y, x, entered) {
  const steps = {
    top: [["vertical", y + 1, x, "top"], ["merge_left", y, x - 1, "right"], ["merge_right", y, x + 1, "left"]],
    left: [["horizontal", y, x + 1, "left"], ["fork_left", y + 1, x, "top"]],
    right: [["horizontal", y, x - 1, "right"], ["fork_right", y + 1, x, "top"]],
  };
  return steps[entered].filter(([join]) => cell.joins.includes(join));
}

// Follow every lane down the drawing from every chat, using only the joins its cells declare. Returns the
// chats each chat's lanes reach, the chats in drawing order, the number of lanes that ran off the bottom,
// and every join that no chat's lane used.
function traceLanes(cells, lines) {
  const at = new Map(cells.map(cell => [`${cell.y},${cell.x}`, cell]));
  const used = new Set();
  const visit = (y, x, entered, trace) => {
    const cell = at.get(`${y},${x}`);
    if (!cell) {
      assert.ok(y >= lines && entered === "top", `a lane left the drawing at line ${y} column ${x}`);
      trace.open += 1;
      return;
    }
    const key = `${y},${x},${entered}`;
    if (trace.seen.has(key)) return;
    trace.seen.add(key);
    if (cell.chat !== null) {
      assert.ok(entered === "top" && cell.stubUp, `a lane reached the node of chat ${cell.chat} where it has no line`);
      trace.reached.add(cell.chat);
      return;
    }
    const next = continues(cell, y, x, entered);
    assert.ok(next.length > 0, `a lane ended at line ${y} column ${x}: it came in from the ${entered} where nothing continues`);
    for (const [join, toY, toX, how] of next) {
      used.add(`${y},${x},${join}`);
      visit(toY, toX, how, trace);
    }
  };
  const sources = new Map();
  let open = 0;
  const nodes = cells.filter(cell => cell.chat !== null).sort((a, b) => a.y - b.y);
  for (const node of nodes) {
    const trace = { reached: new Set(), seen: new Set(), open: 0 };
    if (node.stubDown) visit(node.y + 1, node.x, "top", trace);
    sources.set(node.chat, trace.reached);
    open += trace.open;
  }
  const unused = cells.flatMap(cell => cell.joins.map(join => `${cell.y},${cell.x},${join}`)).filter(join => !used.has(join));
  return { sources, order: nodes.map(node => node.chat), open, unused };
}
