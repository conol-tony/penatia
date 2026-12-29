# Locations Web UI (`web/src/places/`)

The Locations web interface turns Penatia's Locations catalogue into a place-centred monitoring experience: a fleet map of sites and rooms, dedicated pages for sites, rooms, site-only devices, and unassigned devices, a searchable directory, a **Compare devices at a moment** inspector powered by Contract C point mode, single and bulk moves with Undo, in-place administration, a location-scoped Overview, and a device-page placement strip.

---

## Routes and query keys

| Hash | View |
|---|---|
| `#/devices` (canonical) and `#/` | Overview (grouped by location when sites exist) |
| `#/devices?at=<place>` | Overview scoped to `<place>` (`<site_id>`, `<site_id>/<room_id>`, `<site_id>/direct`, or `unassigned`) |
| `#/devices/<id>` | Device page with placement strip, neighbours, measurements summary, and Move (`hours=1` and default `24` persist in hash; `15m` and `6h` stay in local storage) |
| `#/locations` | Locations map: coverage summary, site sections, room tiles, empty rooms, Unassigned, Find |
| `#/locations/<site_id>` | Site page (inclusive of all child rooms and site-only devices) |
| `#/locations/<site_id>/<room_id>` | Room page |
| `#/locations/<site_id>/direct` | Site-only devices (assigned to a site with no room) |
| `#/locations/unassigned` | Devices with no site |
| `#/locations?manage=1` | Global catalogue management (global admin only) |
| `#/locations?audit=1` | Paginated location audit log (global admin only) |
| Any other hash | Overview (or "Place unavailable" for malformed `#/locations/<invalid>` paths) |

### Query keys and URL normalisation

Every query key is validated client-side; invalid, unknown, or stale values are stripped from the URL with `history.replaceState` and never sent to the API.

- `hours=1` (default `24`, omitted): read, validated, and written on the map (`#/locations`), place pages (`#/locations/<place>`), and device pages (`#/devices/<id>`).
- `metric=CPU|RAM|Disk` (default `CPU`, omitted on map/place; explicit `metric=CPU` carried on default 24h links from Locations to a device page so the device page opens in `24h` without changing bare `#/devices/<id>` defaults).
- `climate=humidity` (default `temperature`, omitted): read, validated, and written on the map, place pages, and device pages.
- Links between place pages and device pages carry `hours`, `metric`, and `climate` in both directions. A direct link such as `#/devices/4?hours=1&metric=RAM` opens the device page in that view and survives reload; switching to `15m` or `6h` removes the place query from the hash, so the chosen range survives reload.
- `host=<device_id>`: accepted **only** on a place page where that host is currently placed; dropped on every other hash (including unknown/fallback hashes) and dropped if the host leaves the place.
- `at=<place>`: written in readable form (`#/devices?at=1/2`), accepting both `1/2` and `1%2F2` on read, validated against `^(\d+(/(\d+|direct))?|unassigned)$` and against the loaded catalogue. Valid scopes are persisted in `sessionStorage` under `penatia.overview.at` (cleared when "All locations" is chosen) so Overview links in the rail, mobile switcher, and device pages resume the last scope.
- The rail Locations link remembers the last Locations `hours`/`metric`/`climate` view during the session.
- Legacy base keys `penatia.locations.filter` and `penatia.locations.grouped` are removed once at startup (`sessionStorage.removeItem`), leaving all other storage keys untouched.

---

## States

