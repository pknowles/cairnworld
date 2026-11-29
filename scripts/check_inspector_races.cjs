const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// Replies to the inspector's requests that arrive after the pane has moved on must change nothing: what a view shows
// and the agent names it was given are those of the selection that is current. The page shell and the inspection
// routes are the real server's; the player-chat socket only says the player can act.
const world = fixture.world_id;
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
  await replyAfterTheSelectionWasCleared(tab, port);
  await runningAgentIsNamed(tab, port);
});

// Holds the first request whose path ends with `suffix` and says when it is held; `release` lets it through.
async function holdRequest(tab, suffix) {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  let reached;
  const arrived = new Promise(resolve => { reached = resolve; });
  let holding = true;
  const handler = async route => {
    if (!holding) return route.continue();
    holding = false;
    reached();
    await held;
    await route.continue();
  };
  await tab.route(url => url.pathname.endsWith(suffix), handler);
  return { arrived, release: () => release() };
}

// The Agents reply is held while the pane goes Back to a page with no selection; when it arrives the pane stays empty.
async function replyAfterTheSelectionWasCleared(tab, port) {
  await tab.goto(`http://127.0.0.1:${port}/`);
  const agents = await holdRequest(tab, "/inspect/agents");
  // The page's own handler of address changes selects what the new address names.
  await tab.evaluate(() => {
    history.pushState(null, "", "/?inspect=agents");
    window.dispatchEvent(new PopStateEvent("popstate"));
  });
  await agents.arrived;
  await tab.goBack();
  await tab.waitForFunction(() => !location.search.includes("inspect="));
  const answered = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith("/inspect/agents"));
  agents.release();
  await answered;
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await tab.locator("aside button").filter({ hasText: "player" }).count(), 0, "a reply for a view the pane left shows nothing");
}

// An agent that starts an inference in the open turn is named from its record as soon as it runs, not only when it
// finishes: the turn is read again on the start.
async function runningAgentIsNamed(tab, port) {
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chat_turn&id=${fixture.live_chat_turn_id}`);
  await tab.locator("aside").getByText("Technical details", { exact: false }).first().waitFor();
  const reread = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith(`/inspect/chat_turns/${fixture.live_chat_turn_id}`));
  const started = await post("/browser/inference/start", { agent_id: fixture.live_agent_id, chat_turn_id: fixture.live_chat_turn_id, parent_tool_execution_id: null });
  await tab.locator("aside").getByText("Running…", { exact: true }).waitFor();
  await reread;
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await tab.locator("aside").getByText("Loading agent…").count(), 0, "a running agent is named");
  await post("/browser/inference/finish", { agent_id: fixture.live_agent_id, chat_turn_id: fixture.live_chat_turn_id, inference_id: started, content: "Done." });
}

async function post(path, body) {
  const response = await fetch(`${fixture.base}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  assert.equal(response.status, 200);
  return response.json().catch(() => undefined);
}
