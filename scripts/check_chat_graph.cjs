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

  // The split is drawn: a lane leaves the newest chat down to its source and joins the other lane there.
  const text = await graph.innerText();
  assert.match(text, /o/, "each chat is a node");
  assert.match(text, /[├╯╮│]/, `the lanes of the split are drawn: ${text}`);
  for (const node of page.nodes) {
    assert.match(await tab.locator(`[data-chat="${node.chat_id}"]`).innerText(), new RegExp(`chat ${node.chat_id}  group ${node.interaction_group_id}`));
  }
  // Kept for looking at: whether the lanes line up is easier to judge in a picture than in assertions.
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