- **Normal:** live devices ranked by current readings on the roster, aligned bucket averages on charts, and point-mode readings in the moment inspector.
- **Offline device:** labelled `Offline` with its last report time everywhere; excluded from current extremes and fresh moment counts; historical readings while online remain visible, and older point-mode readings display `last reading <time>, <age> before`.
- **Connected, telemetry unavailable (`No data`):** labelled `No data` with `"connected, telemetry unavailable"`; no values are invented.
- **Stale climate:** labelled `Stale · <time>`; neutral numerals remain neutral (no invented climate thresholds); an empty 1h climate window opens its table of bucket times automatically. The time is always the stale measurement's own. The climate heading keeps the sensor count, names and links and puts the badge beside the sensor it belongs to.
- **Climate measurement not reported:** a declared temperature or humidity without a value is labelled `"Temperature not reported"`, `"Humidity not reported"` or `"Temperature and humidity not reported"`, without any time; the other measurement stays current. A measurement the device does not declare is not mentioned.
- **Empty room:** compact dashed tile on the map with `"Add devices"` (admin) and empty-room page with `"Move devices here"` (admin); retains historical charts if former occupants had readings during the window.
- **Former occupants:** every device the placement history lists is noted once: beside the host or climate chart it belongs to, or in its own panel when that chart does not exist. `"Earlier readings remain here."` is added only when the loaded telemetry contains readings of that device in this place.
- **Unassigned:** dedicated panel on the map and `#/locations/unassigned` page with single-line `"Set location"` action.
- **Read-only (`can_manage: false`):** no write buttons, no Manage/Audit views, no `"Changes here"` panel, and a 6-column roster table (no Actions header or track).
- **Reader-hidden / unknown history:** spans outside a reader's projection or before `known_since` render `"Not known"` on the device page, in empty chart buckets, and in the moment inspector (`inside: null`, counted separately as `"N not known"` and excluded from all denominators and rankings).
- **Catalogue unavailable (`503`):** Locations views show `"Placements could not be loaded"` with Retry and a link to All devices; device pages remain functional and display `"Location unknown"`.
- **Empty catalogue:** shows `"No sites yet"` with `"New site"` for global admins.
- **Unknown, deleted or no longer visible place:** shows `"Place unavailable"`, `"This place no longer exists or is no longer visible to you."` and a link back to `"All locations"`. An open page switches to this state (and back) with the catalogue refresh. If the focused control disappeared with the place, focus moves to the heading.
- **Readings loading or failed:** the panel says `"Loading … readings…"` or `"Readings could not be loaded."` with Retry. When the devices in the place give it neither a host nor a climate chart, a "Reading history" panel states this instead, with the window switch, and the footer says `"Checked <time>"` only after both the readings and the placement history were answered. Arrival and departure notes appear only once the readings are loaded, and are measured against the window of the placement answer.
- **Device without chosen metric:** excluded from rankings, lowers the numerator while staying in the inside denominator (`"0 of 1 devices here report CPU"`), and reads `"Not measured by this device"` in the moment inspector.
- **Mixed units:** readings are grouped by unit string; only the largest distinct-device group (tie-breaking by lowest device ID) participates in rankings and peaks; other units display their own value and unit with `"different unit, not compared"`.
- **Multiple climate endpoints:** each endpoint is rendered and listed separately in the roster, climate history, and moment inspector.

---

## Keyboard map

| Surface | Keys | Behaviour |
|---|---|---|
| **Find dialog** | Typing | Filters places and devices live; announces match count |
| | `Enter` | Opens exact device name match, then device prefix match (unless exact place name matches), then first place, then first device |
| | `Escape` | Closes dialog in **one** keypress even when the search input has text (unless IME composition is active) and restores focus to the Find button |
| **Bucket charts** | `ArrowLeft` / `ArrowRight` | Steps between buckets and announces bucket average/maximum or empty reason |
| | `Home` / `End` | Jumps to first or last bucket |
| | `Enter` / `Space` | Opens the Moment Inspector at that bucket's end (or `now` for the last partial bucket) |
| | `Escape` | Dismisses the bucket tooltip |
| **Moment Inspector** | `ArrowLeft` / `ArrowRight` | Steps slider earlier/later through the 25 (24h) or 13 (1h) moments |
| | `Home` / `End` | Jumps to oldest or latest moment |
| | `Escape` | Closes dialog and returns focus to the invoking control |
| **Manage dialog** | `Escape` in Rename / Add room / Delete | Steps **back** to the Manage menu and restores focus to the chosen action button |
| | `Escape` in Manage menu | Closes dialog and returns focus to Manage |
| **All dialogs** | `Tab` / `Shift+Tab` | Wraps focus within the active modal |

---

## The moment rule and bucket labels

### Compare devices at a moment (C2 point mode)

