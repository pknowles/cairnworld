const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// The page shell and the inspection routes are the real server's. The player-chat socket is a fake that only
// says the player can act, as in check_developer_mode.cjs; the graph does not use it.
const chatPath = `/world/${fixture.world_id}/characters/2/ws`;
const inspectPath = `/world/${fixture.world_id}/inspect/events`;
const CELL_WIDTH = 16;
const CELL_HEIGHT = 24;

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
  // Records what the page's live inspection socket says, so a check that counts the graph's requests can wait for
  // the change the server sends when the socket becomes active, after which the graph reads again.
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
  const real = await realWindow();
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  const graph = tab.locator("[data-chat-graph]");
  await appears(tab, graph);
  await showsEveryChat(tab, real);
  await checkDots(graph, real);
  await checkLines(graph, real);
  await checkAlignment(tab, graph, real);
  await checkGroupLines(tab, graph, real);
  // Kept for looking at: the drawing is easier to judge as a picture than in assertions.
  await tab.locator("aside").screenshot({ path: "target/tmp/chat-graph.png" });
  await checkNavigation(tab, port, real);
  await checkNewChatsAppear(tab, port);
  await checkHistoryCrossing(tab, port, real);
  await checkShowInGraph(tab, port, real);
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
async function realWindow() {
  const response = await fetch(`${fixture.base}/world/${fixture.world_id}/inspect/chats?limit=200`, { headers: { cookie: fixture.cookie } });
  assert.equal(response.status, 200, await response.clone().text());
  const window = await response.json();
  assert.ok(window.chats.length >= 3, `the fixture's split leaves a source chat and two new ones: ${JSON.stringify(window.chats)}`);
  assert.ok(window.edges.length >= 2, "two chats continue the chat that was split");
  assert.deepEqual(window.chats.map(chat => chat.row), window.chats.map((_, index) => window.first_row + index), "consecutive rows, oldest first");
  return window;
}

// Every chat has one label, saying which group it is in by name, and none is repeated. The oldest is at the
// top and the newest at the bottom, as in a chat.
async function showsEveryChat(tab, real) {
  for (const chat of real.chats) await appears(tab, tab.locator(`[data-chat="${chat.chat_id}"]`));
  assert.equal(await tab.locator("[data-chat]").count(), real.chats.length, "one row for each chat, none repeated");
  for (const chat of real.chats) {
    const label = await tab.locator(`[data-chat="${chat.chat_id}"]`).innerText();
    assert.ok(label.startsWith(`chat ${chat.chat_id}  ${chat.interaction_group_name} (group ${chat.interaction_group_id})`), label);
  }
  const shown = await tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(button => Number(button.dataset.chat)));
  assert.deepEqual(shown, real.chats.map(chat => chat.chat_id), "the oldest chat is at the top and the newest at the bottom");
}

// One dot for each chat, at the middle of its own row and column, which the server fixed.
async function checkDots(graph, real) {
  const drawn = await graph.locator("svg circle[data-node-chat]").evaluateAll(circles => circles.map(circle => ({ chat: Number(circle.dataset.nodeChat), x: Number(circle.getAttribute("cx")), y: Number(circle.getAttribute("cy")) })));
  assert.equal(drawn.length, real.chats.length, "one dot for each chat");
  for (const chat of real.chats) {
    const dot = drawn.find(dot => dot.chat === chat.chat_id);
    assert.deepEqual([dot.x, dot.y], [chat.column * CELL_WIDTH + CELL_WIDTH / 2, (chat.row + 0.5) * CELL_HEIGHT], `chat ${chat.chat_id} is drawn in its own row and column`);
  }
  assert.equal(await graph.locator("svg text").count(), 0, "the graph is drawn with shapes, not characters");
}

