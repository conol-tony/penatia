# Penatia Insights UI

Owner-only Insights interface for Penatia (`web/src/insights/`), loaded dynamically through the generic public shell module loader (`web/src/shell/`).

## Build outputs and installation

`npm run build` in `web/` runs `tsc --noEmit` and produces two independent outputs:

1. **Public web root (`web/dist/`)** — the public monitoring application and the generic module loader (`web/src/shell/`). It contains **no** Insights components, routes, CSS, labels, or fixture data. Unauthenticated and non-owner browsers download only this tree.
2. **Private module directory (`web/dist-private/`)** — built by `web/vite.insights.config.ts` and containing **only** two files:
   - `module.js` — single ESM bundle with zero remaining `import` statements (static, side-effect, or dynamic); React, `react/jsx-runtime`, `react-dom`, and shell helpers (`request`, `useLocations`) are accessed through the host object published by the public shell before import.
   - `module.css` — private Insights styles prefixed with `ins-`, reusing the design tokens from `web/src/styles.css` unchanged.

### Deployment path

Install the contents of `web/dist-private/` in a sibling directory named **the web root's name plus `-private`** (for example, if the public web root is `/var/lib/penatia/web`, install the private output at `/var/lib/penatia/web-private/`). [The backend guide](insights.md#the-private-web-module) says where the gateway looks for it and what it logs when it is missing. The gateway discovers and serves `module.js` and `module.css` strictly to authenticated owner sessions via M1 (`GET /api/v1/modules`) and ticketed M2 paths (`/api/v1/modules/a/<ticket>/module.{js,css}`). Neither file is served from the public web root.

## Routes

When an owner session loads the private module, empty hashes (`""` or `"#"`) redirect via `location.replace` to `#/insights` (Today), except after a failed start that the shell recovered from by itself (see below). No start without a hash changes the location saved for Overview (`penatia.overview.at`), with or without the module, and the brand link points to `#/insights`. Without the module, the app remains on Overview (`#/`) and makes zero requests to `/api/v1/insights/*` or M2 assets.

The shell has the module, has no module, or could not find out. The gateway answers its ordinary `404` to a login that is not the owner and while Insights is off. A `404` and a `401` (which also signs out) mean that there is no module for this login; an empty list (`{"modules": []}`), which the gateway never sends, is read the same way: the shell is the base app, asks once and says nothing. Everything else is a failure to load: a `200` with any other body that holds no valid module (HTML or an empty object of a proxy, a list with an invalid entry), an answer from another origin, a network error, no answer within 8 s (the gateway answers `503` for a database that hangs after at most 4 s), any other status, and a module file or style sheet that fails, is invalid or takes longer than 10 s. The shell then shows "This page could not be loaded" with **Retry** on any hash that is not one of its own, and "Part of this app could not be loaded." with **Retry** above its own pages, which include Overview on an empty hash. Neither names a private page. The message stays through every further failure. The shell also asks again by itself, after 15 s, 30 s and then every 60 s while the tab is visible, and at once when the tab is shown again or the network comes back; each attempt uses a new ticket. No reload is needed. When such an attempt succeeds, the page being read stays: on an empty hash that is Overview, and the navigation gains the new pages. Only a start without a hash, or **Retry** pressed on an empty hash, opens Today. When the Retry button that had the keyboard focus goes away, the focus moves to the main part of the page.

| Route | View | Query parameters & serialisation |
|---|---|---|
| `#/insights` | Today | — |
| `#/insights/activity` | Activity | `range` (`mtd` \| `7d` \| `30d` [default] \| `90d`; always written on serialize), `repo`, `day` (`YYYY-MM-DD`), `focus=events` |
| `#/insights/spending/work` | Spending · Work | `range` (`mtd` [default] \| `7d` \| `30d` \| `90d`; always written on serialize), `provider`, `fixed` (`1` [default, omitted] \| `0`) |
| `#/insights/spending/personal` | Spending · Personal | `month` (`YYYY-MM`; omitted when null), `category`, `all=1`, `focus=review` |
| `#/insights/wealth` | Wealth | `range` (`7d` \| `30d` \| `90d` \| `12m` [default]; always written), `ccy` (`SGD` [default] \| `USD`; always written), `scope` (`all` [default, omitted] \| `liquid`), `holding` |