- **Rule stated on screen:** `"Each device's last reading at or before this moment."`
- **Moments:** `hours=24` produces 25 instants (`now - k * 1h`, `k = 24..0`); `hours=1` produces 13 instants (`now - k * 5min`, `k = 12..0`). All instants are sent in **one** C2 point-mode request in strictly ascending order (`oldest` first, `now` last) with `max_age_ms=900000`. Returned moments are matched to slider positions strictly by timestamp `at`, never by array position.
- **Off-grid peaks and bucket ends:** opening a peak selects its exact `peak_at` timestamp and issues a single-instant C2 point request for `at=<peak_at>`. The slider scale then reads `"Between steps"`. Retry repeats the same instants; only Refresh moves the window to the current time.
- **What the rows belong to:** readings, coverage and ranking are shown only for the place, catalogue revision, visible devices and instants they were requested for. After a move they disappear until the new answer arrives; if it fails, the dialog shows the error and Retry at the same instant. The slider positions and an opened peak are separate requests; a failure is shown only in the view it belongs to.
- **Reading presentation:**
  - Fresh (`reason: "ok"`, `fresh: true`): value, real sample time, and age (`"6% · 09:12, 0 min before"`, `"24% · 09:10, 2 min before"`).
  - Stale (`reason: "ok"`, `fresh: false`): value with `"last reading <time>, <age> before"`, excluded from rankings and fresh numerators.
  - Four non-reading rows: `"Not here then"` (`outside`), `"No reading"` (`missing`), `"Not measured by this device"` (`unsupported`), `"Not known"` (`unknown`, `inside: null`).
- **Coverage line:** denominator = distinct devices with `inside: true` (including `unsupported`, `missing`, and stale); numerator = distinct inside devices with `reason: "ok"` and `fresh: true`. Devices with `inside: null` are in neither and are reported separately (`"N not known"`).

### Trend charts and bucket labels (C2 bucket mode)

- **Aligned windows:** `hours=24` uses 24 one-hour buckets ending at `ceil(now / 3600000) * 3600000`; `hours=1` uses 12 five-minute buckets ending at `ceil(now / 300000) * 300000`. When `now` is before the window end, the last bucket is partial (`"until <now>"`).
- **Honest labels:** every plotted bucket value is explicitly labelled `"Average during <start>–<end> · <n> readings"` and `"Maximum during <start>–<end> at <peak_at>"`. Bucket averages appear only in addition to the moment comparison and never replace it.
- **Clipped buckets:** a bucket shortened by a visit arrival/departure or `now` is labelled with the **visit's** real boundary (e.g. `"from 20:14"` when the sensor arrived at 20:14 and first reported at 20:17), never the first sample's timestamp.
- **Empty buckets:** classified in strict priority order: `"No reading"` (visit overlaps bucket), `"Not known"` (no visit overlaps, `unknown[]` overlaps), `"Outside placement"` (proven elsewhere).
- **Peaks:** largest bucket `max` across all eligible series; equal maxima pick the latest (`peak_at`). Disk is requested as the ratio `x.host.disk-used:x.host.disk-total` so pairs are divided before aggregation.

---

## Decisions taken

