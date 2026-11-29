const { launchOptions } = require("./browser_check.cjs");
const { chromium } = require("playwright-core");

// The one Chrome the browser checks of a run share, since starting one takes seconds: each connects and opens a
// context of its own, which shares no cookies or storage with the others'. Prints the address to connect to, and
// closes Chrome when its input ends.
(async () => {
  const server = await chromium.launchServer(launchOptions());
  console.log(server.wsEndpoint());
  process.stdin.on("end", () => server.close());
  process.stdin.resume();
})();
