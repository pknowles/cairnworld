const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// Replies to the inspector's requests that arrive after the pane has moved on must change nothing: what a view shows,
// the error it reports and the agent names it was given are those of the selection that is current. The page shell and the inspection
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
  for (const [view, id, shows] of [["chat_turn", fixture.chat_turn_id, "Technical details"], ["inference", fixture.inference_id, "Input"]]) {
    await replyAfterTheViewWasLeft(tab, port, view, id, shows);
  }
  await lateFailureIsNotShown(tab, port);
  await lateSuccessLeavesTheError(tab, port);
  await emptyChatIsNamed(tab, port);
  await renamedAgentRowIsUpdated(tab, port);
});

// Holds the first request whose path ends with `suffix` and says when it is held; `release` lets it through.
async function holdRequest(tab, suffix) {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  let reached;
  const arrived = new Promise(resolve => { reached = resolve; });
  let holding = true;
  let failed = false;
  const handler = async route => {
    if (!holding) return route.continue();
    holding = false;
    reached();
    await held;
    await (failed ? route.fulfill(UNREADABLE) : route.continue());
  };
  await tab.route(url => url.pathname.endsWith(suffix), handler);
  // A reply no page can read stands for a failed one: the harness itself fails a check on a failing HTTP status.
  return { arrived, release: () => release(), fail: () => { failed = true; release(); } };
}

const UNREADABLE = { status: 200, contentType: "application/json", body: "not a reply" };

const frames = tab => tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));

// A request for a view the pane has left fails: the view now open reports nothing. One request is the pane's own
// (an inference), the other a view's (the chat graph's window).
async function lateFailureIsNotShown(tab, port) {
  for (const [query, suffix] of [[`?inspect=inference&id=${fixture.inference_id}`, `/inspect/inferences/${fixture.inference_id}`], ["?inspect=chats", "/inspect/chats"]]) {
    const held = await holdRequest(tab, suffix);
    await tab.goto(`http://127.0.0.1:${port}/${query}`);
    await held.arrived;
    await tab.locator("aside").getByRole("button", { name: "Objects", exact: true }).click();
    await tab.locator('aside input[placeholder="Search name, type, or ID"]').waitFor();
    const answered = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith(suffix));
    held.fail();
    await (await answered).finished();
    await frames(tab);
    assert.equal(await tab.locator("aside").getByText("Could not parse", { exact: false }).count(), 0, `a failure of a view the pane left is not shown (${query})`);
    await tab.unrouteAll();
  }
}

// The view now open failed to load. A reply for the view left before it must not take the message away.
async function lateSuccessLeavesTheError(tab, port) {
  const suffix = `/inspect/chat_turns/${fixture.chat_turn_id}`;
  const held = await holdRequest(tab, suffix);
  await tab.route(url => url.pathname.endsWith("/inspect/agents"), route => route.fulfill(UNREADABLE));
  await tab.goto(`http://127.0.0.1:${port}/?inspect=chat_turn&id=${fixture.chat_turn_id}`);
  await held.arrived;
  await tab.locator("aside").getByRole("button", { name: "Agents", exact: true }).click();
  const message = tab.locator("aside").getByText("Could not parse the agent list", { exact: false });
  await message.waitFor();
  const answered = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith(suffix));
  held.release();
  await (await answered).finished();
  await frames(tab);
  assert.equal(await message.count(), 1, "the current view still says why it did not load");
  await tab.unrouteAll();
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

// A turn's or an inference's reply, held while the developer moves to the object list, changes nothing when it
// arrives: the objects stay, and nothing of the view that was left is shown.
async function replyAfterTheViewWasLeft(tab, port, view, id, shows) {
  const suffix = `/inspect/${view}s/${id}`;
  const held = await holdRequest(tab, suffix);
  await tab.goto(`http://127.0.0.1:${port}/?inspect=${view}&id=${id}`);
  await held.arrived;
  await tab.locator("aside").getByRole("button", { name: "Objects", exact: true }).click();
  await tab.locator('aside input[placeholder="Search name, type, or ID"]').waitFor();
  const answered = tab.waitForResponse(response => new URL(response.url()).pathname.endsWith(suffix));
  held.release();
  await answered;
  await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await tab.locator('aside input[placeholder="Search name, type, or ID"]').count(), 1, `the object list stays after a late ${view} reply`);
  assert.equal(await tab.locator("aside").getByText(shows, { exact: true }).count(), 0, `nothing of the ${view} view that was left is shown`);
}

// A GM chat with nothing in it yet, continuing another, opens with a heading that names its group.
async function emptyChatIsNamed(tab, port) {
  const make = async sources => {
    const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources }) });
    assert.equal(response.status, 200);
    return response.json();
  };
  const empty = await make([await make([])]);
  const window = await (await fetch(`${fixture.base}/world/${world}/inspect/chats?limit=50&around=${empty}`, { headers: { cookie: fixture.cookie } })).json();
  const group = window.chats.find(chat => chat.chat_id === empty).interaction_group_name;
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${empty}`);
  await tab.locator("aside h3").getByText(group, { exact: false }).waitFor({ timeout: 10000 });
  assert.equal(await tab.locator("aside").getByText("Loading agent\u2026").count(), 0, "an empty chat's heading is named");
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

// A character renamed while the Agents tab is open: the row of their agent, already shown, takes the new name when the
// tab reads the list again.
async function renamedAgentRowIsUpdated(tab, port) {
  await tab.goto(`http://127.0.0.1:${port}/?inspect=agents`);
  const rows = tab.locator("aside li button");
  await rows.first().waitFor();
  let oldName;
  await tab.route(url => url.pathname.endsWith("/inspect/agents"), async route => {
    const response = await route.fetch();
    const agents = await response.json();
    const renamed = agents.find(agent => agent.character_name);
    oldName = renamed.character_name;
    renamed.character_name = "Renamed Since";
    await route.fulfill({ response, json: agents });
  });
  const before = await rows.allInnerTexts();
  // A write, which has the tab read the list again.
  assert.equal((await fetch(`${fixture.base}/browser/gm_chat`, { method: "POST" })).status, 200);
  await rows.filter({ hasText: "Renamed Since" }).first().waitFor({ timeout: 10000 });
  const named = (texts, name) => texts.filter(text => text.endsWith(` ${name}`)).length;
  const after = await rows.allInnerTexts();
  assert.equal(named(after, "Renamed Since"), 1, "one row takes the new name");
  assert.equal(named(after, oldName), named(before, oldName) - 1, `and the row that said ${oldName} is gone`);
}

async function post(path, body) {
  const response = await fetch(`${fixture.base}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  assert.equal(response.status, 200);
  return response.json().catch(() => undefined);
}