- `#/insights/spending` redirects to the last visited Spending segment (`work` by default, restored synchronously from `sessionStorage` when available).
- Invalid or unknown Insights query values (including unrecognised dynamic `repo`, out-of-range `day`, or invalid `category`) are stripped and normalised via `history.replaceState` without leaving broken filters active.
- Rail links resume the last visited query string for each view (in memory only, per module generation).
- On narrow viewports (`<= 1160px`), the left rail collapses and a bottom tab bar provides switching between Today, Activity, Spending, Wealth, and a **Monitoring** drawer listing Overview (resuming the last validated `penatia.overview.at` scope), Locations, Updates (when enabled by the shell), and all devices with live status. Phone touch targets expand to at least `44×44px` at `<= 859px`, including both top-bar buttons and every control in a dialog (a checkbox is pressed through its label), and the top bar switches to a compact layout at `<= 680px`: a long source status takes two lines, and at `<= 400px` the brand name gives way while "Gateway offline" is spelled out. The shell's narrow `.switcher-row` is hidden **only** when `.ins-page` is mounted.
- Place links on Today's **Machines** card use final Locations hashes: `#/locations`, `#/locations/<site>`, `#/locations/<site>/<room>`, `#/locations/<site>/direct`, `#/locations/unassigned`, and `#/devices?at=<scope>`. Room and site-only rows render separate clickable links for the parent site and the leaf room/direct view; unresolved catalogue IDs or a failed catalogue render plain text with no broken links.

## States and data honesty

- **Unknown is never zero.** Every `null` numeric or monetary field renders as `—` (em-dash), never `0` or `$0.00`. Certified empty periods (`0.00`) render genuine zero with context.
- **Status pills always carry a shape and a word.** Periwinkle (`--accent`) marks interactive controls only; `ok`, `warn`, and `crit` tones always pair an icon/shape with explicit text.
- **Coverage & provisionality labels:**
  - *Partial / excludes*: names every missing, stale, errored, awaiting, or unconfigured source and date range excluded from a total ; ranges of one source are joined only where they touch and share a reason, so separate missing days stay separate.
  - *Provisional / recorded to date*: marks open, settling, or pending UTC days (e.g., OpenRouter pending day, Anthropic settling window) by source and date.
  - *Estimated*: labels AWS invoiced estimates and Work month-end projections (with an inline explainer dialog).
  - *Awaiting*: renders `"Waiting for the first run"` with `—` values (including expanded Fixed bills rows); manual holdings without entries render `"No balance entered yet"`.
  - *Incomplete / partial search*: warns on partial GitHub or CI runs, qualifies incomplete totals as `"at least N (incomplete)"`, and distinguishes `"No runs"` from `"No coverage"` strictly from `ci.state`.
  - *Stale / overdue*: shows last known date, next attempt time, and overdue banners (`reason: "no_balance"` displays `"no balance entered yet"`).
  - *Missing prices & FX*: shows `"No price"` (with last good price and `"Set price"` eligibility per Contract §3.3), `"No rate"` for `fx_missing`, and omits the indicative FX footer on Work when `fx` is `null`.
  - *Bank coverage*: "covered through" is the end of the verified days from day 1. "Gaps" lists every day outside the verified periods: before the first, between them and after the last. A past month is judged to its end and the current one to today; days still to come are not gaps. The last covered day follows when it is later than "covered through". `coverage.ranges` in the response are the verified days, not the gaps.
  - *Compared periods*: a past month is compared with the whole month before it and says so, whichever is longer; the current month names the days compared.
  - *Subscription suggestion*: the amount is given to the latest charge only. The response has no amounts for the two earlier charges, so the text gives only what contract §2.3 says: each of the three is within 10% of their median amount.
  - *Unknown devices*: a device that has not reported since the gateway started is "Unknown" in Machines, in the Monitoring drawer and in Source status, also beside a warning about its stored readings ("Unknown · Attention"), shows no reading, and is not counted as online. It is not an issue (contract §5.2), but "all current", "All sources and devices are current" and "Nothing needs you" are not shown while there is one.
  - *Unverified income*: labels Personal income `"Income recorded"` until the month's bank coverage is verified.
  - *Currency & filter integrity*: cached figures always keep the currency, scope, and range they were fetched for while another request is loading or failing; a failed switch keeps the previous figures with an inline retry banner.
