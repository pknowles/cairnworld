const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// A chat made in each of the moments a graph can miss it: after its first read and before its live socket listens,
// while the socket is down, and while a window request is on its way. In each the chat must appear without a
// reload and without anything being pressed but Reconnect. The page shell and the inspection routes are the real
// server's; the player-chat socket is a fake that only says the player can act, as in check_chat_graph.cjs.
const chatPath = `/world/${fixture.world_id}/characters/2/ws`;
const inspectPath = `/world/${fixture.world_id}/inspect/events`;

// The live inspection socket is held until this resolves, so a commit can come between a graph's first read and
// the moment the server starts listening for it.
let socketGate = Promise.resolve();

// Requests for the world's agent list: the graph needs none, because it carries the names of what it shows.
let agentRequests = 0;

const server = createServer((request, response) => {
  const path = new URL(request.url, "http://localhost").pathname;
  if (path.endsWith("/inspect/agents")) agentRequests++;
  const data = path === "/" ? { world_id: fixture.world_id, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  if (request.url === inspectPath) {
    socketGate.then(() => forwardWebSocket(server, inspectPath)(request, socket, head)).catch(error => server.emit("error", error));
    return;
  }
  assert.equal(request.url, chatPath);
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

checkBrowser(server, async (tab, port) => {
  // Records the page's live inspection sockets and what they say, so a check can close one from the browser (the
  // page's own handling of a closed socket is what is tested) and wait for a change to have arrived.
  await tab.addInitScript(() => {
    const OriginalWebSocket = window.WebSocket;
    window.__inspectSockets = [];
    window.__inspectMessages = [];
    window.WebSocket = class extends OriginalWebSocket {
      constructor(url, protocols) {
        super(url, protocols);
        if (String(url).includes("/inspect/events")) {
          window.__inspectSockets.push(this);
          this.addEventListener("message", event => window.__inspectMessages.push(event.data));
        }
      }
    };
  });
  const base = `http://127.0.0.1:${port}/`;
  const label = chat => tab.locator(`[data-chat="${chat}"]`);
  const makeChat = async () => {
    const response = await fetch(`${fixture.base}/browser/gm_chat`, { method: "POST" });
    assert.equal(response.status, 200);
    return String(await response.json());
  };
  const changesHeard = () => tab.evaluate(() => window.__inspectMessages.filter(message => message.includes("data_changed")).length);

  // 1. A chat made after the first read and before the server listens for the page's socket.
  let release;
  socketGate = new Promise(resolve => { release = resolve; });
  await tab.goto(`${base}?inspect=chats`);
  await tab.locator("[data-chat-graph]").waitFor();
  const drawn = await tab.locator("[data-chat]").count();
  const first = await makeChat();
  assert.equal(await label(first).count(), 0, "nothing tells the page about the chat yet: its socket is not listening");
  assert.equal(await tab.locator("[data-chat]").count(), drawn);
  release();
  await label(first).waitFor();

  // 2. A chat made while the socket is down appears once the page reconnects.
  await tab.evaluate(() => window.__inspectSockets.forEach(socket => socket.close()));
  await tab.locator("aside").getByText("Live updates connection closed.", { exact: false }).waitFor();
  const second = await makeChat();
  assert.equal(await label(second).count(), 0, "a page whose socket is down does not know the chat");
  await tab.locator("aside").getByRole("button", { name: "Reconnect", exact: true }).click();
  await label(second).waitFor();

  // 3. A chat made while a window request is on its way: its reply is already behind, and the change that arrives
  // meanwhile is read once the reply has landed.
  const oldest = String((await (await fetch(`${fixture.base}/world/${fixture.world_id}/inspect/chats?limit=200`, { headers: { cookie: fixture.cookie } })).json()).chats[0].chat_id);
  let holding = true;
  let reached;
  const behind = new Promise(resolve => { reached = resolve; });
  await tab.route(url => url.pathname.endsWith("/inspect/chats") && url.searchParams.get("around") === oldest, async route => {
    if (!holding) return route.continue();
    holding = false;
    // The server answers now, before the chat below is made, and the page is given the answer later.
    reached({ route, response: await route.fetch() });
  });
  await tab.goto(`${base}?inspect=chats&chat=${oldest}`);
  const { route, response } = await behind;
  await tab.waitForFunction(() => window.__inspectSockets.some(socket => socket.readyState === WebSocket.OPEN));
  const heard = await changesHeard();
  const third = await makeChat();
  await tab.waitForFunction(count => window.__inspectMessages.filter(message => message.includes("data_changed")).length > count, heard);
  assert.equal(await label(third).count(), 0, "the page has not been given a window yet");
  await route.fulfill({ response });
  await label(third).waitFor();
  assert.equal(await tab.locator(`[data-chat="${oldest}"]`).count(), 1, "the linked chat is still drawn");

  // 4. Updates the page missed: the server says so with ResyncRequired, and the graph reads its window again in
  // place: the rows it shows are the same elements afterwards, not rebuilt. No chat is made, so no other change
  // reaches the page: the read is the resync's. The message is delivered to the page's own socket handler, so the
  // page's handling of it is what is tested.
  await tab.route(url => url.pathname.endsWith("/inspect/chats"), route => route.continue());
  const shown = await tab.locator("[data-chat]").count();
  await tab.evaluate(() => document.querySelectorAll("[data-chat]").forEach(row => { row.dataset.original = "yes"; }));
  const read = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/chats"));
  await tab.evaluate(() => window.__inspectSockets[0].dispatchEvent(new MessageEvent("message", { data: JSON.stringify({ type: "resync_required", skipped: 3 }) })));
  await tab.locator("aside").getByText("3 earlier live updates were missed", { exact: false }).waitFor();
  await read;
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await tab.locator("[data-chat][data-original]").count(), shown, "the graph was read again in place: every row it showed is the same element");
  assert.equal(await tab.locator("[data-chat]").count(), shown, "and shows nothing else");

  // 5. An update that lands before the scroll that follows opening has happened does not undo it. Animation frames
  // are held back here, so the graph's second read is answered before the first frame: the graph must still end at
  // the bottom, where the newest chats are.
  const slow = await tab.context().newPage();
  await slow.setViewportSize({ width: 1280, height: 400 });
  await slow.addInitScript(() => {
    window.requestAnimationFrame = callback => setTimeout(() => callback(performance.now()), 300);
    const OriginalWebSocket = window.WebSocket;
    window.__inspectMessages = [];
    window.WebSocket = class extends OriginalWebSocket {
      constructor(url, protocols) {
        super(url, protocols);
        if (String(url).includes("/inspect/events")) this.addEventListener("message", event => window.__inspectMessages.push(event.data));
      }
    };
  });
  let windowReads = 0;
  slow.on("request", request => { if (new URL(request.url()).pathname.endsWith("/inspect/chats")) windowReads++; });
  await slow.goto(`${base}?inspect=chats`);
  await slow.locator("[data-chat-graph]").waitFor();
  await slow.waitForFunction(() => window.__inspectMessages.length > 0);
  await slow.waitForFunction(() => document.querySelector("[data-chat-graph-scroll]").scrollHeight > document.querySelector("[data-chat-graph-scroll]").clientHeight);
  // Past the held-back frames of both reads: a result is looked at only once nothing is left to happen.
  for (let frame = 0; frame < 3; frame++) await slow.evaluate(() => new Promise(requestAnimationFrame));
  assert.ok(windowReads >= 1);
  assert.ok(await slow.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); return pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; }), "the graph is at the bottom after an update landed before its opening scroll");
  await slow.close();

  // 6. A chat a link names that is not in the graph stays said when the window is read again: the read the graph
  // makes once its socket is active gives the newest rows and says nothing of the link.
  let releaseSocket;
  socketGate = new Promise(resolve => { releaseSocket = resolve; });
  await tab.goto(`${base}?inspect=chats&chat=999999999`);
  const said = tab.getByText("Chat 999999999 is not in the graph.");
  await said.waitFor();
  const reread = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/chats"));
  releaseSocket();
  await reread;
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await said.count(), 1, "the graph still says the chat is not in it after reading again");

  // 7. A line shows the colour the server gives it now, not the one it was first drawn in. A merge's line from its
  // older source is in that source's group while the source has one successor, and in the merge's own group once the
  // source has two, which happens when a later chat continues it.
  await tab.goto(`${base}?inspect=chats`);
  await tab.locator("[data-chat-graph]").waitFor();
  const makeIn = async sources => {
    const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: fixture.world_id, sources }) });
    assert.equal(response.status, 200);
    return await response.json();
  };
  const older = await makeIn([]);
  const other = await makeIn([]);
  const merge = await makeIn([older, other]);
  await label(String(merge)).waitFor();
  const groups = new Map((await (await fetch(`${fixture.base}/world/${fixture.world_id}/inspect/chats?limit=200`, { headers: { cookie: fixture.cookie } })).json()).chats.map(chat => [chat.chat_id, chat.interaction_group_id]));
  const lineGroups = chat => tab.evaluate(chat => [...new Set([...document.querySelectorAll(`svg path[data-edge-piece^="${chat}-0-"][data-layer="vertical"]`)].map(piece => Number(piece.dataset.group)))], chat);
  assert.deepEqual(await lineGroups(merge), [groups.get(older)], "the merge's line from its older source is that source's group while it has one successor");
  const continued = await makeIn([older]);
  await label(String(continued)).waitFor();
  await tab.waitForFunction(([chat, group]) => {
    const pieces = [...document.querySelectorAll(`svg path[data-edge-piece^="${chat}-0-"][data-layer="vertical"]`)];
    return pieces.length > 0 && pieces.every(piece => Number(piece.dataset.group) === group);
  }, [merge, groups.get(merge)]);
  // The graph, opened, linked to, scrolled and updated live above, asked for no agent list. The Agents tab does ask,
  // so the count can tell the difference.
  assert.equal(agentRequests, 0, "the graph reads no agent list");
  const listRead = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/agents"));
  await tab.goto(`${base}?inspect=agents`);
  await listRead;
  assert.equal(agentRequests, 1, "the Agents tab reads the list once when it opens");
});
