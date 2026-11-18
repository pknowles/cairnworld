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

checkBrowser(server, async (tab, port) => {
  // What the graph must show, from the real route and independent of how the page draws it.
  const response = await fetch(`${fixture.base}/world/${fixture.world_id}/inspect/chats`, { headers: { cookie: fixture.cookie } });
  assert.equal(response.status, 200, await response.clone().text());
  const page = await response.json();
  assert.ok(page.nodes.length >= 3, `the fixture's split leaves a source chat and two new ones: ${JSON.stringify(page.nodes)}`);
  const joined = page.nodes.filter(node => node.sources.length > 0);
  assert.ok(joined.length >= 2, "two chats continue the chat that was split");

  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  const graph = tab.locator("[data-chat-graph]");
  await appears(tab, graph);
  for (const node of page.nodes) await appears(tab, tab.locator(`[data-chat="${node.chat_id}"]`));
  assert.equal(await tab.locator("[data-chat]").count(), page.nodes.length, "one row for each chat, none repeated");
  for (const node of page.nodes) {
    assert.match(await tab.locator(`[data-chat="${node.chat_id}"]`).innerText(), new RegExp(`chat ${node.chat_id}  group ${node.interaction_group_id}`));
  }

  // The drawing is real SVG, and its lanes lead exactly where the server says the chats continue. The
  // lanes are traced here from the joins each cell of the page's own SVG declares, not from the Rust
  // that drew them, and compared with the chats' real sources.
  const drawing = await graph.locator("svg").evaluate(svg => {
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

  // Each label is level with the dot of its chat.
  for (const node of page.nodes) {
    const dot = await graph.locator(`g[data-node-chat="${node.chat_id}"] circle`).boundingBox();
    const label = await tab.locator(`[data-chat="${node.chat_id}"]`).boundingBox();
    const middle = dot.y + dot.height / 2;
    assert.ok(middle > label.y && middle < label.y + label.height, `chat ${node.chat_id}: the dot at ${middle} is not level with its label ${label.y}..${label.y + label.height}`);
  }

  // Kept for looking at: the drawing is easier to judge as a picture than in assertions.
  await tab.locator("aside").screenshot({ path: "target/tmp/chat-graph.png" });
  // A group's name is listed once, on the group that stores it, not on each of its chats.
  for (const group of page.groups) {
    assert.equal(await tab.locator("aside li", { hasText: `group ${group.interaction_group_id}: ${group.interaction_group_name}` }).count(), 1);
  }

  // Selecting a chat opens that chat's own history.
  const newest = page.nodes[0];
  await tab.locator(`[data-chat="${newest.chat_id}"]`).click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&agent=${newest.agent_id}&chat=${newest.chat_id}`);

  // Refreshing starts a new snapshot and draws the same graph again, without repeating a chat.
  await tab.locator("aside").getByRole("button", { name: "Chats", exact: true }).click();
  await tab.locator("[data-chat-graph]").waitFor();
  await tab.getByRole("button", { name: "Refresh" }).click();
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, page.nodes.length);
  assert.equal(await tab.locator("[data-chat]").count(), page.nodes.length);
});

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