- **Unified issue count:** the top-bar `Sources` pill (`Sources current` / `N to check` / `Sources unavailable` / `Refresh failed`; `N to check · refresh failed` when the rows are older than the last attempt), the Source status dialog, and Today's **Needs attention** card share one deduplicated issue list combining authoritative `/api/v1/insights/sources` issues with browser-side gateway, Locations catalogue, and device issues: offline, host warnings, and climate warnings including a stale reading (contract §5.2; a low battery or another out-of-range reading is shown on the device page only). `"Nothing needs you"` appears **only** when every input has loaded cleanly and zero issues exist; a failed part of Today is named there with Retry. When `/sources` is newer than Today, its severity and reason win.
- **One source status:** `/sources` and `/today` both report sources and issues. The one the server built last (`as_of`) decides for the pill, the dialog and Needs attention together, whichever arrived first. "Nothing needs you" also needs an empty `attention` list in `/today` itself; if only the newer source status is clear, the card says so and offers **Refresh Today**.
- **One review queue:** the rail badge, the dialog and Needs attention read the same review summary, from whichever of `/sources` and `/today` was built last. Its total, breakdown and first month replace Today's own review item; an empty queue removes that item; a queue that could not be read shows "Review queue unavailable" with Retry (both reports are read again) and "!" in the rail, never an older number. If both were built in the same moment and one could not read it, it is unavailable. The queue is not a source, so it is never in the `N to check` count.
- **Block errors & retries:** per-block `errors` on `/api/v1/insights/today` (including `review: "unavailable"`) isolate the error and `Retry` button to that surface while other blocks render normally; Activity day/repo panels and Wealth/Personal views offer local `Retry` controls on failure. A banner for retained data gives the time of the data itself (`as_of`), never the time it was received. Retry beside a source status message reads `/sources` again.
- **Outages:** a `503` or a network error never removes the pages. A page without data says that it is unavailable; a page with data keeps it, says "Refresh failed" with the time of that data, and both offer Retry. Only a `404` without a `code` means that Insights is switched off. An app opened during an outage is described under the module loader above.
- **Refreshes:** an open report and the detail under it are read again every five minutes, on tab resume and after a write. A refresh never moves focus or scroll; only a navigation to a day or to the review queue does. Choosing a day, category or "Show all" does not read the report again.
- **Writes & conflicts:** every ledger and wealth write freezes its opening row/account and `expected_version` through background refreshes, validates inputs, preserves user drafts and shows a field-level diff with explicit reconciliation on `409 conflict`, refreshes previews while keeping the notice on `409 preview_changed`, identifies the conflicting category or flow on `409 rule_exists` (offering save without rule), surfaces `422 invalid_transition` beside the flow selector, reuses `client_id` across retries of Add transaction, notes when CSV imports have `rejected_rows` (period not recorded), and lists found columns on `422 unknown_layout`. If the fresh rows needed after a conflict cannot be read, the draft stays, writing is blocked and the dialog offers Retry.
- **Month picker:** it always names the month of the report on screen. The server lists months with rows or a verified period plus the current one; a month opened by its address without either gets an option of its own while it is shown. Choosing a month whose report failed to load reads it again.
- **Allocation details:** the ring and its dialog remember the asset class, not its position. A refresh that reorders the classes keeps the opened one; if the class leaves the report, its details close with a message and do not reopen.
- **Saving:** a dialog cannot be closed (Escape, ×, backdrop) while its write is unanswered, so its result is always shown, and all its fields are locked until then, so nothing can be typed that the write does not contain; a failure unlocks them with the draft kept. Requests time out after 15 seconds. If the page is left meanwhile through the browser, nothing navigates, toasts or takes focus, and the report then open reads again.
- **CSV import:** a file name and its bytes are one value. Choosing a file clears the previous one at once, Preview stays off until the file is read, superseded or failed reads are ignored, and any changed input discards a pending or shown preview. Confirm sends exactly the bytes that were previewed.