1. **Freshness threshold (`max_age_ms = 900_000`):** both the moment comparison (C2 point mode) and current climate sensor freshness use 15 minutes (900 000 ms), matching the gateway's Contract §4.2 default. A host reading counts as current ("now" values, extremes, coverage) only for 90 seconds, the CPU sample lifetime already used by `host.ts`. Temperature and humidity are judged separately, so a stale one never hides behind a fresh one. Host health verdicts continue to use the existing `host.ts` / `hostHealth.ts` rules.
2. **Every move uses C4 `place_many`:** single moves (from the map, roster, catalogue management, or device page), bulk inbound/outbound moves, and Undo all call `POST /api/v1/locations` with `op: "place_many"`. A single move is a 1-entry `place_many`, guaranteeing a `moved[]` array for Undo. Selections over 64 devices are refused with a message and never split into multiple requests.
3. **`host=` URL validation vs former-occupant traces:** per Contract §5.1, `host=<device_id>` is written to the URL only when the selected host is currently placed in the place; selecting a former occupant (`· previous`) updates in-session tab state (kept per place while the tab is signed in) without writing a stale `host=` parameter, and any stale `host=` in an incoming URL is stripped with `history.replaceState`.
4. **Device page range + place query continuity:** direct device links with `?hours=1` open in the 1-hour range (`1h`); links from Locations carrying `metric=CPU|RAM|Disk` or `climate=humidity` without `hours=1` open in `24h` and stay synchronized on hash changes and reloads; switching to `15m` or `6h` removes the place query; bare `#/devices/<id>` links keep the base app's `initialRange` default (`1h` / `localStorage`) so existing device workflows and suites stay unchanged.
5. **Shell provider placement:** `<LocationProvider>` wraps the shell directly inside `<div className="app">` (S6 point 8) so the rail place tree, mobile switcher, and external shell consumers can all read `useLocations()` from one shared catalogue poll.

---

## Backlog

Items noted as lower-priority follow-ups and deliberately deferred out of penatia#18:

- **Phone reach:** navigating to Locations from a non-Monitoring screen on narrow viewports takes two taps via the phone navigation bar/drawer (desktop is one click).
- **Climate thresholds:** normal temperature and humidity values are intentionally neutral until product-defined comfort/alarm ranges exist.
- **Inherited base items:** 36 px control height at 1024 px where the bottom tab bar may appear; combined 0–100 axis on the legacy Daikin device-page chart; silent fallback of unknown `#/devices/<missing>` hashes.
- **Per-device historical placement timeline view** beyond the current placement strip and C1 visit notes on place pages.

---

## For integration

Notes for **penatia#22**:

- **S6 anchors (`web/src/App.tsx`):** all nine S6 anchor points are preserved verbatim inside `Dashboard` (`token`, `hash`, `devices`, `healthOf`, `failed`, `now`, `onUnauthorized`, `canShowUpdates`; single `document.title` effect; `<a className="brand" href="#/">`; `<div className="top-right">`; `<nav className="rail" ...>`; exactly two Overview links — one in `.rail` and one in `.switcher-row` — each with a single `aria-current={!id && !locationsPage && !isUpdatesRoute ? "page" : undefined}` condition; `<LocationProvider>` already positioned as the sole child of `<div className="app">`; `<main>` conditional chain starting with `isUpdatesRoute`; single trailing `<Provisioning>` block). First hash segments remain strictly within `{devices, locations, updates}`.
- **S7 (`web/src/api.ts`):** `export async function request<T>` is exported identically to #20's one-word change.
- **Contract §5.3 compatibility:** `useLocations()` preserves `catalog`, `error`, `index` (read-only consumers unaffected); `locations.ts` preserves `locationIndex`, `groupDevices`, `roomLabel`, `Catalog`, `Site`, `Room`, `Placement`.
- **Standalone base GET fixtures for structure replay:** `web/test/fixtures/places/manifest.json` (generated by `web/test/fixtures/places/generate.cjs` using `manifest.cjs`) contains standalone `base` GET entries for both `admin` and `reader` roles across C1, C2 bucket mode, C2 point mode, C3, and C5 (admin only), ready for #22's replay against `live.sql`. Every query has its concrete defaults written out at T (`requestQuery` in `manifest.cjs`, used for recording and lookup). Scripted operations have one number each: `move-nas/001–004` is move, C1, Undo, C1; the page reads of those states are the scripts `move-nas-before`, `move-nas-moved` and `move-nas-undone`; `conflict` and `manage-flow` are complete scripts of their own.
- **Untouched frozen files & clean public bundle:** `web/src/styles.css`, `web/package.json`, `web/package-lock.json`, and `.gitignore` are byte-identical to base, and the shipped public bundle contains only Locations and base monitoring code.
- **Suggested README text:**
  > **Locations:** Browse your fleet by site and room at `#/locations`, inspect room-scoped trends and peaks, compare all devices in a place at any moment using their real last readings and ages, move single or multiple devices with Undo, and scope Overview to any place (`#/devices?at=<place>`).
