const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// The page shell and the inspection routes are the real server's. The player-chat socket is a fake that only
// says the player can act, as in check_chat_graph.cjs; the history list does not use it.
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

// The fixture's long chat holds "history line 1" to "history line 130", more than the pages the pane loads at
// a time. Opened at line 70, scrolling up reaches line 1 and scrolling down reaches line 130, with every line
// shown once and in order, and the rows already on screen stay where they were when rows are added above.
const ROWS = "aside li[id^=history-entry-]";
const lines = tab => tab.locator(ROWS).evaluateAll(rows => rows.map(row => Number(/history line (\d+)/.exec(row.innerText)[1])));

checkBrowser(server, async (tab, port) => {
  const middle = fixture.long_message_ids[69];
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${middle}`);
  const row = tab.locator(`#history-entry-${middle}`);
  await row.waitFor();

  // The deep-linked entry is brought into view and is the first row, so everything earlier is still to load.
  assert.equal((await lines(tab))[0], 70, "the window opens at the entry");
  const offsetOf = () => row.evaluate(element => element.getBoundingClientRect().top - element.closest("aside").getBoundingClientRect().top);
  const opened = await offsetOf();
  assert.ok(opened >= -1 && opened < 200, `the entry is on screen when opened, at ${opened}px`);

  // Scrolling to the top loads the page above, which keeps the row that was on screen where it was. The
  // request is held until the row has been measured, so the measurement is of the row before any rows arrive.
  const aside = tab.locator("aside").first();
  let count = await tab.locator(ROWS).count();
  const earlierPage = /\/inspect\/history\?after=/;
  let hold;
  const requested = new Promise(resolve => { hold = resolve; });
  await tab.route(earlierPage, route => {
    if (hold) {
      hold(route);
      hold = null;
    } else {
      route.continue();
    }
  });
  await aside.evaluate(element => { element.scrollTop = 0; });
  const held = await requested;
  const before = await offsetOf();
  await held.continue();
  await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  const after = await offsetOf();
  assert.ok(Math.abs(after - before) <= 2, `rows added above leave what was on screen where it was: ${before}px before, ${after}px after`);

  // Keep scrolling to the top until the first line is there.
  while ((await lines(tab))[0] !== 1) {
    count = await tab.locator(ROWS).count();
    await aside.evaluate(element => { element.scrollTop = 0; });
    await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  }
  // And down to the bottom until the last.
  while ((await lines(tab)).at(-1) !== 130) {
    count = await tab.locator(ROWS).count();
    await aside.evaluate(element => { element.scrollTop = element.scrollHeight; });
    await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  }

  const all = await lines(tab);
  assert.deepEqual(all, Array.from({ length: 130 }, (_, index) => index + 1), "every line is shown once, in order");

  // A page that arrives after the developer has moved on to another view is dropped without touching the
  // list that is gone: browser_check.cjs fails the script on any console error, such as a panic.
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${middle}`);
  await row.waitFor();
  const requestedAgain = new Promise(resolve => { hold = resolve; });
  await aside.evaluate(element => { element.scrollTop = 0; });
  const late = await requestedAgain;
  await tab.locator("aside").getByText("Agents", { exact: true }).click();
  await tab.locator("aside button").filter({ hasText: "player" }).first().waitFor();
  const answered = tab.waitForResponse(earlierPage);
  await late.continue();
  await answered;
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  await tab.evaluate(() => new Promise(requestAnimationFrame));
});