// The line of each edge is real SVG: its pieces are straight, follow one another without a gap, start at the dot
// of the source and end at the dot of the chat. Read from the page's own paths, not from the Rust that drew them.
async function checkLines(graph, real) {
  const pieces = await graph.locator("svg path[data-edge-piece]").evaluateAll(paths => paths.filter(path => path.dataset.layer !== "port").map(path => ({ key: path.dataset.edgePiece, d: path.getAttribute("d") })));
  const dot = (row, column) => [column * CELL_WIDTH + CELL_WIDTH / 2, (row + 0.5) * CELL_HEIGHT];
  const ends = d => {
    const [, x, y, axis, to] = /^M([\d.]+) ([\d.]+)([VH])([\d.]+)$/.exec(d);
    return axis === "V" ? [[Number(x), Number(y)], [Number(x), Number(to)]] : [[Number(x), Number(y)], [Number(to), Number(y)]];
  };
  for (const edge of real.edges) {
    const own = pieces.filter(piece => piece.key.startsWith(`${edge.chat_id}-${edge.ordinal}-`)).sort((a, b) => Number(a.key.split("-")[2].slice(1)) - Number(b.key.split("-")[2].slice(1))).map(piece => ends(piece.d));
    assert.ok(own.length >= 1, `edge ${edge.chat_id}-${edge.ordinal} is drawn`);
    assert.deepEqual(own[0][0], dot(edge.source_row, edge.source_column), `edge ${edge.chat_id}-${edge.ordinal} starts at its source's dot`);
    assert.deepEqual(own.at(-1)[1], dot(edge.chat_row, edge.chat_column), `edge ${edge.chat_id}-${edge.ordinal} ends at its chat's dot`);
    for (let index = 1; index < own.length; index++) {
      assert.deepEqual(own[index][0], own[index - 1][1], `edge ${edge.chat_id}-${edge.ordinal} has no gap between its pieces`);
    }
  }
}

// Each label is level with the dot of its chat.
async function checkAlignment(tab, graph, real) {
  for (const chat of real.chats) {
    const dot = await graph.locator(`circle[data-node-chat="${chat.chat_id}"]`).boundingBox();
    const label = await tab.locator(`[data-chat="${chat.chat_id}"]`).boundingBox();
    const middle = dot.y + dot.height / 2;
    assert.ok(middle > label.y && middle < label.y + label.height, `chat ${chat.chat_id}: the dot at ${middle} is not level with its label ${label.y}..${label.y + label.height}`);
  }
}

// Every chat's dot is the same grey; each line is in the colour of the group the server says travels along it, the
// same colour for every line of a group and different between groups. There is no strip of group bars.
async function checkGroupLines(tab, graph, real) {
  const dots = await graph.locator("svg circle[data-node-chat]").evaluateAll(circles => circles.map(circle => getComputedStyle(circle).fill));
  assert.equal(new Set(dots).size, 1, "every chat's dot is the same colour");
  const pieces = await graph.locator("svg path[data-edge-piece][data-layer='vertical']").evaluateAll(paths => paths.map(path => ({ key: path.dataset.edgePiece, group: Number(path.dataset.group), color: getComputedStyle(path).stroke })));
  const colours = new Map();
  for (const edge of real.edges) {
    for (const piece of pieces.filter(piece => piece.key.startsWith(`${edge.chat_id}-${edge.ordinal}-`))) {
      assert.equal(piece.group, edge.group_id, `edge ${edge.chat_id}-${edge.ordinal} is drawn in the group the server says`);
      const seen = colours.get(piece.group);
      assert.ok(seen === undefined || seen === piece.color, `group ${piece.group}'s lines are all one colour`);
      colours.set(piece.group, piece.color);
    }
  }
  assert.equal(new Set(colours.values()).size, colours.size, "different groups have different line colours");
  assert.equal(await graph.locator("rect[data-group-bar]").count(), 0, "there is no strip of group bars");
  assert.equal(await tab.locator("[data-group-swatch]").count(), 0, "there is no separate list of groups");
}

