# Release notes

## 0.2.2: device status as a dot (penatia#24)

- The device lists in the sidebar and in the menu of narrow screens show status as a dot only: green for online, orange for a computer with a warning, red for a critical one, grey for offline or unknown. The device page has the words.
- Device names in the sidebar read normally again. The words beside the selected device had squeezed its name into a column one letter wide.
- No new migration. Insights stays off unless you enable it.

## 0.2.1

0.2.1 is the first release with the agent release signing key embedded (key id `394a536d8315b75d`).

## Locations and Insights (penatia#22)

New: [placement history and place readings](locations-api.md), the new [Locations pages](locations-ui.md), and, off by default, [Insights](insights.md) with its [pages](insights-ui.md) and its [collector](insights-collector.md).

### Before you update

- The gateway applies `0007_insights.sql` and `0008_placement_history.sql` at its first start. Both only go forward, also when Insights stays off: `0007` then creates the Insights schemas and three database roles that cannot log in.
- `0008` builds an index over all stored telemetry at that first start and then drops the one it replaces. The gateway answers only when it is done, and the disk needs room for both indexes meanwhile. For 3 million rows it took 2.2 s and the new index has 142 MB.
- **A database that already has an earlier build of `0007` must be created again.** The file was changed in place while it was reviewed, and the gateway does not apply a migration of the same name twice. This concerns only databases that ran a development build of these branches. A database of a released version is updated normally.
- Placement history begins with the record of migration `0005`. What happened before it is shown as unknown.
- Insights needs the directory `web-private` beside the web root. The container image has it. An installation by hand must copy `web/dist-private` too ([where](insights.md#the-private-web-module)).

### Known limits

- A categorisation rule that matches about 45,000 rows or more exceeds the time of a request: the gateway answers `503` and stores nothing.
- An import of a file with very many short lines can be refused with `503` while the machine is busy. Nothing is stored; repeat it or split the file between two days.
- With a very large queue of prepared evidence, for example after loading a ledger with SQL, the page Personal can answer `503` until the queue is shorter. The guide has [a function that empties it](insights.md#loading-or-restoring-large-amounts-of-ledger-data).
- Days are supported from 1900-01-01 to 9999-12-31.

[All limits of the Insights backend](insights.md#known-limits)
