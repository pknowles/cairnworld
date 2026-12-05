const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { fixture, forward, forwardWebSockets, checkBrowser } = require("./browser_check.cjs");

// Real production route: /world/:id resolves the real session and real
// store data (the browser_checks fixture's owner, world and developer_mode
// state), not a handwritten page.
const server = createServer((request, response) => {
  forward(request, response).catch(error => server.emit("error", error));
});

// The page hears when game data changes; with Developer Mode on it also opens the live inspection socket.
server.on("upgrade", forwardWebSockets(server, `/world/${fixture.modal_world_id}/changes/ws`, `/world/${fixture.modal_world_id}/inspect/events`));

checkBrowser(server, async (tab, port) => {
  // Server-rendered controls must work before hydration attaches handlers.
  let allowScripts;
  const scriptsAllowed = new Promise(resolve => { allowScripts = resolve; });
  await tab.route("**/pkg/*.js", async route => {
    await scriptsAllowed;
    await route.continue();
  });
  try {
    await tab.goto(`http://127.0.0.1:${port}/world/${fixture.modal_world_id}`, { waitUntil: "commit" });
    await tab.getByRole("button", { name: "Enable Developer Mode", exact: true }).waitFor();

    // The warning is a real <dialog>: closed by default, not an inline block
    // that already occupies page flow.
    assert.equal(await tab.locator("dialog[open]").count(), 0, "the warning dialog starts closed");

    await tab.getByRole("button", { name: "Enable Developer Mode", exact: true }).click();
    await tab.locator("dialog[open]").waitFor();
    await tab.getByText("Enabling Developer Mode exposes complete internal game state", { exact: false }).waitFor();

    // Cancel closes the dialog without submitting the real enable form.
    await tab.getByRole("button", { name: "Cancel", exact: true }).click();
    await tab.waitForFunction(() => document.querySelector("dialog[open]") === null);
    assert.equal(tab.url(), `http://127.0.0.1:${port}/world/${fixture.modal_world_id}`, "cancelling never navigates");

    // Finish loading assets before the form navigates away from this page.
    allowScripts();
    await tab.waitForLoadState("networkidle");

    // Confirming submits the real enable form against the real owner-toggle
    // route (a 303 redirect back to world detail, like any plain HTML form
    // post) with the state now on.
    await tab.getByRole("button", { name: "Enable Developer Mode", exact: true }).click();
    await tab.locator("dialog[open]").waitFor();
    const enableRedirect = tab.waitForResponse(r => r.request().method() === "POST" && r.url().endsWith(`/world/${fixture.modal_world_id}/developer-mode`));
    await tab.getByRole("button", { name: "Enable anyway", exact: true }).click();
    assert.equal((await enableRedirect).status(), 303);
    await tab.getByText("Developer Mode is on", { exact: false }).waitFor();
    assert.equal(tab.url(), `http://127.0.0.1:${port}/world/${fixture.modal_world_id}`, "the redirect lands back on world detail");

    // The world's own page hosts the inspection panel, listing its agents.
    await tab.getByRole("heading", { name: "Inspect", exact: true }).waitFor();
    await tab.locator("aside").getByText("GM chats", { exact: true }).waitFor();
    // Its starting view is not a choice the visitor made, so it leaves the
    // address (and the Back button) alone; the panel is beside the page.
    assert.equal(tab.url(), `http://127.0.0.1:${port}/world/${fixture.modal_world_id}`, "opening the panel does not rewrite the address");
    const panel = await tab.locator("aside").boundingBox();
    const page = await tab.locator("section.card").boundingBox();
    assert.ok(panel.x >= page.x + page.width, `the panel sits beside the page, not below it: panel ${JSON.stringify(panel)}, page ${JSON.stringify(page)}`);

    // Closing it gives the space back, leaving only the reopen strip.
    await tab.getByRole("button", { name: "Close", exact: true }).click();
    const strip = tab.locator("#inspect-strip");
    await strip.waitFor();
    const reserved = await strip.locator("xpath=ancestor::div[contains(@class,'lg:sticky')]").boundingBox();
    assert.ok(reserved.width < 80, "the closed panel reserves only a narrow strip");
    await strip.click();
    await tab.getByRole("heading", { name: "Inspect", exact: true }).waitFor();

    // The page keeps itself up to date: an invitation made, a player who joins and a player removed all appear
    // while it is open, with no reload (the mark on this document would be lost) and no button.
    await tab.evaluate(() => { window.worldPageMarker = "same page"; });
    const world = `${fixture.base}/world/${fixture.modal_world_id}`;
    const post = (url, cookie, body = "") => fetch(url, { method: "POST", headers: { cookie, "content-type": "application/x-www-form-urlencoded" }, body, redirect: "manual" });
    const invitationLinks = () => tab.locator('a[href^="/invite/"]').evaluateAll(links => links.map(link => link.getAttribute("href")));
    const linksBefore = await invitationLinks();
    assert.equal((await post(`${world}/invitations`, fixture.cookie, "max_uses=2")).status, 303);
    await tab.waitForFunction(count => document.querySelectorAll('a[href^="/invite/"]').length > count, linksBefore.length);
    const token = (await invitationLinks()).find(link => !linksBefore.includes(link)).replace("/invite/", "");
    const players = tab.locator("h2", { hasText: "Players" }).locator("xpath=..").locator("> ul > li");
    const playersShown = await players.count();
    assert.equal((await post(`${fixture.base}/invite/${token}`, fixture.viewer_cookie)).status, 303);
    await tab.waitForFunction(count => [...document.querySelectorAll("h2")].find(heading => heading.textContent === "Players").parentElement.querySelectorAll(":scope > ul > li").length > count, playersShown);
    await tab.getByText("(active)", { exact: false }).nth(1).waitFor();
    assert.equal((await post(`${world}/members/${fixture.viewer_id}`, fixture.cookie)).status, 303);
    await tab.getByText("(removed)", { exact: false }).waitFor();
    // The inspection panel comes and goes with Developer Mode, in place, when someone else changes the mode.
    assert.equal((await post(`${world}/developer-mode`, fixture.cookie, "enabled=false")).status, 303);
    await tab.waitForFunction(() => document.querySelector("aside") === null);
    assert.equal((await post(`${world}/developer-mode`, fixture.cookie, "enabled=true")).status, 303);
    await tab.locator("aside").waitFor();
    assert.equal(await tab.evaluate(() => window.worldPageMarker), "same page", "the page was updated in place, not reloaded");
    // On a wide screen this page's pane is resized by its edge too.
    const size = tab.viewportSize();
    await tab.setViewportSize({ width: 1280, height: 700 });
    const paneWidth = () => tab.evaluate(() => document.querySelector("aside").getBoundingClientRect().width);
    const handle = await tab.locator("[data-inspect-resize]").boundingBox();
    const opened = await paneWidth();
    await tab.mouse.move(handle.x + handle.width / 2, handle.y + 50);
    await tab.mouse.down();
    await tab.mouse.move(handle.x - 150, handle.y + 50, { steps: 5 });
    await tab.mouse.up();
    await tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.ok(await paneWidth() - opened >= 145, `dragging widens the world page's pane: ${opened} to ${await paneWidth()}`);
    await tab.setViewportSize(size);
  } finally {
    allowScripts();
    await tab.waitForLoadState("networkidle");
  }
}).catch(error => { console.error(error); process.exitCode = 1; });