## Keyboard map

| Surface | Keys | Action |
|---|---|---|
| Activity heatmap (`svg[tabindex="0"]`) | `ArrowLeft` / `ArrowRight` | Move ±7 days (1 week column) |
| Activity heatmap | `ArrowUp` / `ArrowDown` | Move ±1 day (within week / across columns) |
| Activity heatmap | `Home` / `End` | Jump to first / last day in grid |
| Activity heatmap | `Enter` / `Space` | Select focused day and load day events |
| Today Shipped week chart | `ArrowLeft` / `ArrowRight`, `Home` / `End`, `Enter` / `Space` | Step through the seven days; open the day in Activity |
| SVG charts (`DayLine`, `DayBars`, `Ring`) | `ArrowLeft` / `ArrowRight` (and `ArrowUp` / `ArrowDown` on `Ring`) | Step active data point / slice |
| SVG charts | `Home` / `End` | Jump to first / last point |
| SVG charts | `Enter` | Select / open detail (where applicable) |
| SVG charts | `Escape` | Clear active readout / tooltip |
| Every chart panel (including the Today tile trends, Shipped and Wealth Allocation) | **View as table** button | Toggle an accessible HTML data table for the series |
| Dialogs & Monitoring drawer | `Tab` / `Shift+Tab` | Focus stays trapped within the dialog |
| Dialogs & Monitoring drawer | `Escape` | Close dialog and restore focus to the triggering element, including a chart slice; ignored while saving |
| Spending, Work / Personal switch | `Enter` | Open the other page; focus stays on the switch |

After a saved category, duplicate decision, transaction or import, focus moves to the review list or the transactions once the dialog has closed. "Update a balance" starts in the amount field.

All transitions respect `prefers-reduced-motion: reduce`. A chart readout never enters the page flow: it floats over the chart for mouse and keyboard, and after a tap it is a panel fixed to the screen, on the half away from the chart, until a tap elsewhere or `Escape`.

## Privacy and access-loss boundary

- **Hide amounts** (top bar): masks every monetary amount, budget percentage, FX rate, chart axis/readout, transaction description/note, rule pattern, manual merchant details inside edit/categorise dialogs (with explicit replace controls), and `aria-label` / spoken text across all views (`••••`), and clears in-memory transaction search text immediately, both when it is switched on and off. While it is on, search text that looks like an amount is shown as dots, matches nothing, and says "Amounts cannot be searched while they are hidden."; amounts are not searchable, and a query with digits never looks into notes. Names such as 7-Eleven still work.
- **Session preferences & zero sensitive storage:** nothing sensitive (no amounts, notes, merchants, search text, or financial responses) is ever written to `localStorage`, `sessionStorage`, `history.state`, or `IndexedDB`. Only two non-sensitive UI preferences are kept in `sessionStorage` during an active session (`penatia.insights.hide` and `penatia.insights.spending.segment`) and both are deleted on sign-out, token change, or `gone`. Per-route in-memory UI state (such as Personal search text or expanded repo) is indexed only by an opaque `{ ins: "<id>" }` key owned by the active module instance in `history.state`; the map is wiped on sign-out, token change, `gone`, or Hide amounts.
- **Access loss & `gone`:** a `404` without an error `code` on any Insights endpoint, sign-out, or token replacement to a non-owner synchronously disposes the module (`dispose()`), cancels timers/polls, clears caches, session preferences, and owned view memory, removes the private `<link>` stylesheet, and returns the shell to Overview. Late responses or late module disposals from previous generations are discarded without disturbing an active newer session.

## Tests

