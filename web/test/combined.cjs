// Insights and Locations in one session, at the instant of the fixtures (CONTRACT.md §8.9, `combined`). Every answer is
// recorded or computed by the Locations world; no gateway and no database.
// After `npm run build`, with Playwright on NODE_PATH: node web/test/combined.cjs [screenshot directory]
// INSIGHTS_BUILD_ROOT names another build (a directory with dist/ and dist-private/).
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require("playwright");
const { T, createSession } = require("./fixtures/combined/session.cjs");

const ORIGIN = "http://127.0.0.1";
const BUILD = process.env.INSIGHTS_BUILD_ROOT ? path.resolve(process.env.INSIGHTS_BUILD_ROOT) : path.join(__dirname, "..");
const SHOTS = process.argv[2];
const RESUME = "penatia.overview.at";
/** What the two overlays leave to check: three keys of the server, one computer that is offline and one with a full disk. */
const KEYS = ["source:aws", "price:qqq", "balance:cpf", "device:1", "device:3"];

const cases = {
  async "both halves at once"(open) {
    const { page, hash, shot } = await open();
    await page.locator('.ins-sources-btn:has-text("to check")').waitFor();
    assert.match(await page.locator(".ins-sources-btn").innerText(), new RegExp(`\\b${KEYS.length} to check`));
    await page.locator(".ins-sources-btn").click();
    const dialog = page.getByRole("dialog");
    await dialog.waitFor();
    const words = await dialog.innerText();
    for (const word of ["AWS\n", "Stale · through 26 Dec", "QQQ price missing", "Update due · 12 Sep", "tony-minipc offline", "MacBook Pro · Disk 90% full", `${KEYS.length} items to check`]) assert(words.includes(word), `${word} is not in Source status:\n${words}`);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "detached" });

    const rail = await page.locator("nav.rail").innerText();
    for (const word of ["Overview", "Locations", "Today", "Activity", "Spending", "Wealth"]) assert(rail.includes(word), `${word} is not in the navigation:\n${rail}`);
    const main = await page.locator("main").innerText();
    for (const word of ["Machines", "Needs attention", "Home", "Study", "Studio", "Living room", "Unassigned"]) {
      assert(main.toLowerCase().includes(word.toLowerCase()), `${word} is not on Today:\n${main}`);
    }
    await shot("today");
    assert.equal(await hash(), "#/insights");
  },

  async "Today leads to every kind of place and device page"(open) {
    const { page, go, hash } = await open({ session: { [RESUME]: "1/2" } });
    await page.locator('main a[href="#/locations/1/1"]').first().waitFor();
    for (const [href, heading] of [
      ["#/locations/1", "Home"],
      ["#/locations/1/1", "Study"],
      ["#/locations/1/2", "Studio"],
      ["#/locations/unassigned", "Unassigned"],
      ["#/devices/1", "tony-minipc"],
      ["#/devices?at=1%2F2", "Overview"],
      ["#/locations", "Locations"],
    ]) {
      await page.locator(`main a[href="${href}"]`).first().click();
      await page.locator("main h1", { hasText: heading }).waitFor();
      assert.equal(decodeURIComponent((await hash()).split("&")[0]), decodeURIComponent(href));
      await page.goBack();
      await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
      await page.locator('main a[href="#/locations/1/1"]').first().waitFor();
    }
    // "Needs attention" names the computer that is offline and leads to its page.
    const attention = page.locator(".ins-panel", { has: page.locator("h2", { hasText: "Needs attention" }) });
    await attention.locator('a[href="#/devices/1"]').first().click();
    await page.locator("main h1", { hasText: "tony-minipc" }).waitFor();
    await go("#/insights");
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
  },

  async "a start at the root keeps the saved room"(open) {
    const { page, go, hash, saved } = await open({ hash: "#/devices?at=1/1" });
    await page.locator("main h1", { hasText: "Overview" }).waitFor();
    await page.waitForFunction((key) => sessionStorage.getItem(key) === "1/1", RESUME);
    for (const bare of ["/", "/#"]) {
      await page.goto("about:blank");
      await page.goto(ORIGIN + bare);
      await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
      await page.locator('main a[href="#/locations/1/1"]').first().waitFor();
      assert.equal(await hash(), "#/insights");
      assert.equal(await saved(), "1/1", `after a start at ${bare}`);
    }
    await page.locator('nav.rail a[href^="#/devices"]').first().click();
    await page.locator("main h1", { hasText: "Overview" }).waitFor();
    assert.equal(decodeURIComponent(await hash()), "#/devices?at=1/1", "Overview opens in the saved room");
    // To choose all locations is still a choice.
    await go("#/devices");
    await page.waitForFunction((key) => sessionStorage.getItem(key) === null, RESUME);
  },

  async "a start at the root without the module keeps the saved room"(open) {
    const { page, go, hash, saved, session } = await open({ hash: "#/devices?at=1/1" });
    const main = page.locator("main");
    const asked = (what) => session.requests.filter((r) => r === `GET /api/v1/${what}`).length;
    await page.waitForFunction((key) => sessionStorage.getItem(key) === "1/1", RESUME);
    for (const modules of ["404", "empty"]) {
      for (const bare of ["/", "/#"]) {
        const label = `${modules}, ${bare}`;
        session.modules = modules;
        await page.goto("about:blank");
        const [lists, polls] = [asked("modules"), asked("devices")];
        await page.goto(ORIGIN + bare);
        // All locations: zspace-t2 stands in another room than the saved one.
        const everything = async () => {
          await main.locator("h1", { hasText: "Overview" }).waitFor();
          await main.getByText("zspace-t2").first().waitFor();
          await main.getByText("tony-minipc").first().waitFor();
          assert.equal(await hash(), "", label);
          assert.equal(await saved(), "1/1", label);
        };
        await everything();
        // The same after the next answers have drawn the page again.
        await page.clock.fastForward(5_000);
        for (let i = 0; i < 50 && asked("devices") < polls + 2; i++) await page.waitForTimeout(50);
        assert(asked("devices") >= polls + 2, `${label}: no second poll`);
        await page.waitForTimeout(100);
        await everything();
        assert.equal(asked("modules"), lists + 1, label);

        // The navigation leads to the saved room.
        const overview = page.locator('nav.rail a[href^="#/devices"]').first();
        assert.equal(decodeURIComponent(await overview.getAttribute("href")), "#/devices?at=1/1", label);
        await overview.click();
        await main.getByText("zspace-t2").first().waitFor({ state: "detached" });
        await main.getByText("tony-minipc").first().waitFor();
        assert.equal(await saved(), "1/1", label);
      }
      // An address that names all locations still clears the choice.
      await go("#/devices");
      await main.getByText("zspace-t2").first().waitFor();
      await page.waitForFunction((key) => sessionStorage.getItem(key) === null, RESUME);
      await go("#/devices?at=1/1");
      await page.waitForFunction((key) => sessionStorage.getItem(key) === "1/1", RESUME);
    }
  },

  async "the keyboard goes on in the page a link opened"(open) {
    const { page, go } = await open({ hash: "#/locations/1/2" });
    const focused = () => page.evaluate(() => document.activeElement.tagName);
    for (const [from, link, heading] of [
      ["#/locations/1/2", "#/devices/2", "zspace-t2"],
      ["#/devices", "#/devices/2", "zspace-t2"],
      ["#/insights", "#/locations/1/2", "Studio"],
    ]) {
      await go(from);
      const target = page.locator(`main a[href^="${link}"]`).first();
      await target.focus();
      await page.keyboard.press("Enter");
      await page.locator("main h1", { hasText: heading }).waitFor();
      await page.waitForFunction(() => document.activeElement !== document.body, null, { timeout: 2000 }).catch(() => {});
      assert.equal(await focused(), "MAIN", `from ${from} to ${link}`);
      await page.keyboard.press("Tab");
      assert.equal(await page.evaluate(() => Boolean(document.activeElement.closest("main")) && document.activeElement.tagName !== "MAIN"), true, `Tab enters ${link}`);
    }
    // A link that stays, as in the navigation, keeps the focus; a start of the app takes it nowhere.
    const rail = page.locator('nav.rail a[href^="#/locations"]').first();
    await rail.focus();
    await page.keyboard.press("Enter");
    await page.locator("main h1", { hasText: "Locations" }).waitFor();
    assert.equal(await focused(), "A");
    await page.goto("about:blank");
    await page.goto(ORIGIN);
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    assert.equal(await focused(), "BODY");
  },

  async "Undo survives a visit to Today"(open) {
    const { page, go, session } = await open({ hash: "#/locations/1/1" });
    const siteOf = () => session.world.getLocations("admin").json.placements.find((p) => p.device_id === 5);
    await page.getByRole("button", { name: "Move for NAS" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("combobox", { name: "Room" }).selectOption({ index: 0 });
    await dialog.getByRole("button", { name: "Save" }).click();
    await dialog.waitFor({ state: "hidden" });
    await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).waitFor();
    assert.deepEqual(siteOf(), { device_id: 5, site_id: 1, room_id: null });
    await go("#/insights");
    // The computer now stands at the site, in no room.
    await page.locator('main a[href="#/locations/1/direct"]').first().click();
    await page.getByText("NAS").first().waitFor();
    await go("#/insights");
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    await go("#/locations/1/1");
    await page.locator("#plc-move-result").getByRole("button", { name: "Undo" }).click();
    await page.getByRole("button", { name: "Move for NAS" }).waitFor();
    assert.deepEqual(siteOf(), { device_id: 5, site_id: 1, room_id: 1 });
    assert.equal(session.writes, 2);
  },

  async "the phone tabs and the Monitoring drawer"(open) {
    const { page, hash, shot } = await open({ width: 390, height: 844, touch: true, session: { [RESUME]: "1/1" } });
    await page.locator(".ins-page h1", { hasText: "Today" }).waitFor();
    const tabs = page.locator("nav.ins-tabs");
    assert.equal(await tabs.isVisible(), true);
    for (const [tab, heading] of [["Spending", "Spending"], ["Wealth", "Wealth"], ["Today", "Today"]]) {
      await tabs.getByText(tab, { exact: true }).tap();
      await page.locator(".ins-page h1", { hasText: heading }).waitFor();
    }
    for (const [link, heading, want] of [["Overview", "Overview", "#/devices?at=1/1"], ["Locations", "Locations", "#/locations"]]) {
      await tabs.getByText("Monitoring", { exact: true }).tap();
      const drawer = page.getByRole("dialog", { name: "Monitoring" });
      await drawer.waitFor();
      if (link === "Overview") await shot("drawer");
      await drawer.getByRole("link", { name: link }).first().tap();
      await drawer.waitFor({ state: "detached" });
      await page.locator("main h1", { hasText: heading }).waitFor();
      assert.equal(decodeURIComponent(await hash()), want);
      assert((await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)) <= 0, `${link} is too wide`);
    }
  },
};

