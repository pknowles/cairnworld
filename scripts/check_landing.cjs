const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { fixture, forward, forwardWebSockets, checkBrowser } = require("./browser_check.cjs");

// The landing page lists the signed-in user's worlds and keeps the list up to date while it is open: a world made
// elsewhere appears with no reload.
const server = createServer((request, response) => {
  forward(request, response).catch(error => server.emit("error", error));
});
server.on("upgrade", forwardWebSockets(server, "/changes/ws"));

checkBrowser(server, async (tab, port) => {
  await tab.goto(`http://127.0.0.1:${port}/`);
  const worlds = tab.locator("ul.menu li a");
  await worlds.first().waitFor();
  const shown = await worlds.count();
  // Mark this document: a reload would lose the mark.
  await tab.evaluate(() => { window.landingMarker = "same page"; });

  const made = await fetch(`${fixture.base}/worlds`, { method: "POST", headers: { cookie: fixture.cookie }, redirect: "manual" });
  assert.equal(made.status, 303);
  await tab.waitForFunction(count => document.querySelectorAll("ul.menu li a").length > count, shown);
  assert.equal(await worlds.count(), shown + 1, "the new world is listed once");
  assert.equal(await tab.evaluate(() => window.landingMarker), "same page", "the page was updated in place, not reloaded");
}).catch(error => { console.error(error); process.exitCode = 1; });