- `node --test test/*.test.mjs` in `web/` (after `npm run build`). `PUBLIC_BUNDLE_SCAN_DIR=<dist>` also scans another public build, for example of the base commit.
- `node web/test/insights.cjs [screenshot directory]` with Playwright on `NODE_PATH`. `INSIGHTS_ONLY_SUITE=2,10` selects suites, `INSIGHTS_ONLY_CASE=<regular expression>` selects cases of suite 10, and `INSIGHTS_BUILD_ROOT=<folder with dist/ and dist-private/>` runs against another build, which shows that a regression case fails without its fix.
- `node web/test/fixtures/insights/generate.mjs` writes the fixtures. Where the gateway's own HTTP tests record the answer to the same request (`crates/penatia-app-http/tests/golden/insights`), it takes that answer; a unit test compares the two. Run it again after those answers change. It refuses a ledger state that contradicts the coverage rules of contract §§2.2-2.3 (`coverage-rules.cjs`): verified ranges and prefix, `dbs_csv` status and `covered_through`, and daily values that are `null` outside verified days unless the day has a manual row. The unit tests run the same rules on every recorded body and pin the dates of the import states by hand.

## What is not built

- Liabilities and net worth (Wealth covers assets only).
- Weekly digest.
- E-mail parsing (e.g., bank or invoice e-mail ingestion).
- Card PDF statement import (Personal ledger uses CSV statement import and manual entry).
- Direct bank OAuth / Open Banking connections.
- Multi-user accounts, shared workspaces, or role-based Insights sub-permissions (Insights is strictly owner-only).
- Client-side data export (CSV/JSON downloads) or offline client caching.
- Any runtime dependencies beyond the existing `web/package.json` packages, or any external network/font/CDN requests.

## Decisions taken

1. **React StrictMode discovery coalescing (`web/src/shell/index.ts`):** `web/src/main.tsx` wraps `<App />` in `<StrictMode>`. To ensure `GET /api/v1/modules` runs once per token rather than double-firing and racing in development/StrictMode while still cancelling immediately on token change or `onGone`, the shell loader binds snapshots to their token, synchronously returns pending on token change, defers effect-cleanup disposal by one microtask (`queueMicrotask`), and re-attaches synchronously on StrictMode's immediate re-mount.
2. **Exact integer minor-unit arithmetic (`web/src/insights/money.ts`):** All client-side sums, differences, and formatting parse decimal wire strings into `BigInt` minor units so IEEE-754 floating-point drift cannot occur; percentage and share strings from the server pass through untouched.
3. **Host-shim private build (`web/vite.insights.config.ts` & `web/src/insights/host/`):** Vite resolves `react`, `react/jsx-runtime`, and `react-dom` to thin shims that read from the single host symbol published by the public shell immediately before dynamic `import()`. This guarantees `web/dist-private/module.js` bundles zero copies of React and contains zero `import` statements.
4. **Explicit timezone handling (`web/src/insights/dates.ts`):** All date/time labels derive exclusively from `today.utc_offset_minutes` in the API envelope (or UTC for GitHub/Work UTC buckets), never from the browser's local timezone.
5. **Scoped `.switcher-row` hiding (`web/src/insights/insights.css`):** Uses `.workspace:has(.ins-page) .switcher-row { display: none; }` inside the private stylesheet so `.switcher-row` is untouched for non-owners, untouched when the private module fails to load, and immediately restored on Overview/Locations/Updates routes.
6. **Brand name hidden on narrow phones while the gateway is offline (`web/src/insights/insights.css`):** At 400 px and below, `.top:has(.ins-top-tools):has(.link-offline) .brand-name` hides the word "Penatia" beside the logo. This is intended: with "Gateway offline" spelled out, the top bar has no room for the word next to the 44 px source and Hide amounts controls. The logo stays, and the word stays readable to assistive technology, so the home link keeps its name. The rule applies on every route while the module's top-bar tools are mounted; it never reaches a browser without the module.

## Class names of the shell

The private stylesheet styles elements of the public shell and relies on these class names: `.workspace` and `.switcher-row` (decision 5), and `.top`, `.link-offline` and `.brand-name` (decision 6). If the shell renames one of them, the matching rule in `web/src/insights/insights.css` must follow; otherwise the rule silently stops applying.