// Selecting a chat opens that chat's own history, and the graph can be opened again.
async function checkNavigation(tab, port, real) {
  const newest = real.chats.at(-1);
  const label = tab.locator(`[data-chat="${newest.chat_id}"]`);
  await label.hover();
  assert.equal(await label.evaluate(element => getComputedStyle(element).cursor), "pointer", "a chat looks clickable");
  assert.equal(await label.getAttribute("title"), (await label.textContent()).trim(), "the whole label is there to read when the line is cut short");
  await label.click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&chat=${newest.chat_id}`);
  await tab.locator("aside").getByRole("button", { name: "GM chats", exact: true }).click();
  await tab.locator("[data-chat-graph]").waitFor();
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, real.chats.length);
  assert.equal(await tab.locator("[data-chat]").count(), real.chats.length, "opening it again draws each chat once");
}

// The history of the chat that was split carries on into one of the two chats that continue it, with a
// crossing between them in the same list. The crossing links the chat the path did not follow, which opens
// its own history.
async function checkHistoryCrossing(tab, port, real) {
  const continued = chat => real.edges.filter(edge => edge.source_chat_id === chat.chat_id).map(edge => edge.chat_id);
  const source = real.chats.find(chat => continued(chat).length === 2);
  assert.ok(source, "the fixture's split chat is continued by two chats");
  const successors = continued(source);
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
  assert.match(await alternatives.innerText(), /\u2500\u2500\u25B6/, "the arrow to a chat a split leads to points away");
  // Choosing the other branch leaves what the player is typing alone.
  const draft = tab.locator('input[name="text"]');
  await draft.fill("typed while choosing a branch");
  await alternatives.click();
  await tab.waitForURL(`http://127.0.0.1:${port}/?inspect=history&chat=${other}`);
  await tab.locator("aside h3").getByText(/ chat history$/).waitFor();
  assert.equal(await draft.inputValue(), "typed while choosing a branch");
  await checkMergeArrow(tab, port);
}

// The arrow for the chat a merge also continues points into the merge.
async function checkMergeArrow(tab, port) {
  const make = async sources => {
    const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: fixture.world_id, sources }) });
    assert.equal(response.status, 200);
    return response.json();
  };
  const sources = [await make([]), await make([])];
  const merge = await make(sources);
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${merge}`);
  const arrow = tab.locator(`aside [data-crossing$="-${merge}"] [data-alternative-chat]`);
  await arrow.waitFor();
  assert.ok(sources.includes(Number(await arrow.getAttribute("data-alternative-chat"))));
  assert.match(await arrow.innerText(), /\u25C0\u2500\u2500/, "the arrow from a chat a merge continues points into it");
}

// Chats made while the graph is open appear below the ones drawn, with nothing to press, and nothing already
// drawn moves. The graph opens scrolled to its bottom, and a pane at its bottom follows a new chat; one scrolled
// up stays where it was.
async function checkNewChatsAppear(tab, port) {
  const size = tab.viewportSize();
  await tab.setViewportSize({ width: size.width, height: 160 });
  // More chats than the graph's scroll area shows at its smallest.
  for (let number = 0; number < 8; number++) {
    assert.equal((await fetch(`${fixture.base}/browser/gm_chat`, { method: "POST" })).status, 200);
  }
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats`);
  await appears(tab, tab.locator("[data-chat-graph]"));
  assert.equal(await tab.getByRole("button", { name: "Refresh" }).count(), 0, "nothing needs refreshing");
  const dots = () => tab.evaluate(() => Object.fromEntries([...document.querySelectorAll("[data-node-chat]")].map(node => [node.dataset.nodeChat, [node.getAttribute("cx"), node.getAttribute("cy")]])));
  const drawn = () => tab.evaluate(() => [...document.querySelectorAll("[data-chat]")].map(button => button.dataset.chat));
  const scroller = tab.locator("[data-chat-graph-scroll]");
  const atBottom = () => scroller.evaluate(element => element.scrollHeight - element.scrollTop - element.clientHeight <= 24);
  const makeChat = async () => {
    const response = await fetch(`${fixture.base}/browser/gm_chat`, { method: "POST" });
    assert.equal(response.status, 200);
    return String(await response.json());
  };

  await tab.waitForFunction(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); return pane.scrollHeight > pane.clientHeight && pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; });
  const held = await drawn();
  const dotsHeld = await dots();
  const first = await makeChat();
  await appears(tab, tab.locator(`[data-chat="${first}"]`));
  assert.deepEqual(await drawn(), [...held, first], "the new chat is the newest, below the ones drawn");
  const dotsNow = await dots();
  for (const [chat, place] of Object.entries(dotsHeld)) {
    assert.deepEqual(dotsNow[chat], place, `chat ${chat} stayed where it was drawn`);
  }
  await tab.waitForFunction(chat => { const row = document.querySelector(`[data-chat="${chat}"]`).getBoundingClientRect(); return row.bottom <= document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().bottom + 1; }, first);
  assert.ok(await atBottom(), "a pane at its bottom follows the new chat");

  // Scrolled up: a chat added below leaves what is on screen where it was.
  await scroller.evaluate(element => { element.scrollTop = 0; });
  const label = tab.locator(`[data-chat="${held[0]}"]`);
  const offset = () => label.evaluate(element => element.getBoundingClientRect().top - element.closest("[data-chat-graph-scroll]").getBoundingClientRect().top);
  const placed = await offset();
  const second = await makeChat();
  await appears(tab, tab.locator(`[data-chat="${second}"]`));
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.ok(Math.abs(await offset() - placed) <= 2, "a chat added below does not move the chats on screen");
  assert.ok(await scroller.evaluate(element => element.scrollTop === 0), "a graph scrolled to the top stays there");
  await tab.setViewportSize(size);
}

