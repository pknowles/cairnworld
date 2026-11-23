const { createServer } = require("node:http");
const { forward, forwardWebSockets, checkBrowser } = require("./browser_check.cjs");

// A hydrated page loads without a console error or a failed request (browser_check.cjs fails the script on
// either). The landing page's island reads its worlds as soon as its socket opens, which only happens once the
// wasm has run, so seeing that request is seeing the page hydrate.
const server = createServer((request, response) => {
  forward(request, response).catch(error => server.emit("error", error));
});
server.on("upgrade", forwardWebSockets(server, "/changes/ws"));

checkBrowser(server, async (tab, port) => {
  const hydrated = tab.waitForResponse(response => new URL(response.url()).pathname === "/worlds/list");
  await tab.goto(`http://127.0.0.1:${port}/`);
  await hydrated;
}).catch(error => { console.error(error); process.exitCode = 1; });