async function main() {
  for (const file of ["dist/index.html", "dist-private/module.js", "dist-private/module.css"]) {
    assert(fs.existsSync(path.join(BUILD, file)), `${file} is missing; run npm run build`);
  }
  if (SHOTS) fs.mkdirSync(SHOTS, { recursive: true });
  const browser = await chromium.launch({ channel: "chrome", headless: true }).catch(() => chromium.launch({ headless: true }));
  const failed = [];
  try {
    await Promise.all(
      Object.entries(cases).map(async ([name, run]) => {
        const session = createSession({ origin: ORIGIN, publicDir: path.join(BUILD, "dist"), privateDir: path.join(BUILD, "dist-private") });
        let context, page;
        const open = async ({ hash = "", width = 1440, height = 900, touch = false, session: stored = {} } = {}) => {
          context = await browser.newContext({ viewport: { width, height }, hasTouch: touch, isMobile: touch, colorScheme: "dark", reducedMotion: "reduce", timezoneId: "Asia/Singapore", locale: "en-GB" });
          page = await context.newPage();
          page.setDefaultTimeout(15_000);
          await page.clock.install({ time: T });
          page.on("pageerror", (e) => session.problems.push(`page error: ${e.message}`));
          const allowed = (url) => session.modules === "404" && url === `${ORIGIN}/api/v1/modules`;
          page.on("console", (m) => m.type() === "error" && !allowed(m.location().url) && session.problems.push(`console: ${m.text()}`));
          page.on("response", (r) => r.status() >= 400 && !(r.status() === 404 && allowed(r.url())) && session.problems.push(`${r.status()} ${r.url()}`));
          await page.route("**/*", session.route);
          await page.addInitScript((entries) => {
            if (location.protocol === "about:") return;
            localStorage.setItem("penatia.token", "fixture-token");
            // Only at the first start: a later one must find what the page left.
            if (!sessionStorage.getItem("test.seeded")) for (const [key, value] of Object.entries({ ...entries, "test.seeded": "1" })) sessionStorage.setItem(key, value);
          }, stored);
          await page.goto(`${ORIGIN}/${hash}`);
          return {
            page,
            session,
            hash: () => page.evaluate(() => location.hash),
            saved: () => page.evaluate((key) => sessionStorage.getItem(key), RESUME),
            go: (next) => page.evaluate((h) => { location.hash = h; }, next),
            shot: (what) => SHOTS && page.screenshot({ path: path.join(SHOTS, `combined-${what}.png`), fullPage: true }),
          };
        };
        try {
          await run(open);
          assert.deepEqual(session.problems, []);
          console.log(`  ok   ${name}`);
        } catch (e) {
          failed.push(name);
          console.log(`  FAIL ${name}\n${e.message}\n${session.problems.join("\n")}`);
          if (SHOTS) await page?.screenshot({ path: path.join(SHOTS, `failed-${failed.length}.png`), fullPage: true }).catch(() => {});
        } finally {
          await context?.close();
        }
      }),
    );
  } finally {
    await browser.close();
  }
  assert.deepEqual(failed, [], `${failed.length} of ${Object.keys(cases).length} cases failed`);
  console.log(`combined.cjs passed (${Object.keys(cases).length} cases)`);
}

main().catch((e) => {
  console.error(e.message);
  process.exitCode = 1;
});