// From the oldest chat's history, "Show in graph" scrolls the graph to that chat with one request for the chats
// around it, whose reply is held while the progress is looked at. A chat that is not in the graph is said not to be.
async function checkShowInGraph(tab, port, real) {
  const oldest = String(real.chats[0].chat_id);
  // A pane too short to show the whole graph, so reaching the chat takes scrolling.
  const size = tab.viewportSize();
  await tab.setViewportSize({ width: size.width, height: 160 });
  let holding = true;
  let firstHeld;
  const held = new Promise(resolve => { firstHeld = resolve; });
  const requests = [];
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), async route => {
    requests.push(new URL(route.request().url()).search);
    if (holding && new URL(route.request().url()).searchParams.has("around")) {
      holding = false;
      firstHeld(route);
      return;
    }
    await route.continue();
  });

  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${oldest}`);
  // The socket is listening, so its first change has been and gone before the graph is asked for.
  await tab.waitForFunction(() => window.__inspectMessages.length > 0);
  await tab.locator("aside").getByRole("button", { name: "Show in graph" }).click();
  assert.equal(tab.url(), `http://127.0.0.1:${port}/?inspect=chats&chat=${oldest}`, "the graph's URL names the chat to show");
  const route = await held;
  await appears(tab, tab.getByRole("status").filter({ hasText: "Loading chats" }));
  assert.equal(await tab.locator(`[data-chat="${oldest}"]`).count(), 0, "the chat is not drawn before its window has loaded");
  await route.continue();

  const label = tab.locator(`[data-chat="${oldest}"]`);
  await appears(tab, label);
  await tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), oldest);
  await tab.waitForFunction(() => !document.querySelector('[role="status"]')?.textContent);
  assert.ok(await label.evaluate(element => {
    const row = element.getBoundingClientRect();
    const pane = element.closest("[data-chat-graph-scroll]");
    return pane.scrollHeight > pane.clientHeight && row.top >= pane.getBoundingClientRect().top - 1 && row.bottom <= pane.getBoundingClientRect().bottom + 1;
  }), "the pane is too short for the whole graph, and the graph is scrolled to the chat");
  assert.deepEqual(requests.map(search => new URLSearchParams(search).has("around")), [true], "one request, for the chats around the linked chat, and none for the newest chats first");

  await tab.goto(`http://127.0.0.1:${port}/?inspect=chats&chat=999999999`);
  await appears(tab, tab.getByText("Chat 999999999 is not in the graph."));
  await tab.setViewportSize(size);
}
