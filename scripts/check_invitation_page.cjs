const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { fixture, forward, forwardWebSocket, checkBrowser } = require("./browser_check.cjs");

// An invitation page keeps itself up to date: a link used up or revoked while the page is open says so, with no
// reload. The page acts as whoever `session` names; the fixture's owner makes and revokes the links.
let session = "";
const server = createServer((request, response) => {
  forward(request, response, request.url, undefined, session).catch(error => server.emit("error", error));
});
server.on("upgrade", (request, socket, head) => {
  assert.match(request.url, /^\/invite\/[A-Za-z0-9]+\/changes\/ws$/, "the only socket an invitation page opens");
  forwardWebSocket(server, request.url, request.url, session)(request, socket, head);
});

checkBrowser(server, async (tab, port) => {
  const world = `${fixture.base}/world/${fixture.modal_world_id}`;
  const post = (url, cookie, body = "") => fetch(url, { method: "POST", headers: { cookie, "content-type": "application/x-www-form-urlencoded" }, body, redirect: "manual" });
  const tokens = async () => (await (await fetch(`${world}/page`, { headers: { cookie: fixture.cookie } })).json()).invitations.map(invitation => invitation.token);
  const invite = async maxUses => {
    const before = await tokens();
    assert.equal((await post(`${world}/invitations`, fixture.cookie, maxUses ? `max_uses=${maxUses}` : "")).status, 303);
    return (await tokens()).find(token => !before.includes(token));
  };
  const revoke = async token => assert.equal((await post(`${world}/invitations/${token}/revoke`, fixture.cookie)).status, 303);
  const open = async token => {
    await tab.goto(`http://127.0.0.1:${port}/invite/${token}`);
    // The island is hydrated once its socket is open.
    await tab.evaluate(() => { window.invitationPageMarker = "same page"; });
  };
  const sameDocument = async () => assert.equal(await tab.evaluate(() => window.invitationPageMarker), "same page", "the page was updated in place, not reloaded");
  const login = tab.getByRole("link", { name: "Log in with Google to join" });
  const join = tab.getByRole("button", { name: "Join world", exact: true });
  const used = tab.getByText("This invitation has no uses left", { exact: false });
  const gone = tab.getByText("This invitation does not exist or was revoked.", { exact: true });

  // Signed out, a link with one use: the last use is taken while the page is open.
  const single = await invite(1);
  await open(single);
  await login.waitFor();
  assert.equal(await join.count(), 0, "a signed-out visitor is not offered to join");
  assert.equal((await post(`${fixture.base}/invite/${single}`, fixture.joiner_cookie)).status, 303);
  await used.waitFor();
  await sameDocument();
  await login.waitFor();
  await revoke(single);
  await gone.waitFor();
  await sameDocument();
  assert.equal(await login.count(), 0, "a revoked link offers nothing");

  // Signed in as a player of the world, a link with no use limit: revoked while the page is open.
  session = fixture.cookie;
  const unlimited = await invite(null);
  await open(unlimited);
  await tab.getByText("Signed in as", { exact: false }).waitFor();
  await join.waitFor();
  await revoke(unlimited);
  await gone.waitFor();
  await sameDocument();
  assert.equal(await join.count(), 0, "a revoked link offers nothing");

  // A link that is already gone follows nothing: no socket is opened.
  let sockets = 0;
  tab.on("websocket", () => { sockets += 1; });
  await open(unlimited);
  await gone.waitFor();
  assert.equal(sockets, 0, "a gone link opens no socket");
}).catch(error => { console.error(error); process.exitCode = 1; });
