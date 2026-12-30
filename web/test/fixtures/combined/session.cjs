// One session that serves both halves at T: the recorded Insights answers of the overlay `combined-insights` and the
// Locations world of `combined-devices`, the one its recorded answers were generated from. No figure is made up here
// (CONTRACT.md §8.9).
const fs = require("node:fs");
const path = require("node:path");
const insights = require("../insights/manifest.cjs");
const places = require("../places/manifest.cjs");
const { T, createWorld } = require("../places/engine.cjs");

const TICKET = "c".repeat(64);

/** `session.modules` says how the module list is answered: "owner", "404" (another login, or Insights off) or "empty". */
function createSession({ origin, publicDir, privateDir }) {
  const recorded = insights.loadManifest(path.join(__dirname, "../insights"));
  const recordedPlaces = places.loadManifest();
  const world = createWorld("combined-devices", "admin");
  const session = { world, requests: [], problems: [], writes: 0, modules: "owner" };

  function answer({ method, pathname, query, search, body }) {
    if (pathname === "/api/v1/modules") {
      if (session.modules === "404") return { status: 404, json: { error: "not found" } };
      if (session.modules === "empty") return { status: 200, json: { modules: [] } };
      const file = (name) => `/api/v1/modules/a/${TICKET}/module.${name}`;
      return { status: 200, json: { modules: [{ id: "insights", home: "#/insights", script: file("js"), style: file("css") }] } };
    }
    if (pathname.startsWith("/api/v1/insights/")) {
      const hit = recorded.lookup({ overlay: "combined-insights", role: "owner", method, path: pathname, query: insights.canonicalQuery(pathname, search, { materialiseDefaults: true }), step: "" });
      return { status: hit.entry.status, json: hit.body };
    }
    if (pathname === "/api/v1/provisioning") return { status: 200, json: { discovered: [], paired: [] } };
    if (pathname === "/api/v1/audit") return { status: 200, json: { audit: [] } };
    if (method === "POST" && pathname === "/api/v1/locations") {
      session.writes++;
      return world.handleCatalogWrite(body, "admin");
    }
    if (pathname === "/api/v1/devices" || (pathname === "/api/v1/locations" && !session.writes)) {
      return places.lookupResponse(recordedPlaces, { overlay: "combined-devices", role: "admin", method, path: pathname, query: "", step: "" });
    }
    if (pathname === "/api/v1/locations") return world.getLocations("admin");
    if (pathname === "/api/v1/locations/placements") return world.handlePlacements(query, "admin");
    if (pathname === "/api/v1/locations/telemetry") return world.handleTelemetry(query, "admin");
    if (pathname === "/api/v1/locations/audit") return world.handleAudit(query, "admin");
    const device = /^\/api\/v1\/devices\/(\d+)\/(measurements|telemetry)$/.exec(pathname);
    if (device) return world[device[2] === "telemetry" ? "handleDeviceTelemetry" : "handleMeasurements"](Number(device[1]), query);
    throw new Error("no such path");
  }

  session.route = async (route) => {
    const req = route.request();
    const url = new URL(req.url());
    if (url.origin !== origin) {
      session.problems.push(`request to ${req.url()}`);
      return route.abort();
    }
    const { pathname } = url;
    const file = /^\/api\/v1\/modules\/a\/([0-9a-f]{64})\/(module\.(?:js|css))$/.exec(pathname);
    if (file && file[1] === TICKET) return route.fulfill({ path: path.join(privateDir, file[2]) });
    if (!pathname.startsWith("/api/")) {
      const full = path.join(publicDir, pathname === "/" ? "index.html" : pathname);
      return fs.existsSync(full) ? route.fulfill({ path: full }) : route.abort();
    }
    session.requests.push(`${req.method()} ${pathname}`);
    try {
      const res = answer({ method: req.method(), pathname, query: Object.fromEntries(url.searchParams), search: url.search.slice(1), body: req.method() === "POST" ? req.postDataJSON() : null });
      return await route.fulfill({ status: res.status, json: res.json });
    } catch (e) {
      session.problems.push(`${req.method()} ${pathname}${url.search}: ${e.message}`);
      return route.fulfill({ status: 500, json: { error: "not recorded" } }).catch(() => {});
    }
  };
  return session;
}

module.exports = { T, createSession };
