#!/usr/bin/env python3
"""Generate deterministic SQL fixtures for penatia#21 (§8.8).

Produces:
- base.sql (pinned at T = 2026-12-28T01:12:00Z)
- live.sql (relative seed capturing B = date_trunc('milliseconds', now()), returning b_ms)
- overlay_offline_nas.sql
- overlay_reader_hidden.sql
- overlay_same_name.sql
- pre0008_no_audit.sql
- pre0008_mismatch_open_vs_studio.sql
- pre0008_mismatch_open_vs_unassigned.sql
- pre0008_mismatch_closed_then_unexplained.sql
- pre0008_mismatch_decreasing_times.sql
"""

from datetime import datetime, timedelta, timezone
from pathlib import Path
import json

OUT_DIR = Path(__file__).resolve().parent

T = datetime(2026, 12, 28, 1, 12, 0, tzinfo=timezone.utc)
CREATED_AT = datetime(2026, 12, 20, 2, 0, 0, tzinfo=timezone.utc)
KNOWN_SINCE = datetime(2026, 12, 26, 3, 0, 0, tzinfo=timezone.utc)


def iso_z(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def offset_ms(dt: datetime) -> int:
    return int((dt - T).total_seconds() * 1000)


def ts_expr(dt: datetime, relative: bool) -> str:
    if not relative:
        return f"timestamptz '{iso_z(dt)}'"
    delta = offset_ms(dt)
    return f"(v_b + ({delta}::bigint * interval '1 millisecond'))"


DEVICES = [
    # (id, plugin, key, name, kind, site_id, room_id, cpu0, mem0, disk0)
    (1, "host", "tony-minipc", "tony-minipc", "host", 1, 1, 12, 42, 36),
    (2, "host", "zspace-t2", "zspace-t2", "host", 1, 2, 24, 61, 49),
    (3, "host", "macbook-pro", "MacBook Pro", "host", None, None, 17, 63, 90),
    (4, "host", "mac-mini", "Mac mini", "host", 1, 2, 8, 51, 54),
    (5, "host", "nas", "NAS", "host", 1, 2, 6, 38, 67),
    (6, "host", "tony-win-minipc", "TONY-WIN-MINIPC", "host", 1, 1, 14, 37, 43),
    (7, "daikin-remote", "daikin-remote", "Daikin remote", "climate", 1, 3, None, None, None),
]

ROOMS = [
    (1, 1, "Study"),
    (2, 1, "Studio"),
    (3, 1, "Living room"),
    (4, 1, "Bedroom"),
]

# Local SGT = UTC+8 -> subtract 8 hours for UTC.
def sgt(day: int, hour: int, minute: int) -> datetime:
    return datetime(2026, 12, day, hour, minute, 0, tzinfo=timezone.utc) - timedelta(hours=8)


SITE_SNAP = {"site": {"id": 1, "name": "Home"}, "room": None}
UNASSIGNED_SNAP = {"site": None, "room": None}


def room_snap(room_id: int, room_name: str) -> dict:
    return {
        "site": {"id": 1, "name": "Home"},
        "room": {"id": room_id, "name": room_name},
    }


AUDIT_ROWS = [
    # (seq, dt, principal, outcome, op, rev, kind, target_id, before, after, reason)
    (1, sgt(26, 11, 5), "user:1", "changed", "create_site", 1, "site", 1, None, SITE_SNAP, None),
    (2, sgt(26, 11, 6), "user:1", "changed", "create_room", 2, "room", 1, None, room_snap(1, "Study"), None),
    (3, sgt(26, 11, 7), "user:1", "changed", "create_room", 3, "room", 2, None, room_snap(2, "Studio"), None),
    (4, sgt(26, 11, 8), "user:1", "changed", "create_room", 4, "room", 3, None, room_snap(3, "Living room"), None),
    (5, sgt(26, 11, 9), "user:1", "changed", "create_room", 5, "room", 4, None, room_snap(4, "Bedroom"), None),
    (6, sgt(26, 11, 30), "user:1", "changed", "place", 6, "device", 1, UNASSIGNED_SNAP, room_snap(1, "Study"), None),
    (7, sgt(26, 11, 31), "user:1", "changed", "place", 7, "device", 2, UNASSIGNED_SNAP, room_snap(2, "Studio"), None),
    (8, sgt(26, 11, 33), "user:1", "changed", "place", 8, "device", 4, UNASSIGNED_SNAP, room_snap(1, "Study"), None),
    (9, sgt(26, 11, 34), "user:1", "changed", "place", 9, "device", 5, UNASSIGNED_SNAP, room_snap(2, "Studio"), None),
    (10, sgt(26, 11, 35), "user:1", "changed", "place", 10, "device", 6, UNASSIGNED_SNAP, room_snap(1, "Study"), None),
    (11, sgt(26, 18, 0), "user:1", "changed", "place", 11, "device", 4, room_snap(1, "Study"), room_snap(2, "Studio"), None),
    (12, sgt(27, 19, 52), "user:2", "denied", "change_locations", None, None, None, None, None, "forbidden"),
    (13, sgt(27, 20, 14), "user:1", "changed", "place", 12, "device", 7, UNASSIGNED_SNAP, room_snap(3, "Living room"), None),
]

PLACEMENTS = [
    # (id, device_id, site_id, room_id, from_dt, to_dt, from_rev, to_rev, provenance)
    (1, 1, 1, 1, sgt(26, 11, 30), None, 6, None, "audit"),
    (2, 2, 1, 2, sgt(26, 11, 31), None, 7, None, "audit"),
    (3, 4, 1, 1, sgt(26, 11, 33), sgt(26, 18, 0), 8, 11, "audit"),
    (4, 4, 1, 2, sgt(26, 18, 0), None, 11, None, "audit"),
    (5, 5, 1, 2, sgt(26, 11, 34), None, 9, None, "audit"),
    (6, 6, 1, 1, sgt(26, 11, 35), None, 10, None, "audit"),
    (7, 7, 1, 3, sgt(27, 20, 14), None, 12, None, "audit"),
]


def sql_opt_int(val):
    return "NULL" if val is None else str(val)


def sql_opt_text(val):
    if val is None:
        return "NULL"
    return "'" + val.replace("'", "''") + "'"


def sql_opt_jsonb(val):
    if val is None:
        return "NULL"
    raw = json.dumps(val, separators=(",", ":")).replace("'", "''")
    return f"'{raw}'::jsonb"


def build_telemetry_rows(relative: bool) -> list[str]:
    wave = [0, 2, 3, 1, -2, -3, -1]
    mem_wave = [0, 1, 0, -1]
    temp_wave = [0.0, 0.1, 0.2, 0.1, 0.0, -0.1, -0.2, -0.1]
    hum_wave = [0, 1, 0, -1]
    rows = []
    for j in range(289):
        m = j * 5
        dt = T - timedelta(minutes=m)
        t_sql = ts_expr(dt, relative)
        for dev_id, _, _, _, kind, _, _, cpu0, mem0, disk0 in DEVICES:
            if kind == "host":
                cpu = float(cpu0 + wave[(j * (1 + (dev_id % 3))) % 7])
                if dev_id == 5 and m == 1020:
                    cpu = 34.1
                elif dev_id == 2 and m == 540:
                    cpu = 35.6
                mem = float(mem0 + mem_wave[j % 4])
                disk_used = float(disk0 * 10_000_000_000)
                disk_total = 1_000_000_000_000.0
                rows.append(f"({t_sql}, {dev_id}, {dev_id * 10 + 1}, {cpu:.1f})")
                rows.append(f"({t_sql}, {dev_id}, {dev_id * 10 + 2}, {mem:.1f})")
                rows.append(f"({t_sql}, {dev_id}, {dev_id * 10 + 3}, {disk_used:.1f})")
                rows.append(f"({t_sql}, {dev_id}, {dev_id * 10 + 4}, {disk_total:.1f})")
            else:
                temp = round(24.6 + temp_wave[j % 8], 1)
                hum = float(56 + hum_wave[j % 4])
                rows.append(f"({t_sql}, {dev_id}, 71, {temp:.1f})")
                rows.append(f"({t_sql}, {dev_id}, 72, {hum:.1f})")
    return rows


def generate_seed(relative: bool) -> str:
    lines = []
    if relative:
        lines.append("-- Penatia §8.8 relative seed for live gateway tests (#21 and #22).")
        lines.append("-- Generated by generate.py. Apply as database owner on a fresh migrated database.")
        lines.append("BEGIN;")
        lines.append("DO $$")
        lines.append("DECLARE")
        lines.append("    v_b timestamptz := date_trunc('milliseconds', now());")
        lines.append("BEGIN")
        lines.append("    PERFORM set_config('penatia.live_b', to_char(v_b AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'), false);")
        lines.append("")
        lines.append("    -- Ensure telemetry day partitions cover the shifted range.")
        lines.append("    SET LOCAL ROLE penatia_telemetry;")
        lines.append("    PERFORM telemetry.ensure_partition(((v_b AT TIME ZONE 'UTC')::date + d)) FROM generate_series(-2, 2) AS d;")
        lines.append("    RESET ROLE;")
        lines.append("")
        lines.append("    SET LOCAL ROLE penatia_app;")
        indent = "    "
    else:
        lines.append("-- Penatia §8.8 base fixture pinned at T = 2026-12-28T01:12:00Z.")
        lines.append("-- Generated by generate.py. Apply as database owner on a freshly migrated database.")
        lines.append("BEGIN;")
        lines.append("SET LOCAL ROLE penatia_telemetry;")
        lines.append("SELECT telemetry.ensure_partition(DATE '2026-12-26');")
        lines.append("SELECT telemetry.ensure_partition(DATE '2026-12-27');")
        lines.append("SELECT telemetry.ensure_partition(DATE '2026-12-28');")
        lines.append("RESET ROLE;")
        lines.append("")
        lines.append("SET LOCAL ROLE penatia_app;")
        indent = ""

    # Plugins
    lines.append(f"{indent}INSERT INTO app.plugins (id, version, sha256, manifest, state) VALUES")
    lines.append(f"{indent}    ('host', '0.1.0', repeat('a', 64), '{{}}'::jsonb, 'running'),")
    lines.append(f"{indent}    ('daikin-remote', '0.1.0', repeat('b', 64), '{{}}'::jsonb, 'running')")
    lines.append(f"{indent}ON CONFLICT (id) DO NOTHING;")

    # Sites
    lines.append(f"{indent}INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');")

    # Rooms
    room_vals = ", ".join(f"({rid}, {sid}, '{name}')" for rid, sid, name in ROOMS)
    lines.append(f"{indent}INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES {room_vals};")

    # Devices
    dev_vals = []
    c_ts = ts_expr(CREATED_AT, relative)
    for dev_id, plugin, key, name, _, sid, rid, _, _, _ in DEVICES:
        dev_vals.append(
            f"({dev_id}, '{plugin}', '{key}', '{name}', 'ready', {c_ts}, {sql_opt_int(sid)}, {sql_opt_int(rid)})"
        )
    lines.append(
        f"{indent}INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)"
    )
    lines.append(f"{indent}OVERRIDING SYSTEM VALUE VALUES")
    lines.append(f"{indent}    " + f",\n{indent}    ".join(dev_vals) + ";")

    # Endpoints
    ep_vals = ", ".join(
        f"({dev_id}, 1, '{'Host' if kind == 'host' else 'Climate'}')"
        for dev_id, _, _, _, kind, _, _, _, _, _ in DEVICES
    )
    lines.append(f"{indent}INSERT INTO app.endpoints (device_id, number, label) VALUES {ep_vals};")

    # Capabilities
    cap_vals = []
    for dev_id, _, _, _, kind, _, _, _, _, _ in DEVICES:
        if kind == "host":
            cap_vals.append(
                f"({dev_id * 10 + 1}, {dev_id}, 1, NULL, NULL, 'x.host.cpu-percent', 'float', true, false, true, false, '%', 0, 100, 'reported')"
            )
            cap_vals.append(
                f"({dev_id * 10 + 2}, {dev_id}, 1, NULL, NULL, 'x.host.memory-percent', 'float', true, false, true, false, '%', 0, 100, 'reported')"
            )
            cap_vals.append(
                f"({dev_id * 10 + 3}, {dev_id}, 1, NULL, NULL, 'x.host.disk-used', 'int', true, false, true, false, 'B', 0, NULL, 'reported')"
            )
            cap_vals.append(
                f"({dev_id * 10 + 4}, {dev_id}, 1, NULL, NULL, 'x.host.disk-total', 'int', true, false, true, false, 'B', 0, NULL, 'reported')"
            )
        else:
            cap_vals.append(
                f"(71, 7, 1, 1026, 0, NULL, 'float', true, false, true, false, '°C', NULL, NULL, 'reported')"
            )
            cap_vals.append(
                f"(72, 7, 1, 1029, 0, NULL, 'float', true, false, true, false, '%', 0, 100, 'reported')"
            )
    lines.append(
        f"{indent}INSERT INTO app.capabilities (id, device_id, endpoint, cluster, attribute, extension, value_type, readable, writable, reportable, nullable, unit, min_value, max_value, fidelity)"
    )
    lines.append(f"{indent}OVERRIDING SYSTEM VALUE VALUES")
    lines.append(f"{indent}    " + f",\n{indent}    ".join(cap_vals) + ";")

    # Revision
    lines.append(f"{indent}UPDATE app.location_revision SET revision = 12 WHERE singleton = 1;")

    # placement_history_start singleton
    ks_ts = ts_expr(KNOWN_SINCE, relative)
    lines.append(
        f"{indent}UPDATE app.placement_history_start SET known_since = {ks_ts}, cutover_at = {ks_ts}, known_since_source = 'migration_record' WHERE id = true;"
    )

    # Audit rows
    audit_vals = []
    for seq, dt, princ, outcome, op, rev, kind, tid, before, after, reason in AUDIT_ROWS:
        audit_vals.append(
            f"({seq}, {ts_expr(dt, relative)}, '{princ}', '{outcome}', '{op}', {sql_opt_int(rev)}, "
            f"{sql_opt_text(kind)}, {sql_opt_int(tid)}, {sql_opt_jsonb(before)}, {sql_opt_jsonb(after)}, {sql_opt_text(reason)})"
        )
    lines.append(
        f"{indent}INSERT INTO app.location_audit (seq, at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason)"
    )
    lines.append(f"{indent}OVERRIDING SYSTEM VALUE VALUES")
    lines.append(f"{indent}    " + f",\n{indent}    ".join(audit_vals) + ";")

    # Placement intervals
    pl_vals = []
    for pid, dev_id, sid, rid, fdt, tdt, frev, trev, prov in PLACEMENTS:
        t_sql = "NULL" if tdt is None else ts_expr(tdt, relative)
        pl_vals.append(
            f"({pid}, {dev_id}, {sid}, {sql_opt_int(rid)}, {ts_expr(fdt, relative)}, {t_sql}, {sql_opt_int(frev)}, {sql_opt_int(trev)}, '{prov}')"
        )
    lines.append(
        f"{indent}INSERT INTO app.device_placements (id, device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)"
    )
    lines.append(f"{indent}OVERRIDING SYSTEM VALUE VALUES")
    lines.append(f"{indent}    " + f",\n{indent}    ".join(pl_vals) + ";")

    # Advance identity sequences past seeds (1000)
    for tbl, col in [
        ("app.devices", "id"),
        ("app.capabilities", "id"),
        ("app.sites", "id"),
        ("app.rooms", "id"),
        ("app.location_audit", "seq"),
        ("app.device_placements", "id"),
    ]:
        if relative:
            lines.append(f"{indent}PERFORM setval(pg_get_serial_sequence('{tbl}', '{col}'), 1000);")
        else:
            lines.append(f"{indent}SELECT setval(pg_get_serial_sequence('{tbl}', '{col}'), 1000);")

    # Telemetry rows
    lines.append(f"{indent}RESET ROLE;")
    lines.append(f"{indent}SET LOCAL ROLE penatia_telemetry;")
    t_rows = build_telemetry_rows(relative)
    chunk_size = 500
    for i in range(0, len(t_rows), chunk_size):
        chunk = t_rows[i : i + chunk_size]
        lines.append(f"{indent}INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value) VALUES")
        lines.append(f"{indent}    " + f",\n{indent}    ".join(chunk) + ";")
    lines.append(f"{indent}RESET ROLE;")

    if relative:
        lines.append("END")
        lines.append("$$;")
        lines.append("COMMIT;")
        lines.append("SELECT (extract(epoch FROM current_setting('penatia.live_b')::timestamptz) * 1000)::bigint AS b_ms;")
    else:
        lines.append("COMMIT;")

    return "\n".join(lines) + "\n"


def generate_overlay_offline_nas() -> str:
    cutoff = iso_z(T - timedelta(minutes=150))
    return f"""-- Overlay: offline-nas (§8.8)
BEGIN;
SET LOCAL ROLE penatia_app;
UPDATE app.devices SET lifecycle = 'unavailable' WHERE id = 5;
RESET ROLE;
SET LOCAL ROLE penatia_telemetry;
DELETE FROM telemetry.telemetry WHERE device_id = 5 AND ts > timestamptz '{cutoff}';
RESET ROLE;
COMMIT;
"""


def generate_overlay_reader_hidden() -> str:
    move_at = iso_z(sgt(27, 21, 0))
    return f"""-- Overlay: reader-hidden (§8.8)
-- Move devices 1 and 6 from Study to Studio at 27 Dec 21:00 SGT (revisions 13, 14).
BEGIN;
SET LOCAL ROLE penatia_app;
UPDATE app.devices SET site_id = 1, room_id = 2 WHERE id IN (1, 6);
UPDATE app.device_placements
SET to_at = timestamptz '{move_at}', to_revision = 13
WHERE device_id = 1 AND to_at IS NULL;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (1, 1, 2, timestamptz '{move_at}', NULL, 13, NULL, 'live');
UPDATE app.device_placements
SET to_at = timestamptz '{move_at}', to_revision = 14
WHERE device_id = 6 AND to_at IS NULL;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (6, 1, 2, timestamptz '{move_at}', NULL, 14, NULL, 'live');
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '{move_at}', 'user:1', 'changed', 'place', 13, 'device', 1,
     '{json.dumps(room_snap(1, "Study"), separators=(",", ":"))}'::jsonb,
     '{json.dumps(room_snap(2, "Studio"), separators=(",", ":"))}'::jsonb),
    (timestamptz '{move_at}', 'user:1', 'changed', 'place', 14, 'device', 6,
     '{json.dumps(room_snap(1, "Study"), separators=(",", ":"))}'::jsonb,
     '{json.dumps(room_snap(2, "Studio"), separators=(",", ":"))}'::jsonb);
UPDATE app.location_revision SET revision = 14 WHERE singleton = 1;
RESET ROLE;
COMMIT;
"""


def generate_overlay_same_name() -> str:
    t1 = iso_z(sgt(27, 22, 0))
    t2 = iso_z(sgt(27, 22, 1))
    t3 = iso_z(sgt(27, 22, 2))
    t4 = iso_z(sgt(27, 22, 3))
    office_snap = {"site": {"id": 2, "name": "Office"}, "room": None}
    office_studio = {"site": {"id": 2, "name": "Office"}, "room": {"id": 5, "name": "Studio"}}
    office_music = {"site": {"id": 2, "name": "Office"}, "room": {"id": 5, "name": "Music"}}
    return f"""-- Overlay: same-name (§8.8)
BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (2, 'Office');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (5, 2, 'Studio');
UPDATE app.devices SET site_id = 2, room_id = 5 WHERE id = 3;
INSERT INTO app.device_placements (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
VALUES (3, 2, 5, timestamptz '{t3}', NULL, 15, NULL, 'live');
UPDATE app.rooms SET name = 'Music' WHERE id = 5;
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '{t1}', 'user:1', 'changed', 'create_site', 13, 'site', 2, NULL, '{json.dumps(office_snap, separators=(",", ":"))}'::jsonb),
    (timestamptz '{t2}', 'user:1', 'changed', 'create_room', 14, 'room', 5, NULL, '{json.dumps(office_studio, separators=(",", ":"))}'::jsonb),
    (timestamptz '{t3}', 'user:1', 'changed', 'place', 15, 'device', 3, '{json.dumps(UNASSIGNED_SNAP, separators=(",", ":"))}'::jsonb, '{json.dumps(office_studio, separators=(",", ":"))}'::jsonb),
    (timestamptz '{t4}', 'user:1', 'changed', 'rename_room', 16, 'room', 5, '{json.dumps(office_studio, separators=(",", ":"))}'::jsonb, '{json.dumps(office_music, separators=(",", ":"))}'::jsonb);
UPDATE app.location_revision SET revision = 16 WHERE singleton = 1;
RESET ROLE;
COMMIT;
"""


def generate_pre0008_no_audit() -> str:
    return f"""-- Pre-0008 migration fixture: no-audit (§8.8)
-- Apply on a database at migration 0006 BEFORE applying 0008.
BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.plugins (id, version, sha256, manifest, state)
VALUES ('host', '0.1.0', repeat('a', 64), '{{}}'::jsonb, 'running'),
       ('host-3', '0.1.0', repeat('c', 64), '{{}}'::jsonb, 'running')
ON CONFLICT (id) DO NOTHING;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Study'), (2, 1, 'Studio');
-- Device 5 placed in Studio without any audit row.
-- Device 2 unassigned and removed without any retirement audit row.
-- Device 3 unassigned and active (to be retired after 0008).
INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
OVERRIDING SYSTEM VALUE VALUES
    (2, 'host', 'dev-2', 'Legacy Removed', 'removed', timestamptz '{iso_z(CREATED_AT)}', NULL, NULL),
    (3, 'host-3', 'dev-3', 'Active Unassigned', 'ready', timestamptz '{iso_z(CREATED_AT)}', NULL, NULL),
    (5, 'host', 'dev-5', 'NAS No Audit', 'ready', timestamptz '{iso_z(CREATED_AT)}', 1, 2);
SELECT setval(pg_get_serial_sequence('app.devices', 'id'), 100);
SELECT setval(pg_get_serial_sequence('app.sites', 'id'), 100);
SELECT setval(pg_get_serial_sequence('app.rooms', 'id'), 100);
RESET ROLE;
COMMIT;
"""


def pre0008_mismatch_preamble(device_site: str, device_room: str) -> str:
    return f"""BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.plugins (id, version, sha256, manifest, state)
VALUES ('host', '0.1.0', repeat('a', 64), '{{}}'::jsonb, 'running')
ON CONFLICT (id) DO NOTHING;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Study'), (2, 1, 'Studio'), (3, 1, 'Living room');
INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
OVERRIDING SYSTEM VALUE VALUES
    (5, 'host', 'nas', 'NAS', 'ready', timestamptz '2026-12-20T02:00:00Z', {device_site}, {device_room});
INSERT INTO app.endpoints (device_id, number, label) VALUES (5, 1, 'Host');
INSERT INTO app.capabilities (id, device_id, endpoint, extension, value_type, readable, writable, reportable, nullable, unit, fidelity)
OVERRIDING SYSTEM VALUE VALUES (51, 5, 1, 'x.host.cpu-percent', 'float', true, false, true, false, '%', 'reported');
"""


def generate_pre0008_mismatches() -> dict[str, str]:
    t1 = "2026-12-26T04:00:00Z"
    t2 = "2026-12-26T05:00:00Z"
    t3 = "2026-12-26T06:00:00Z"
    t_dec = "2026-12-26T05:30:00Z"
    study = json.dumps(room_snap(1, "Study"), separators=(",", ":"))
    studio = json.dumps(room_snap(2, "Studio"), separators=(",", ":"))
    living = json.dumps(room_snap(3, "Living room"), separators=(",", ":"))
    unass = json.dumps(UNASSIGNED_SNAP, separators=(",", ":"))

    return {
        "pre0008_mismatch_open_vs_studio.sql": pre0008_mismatch_preamble("1", "2")
        + f"""INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES (timestamptz '{t1}', 'user:1', 'changed', 'place', 1, 'device', 5, '{unass}'::jsonb, '{study}'::jsonb);
UPDATE app.location_revision SET revision = 1 WHERE singleton = 1;
RESET ROLE;
COMMIT;
""",
        "pre0008_mismatch_open_vs_unassigned.sql": pre0008_mismatch_preamble("NULL", "NULL")
        + f"""INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES (timestamptz '{t1}', 'user:1', 'changed', 'place', 1, 'device', 5, '{unass}'::jsonb, '{study}'::jsonb);
UPDATE app.location_revision SET revision = 1 WHERE singleton = 1;
RESET ROLE;
COMMIT;
""",
        "pre0008_mismatch_closed_then_unexplained.sql": pre0008_mismatch_preamble("1", "2")
        + f"""INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '{t1}', 'user:1', 'changed', 'place', 1, 'device', 5, '{unass}'::jsonb, '{study}'::jsonb),
    (timestamptz '{t2}', 'user:1', 'changed', 'place', 2, 'device', 5, '{study}'::jsonb, '{unass}'::jsonb);
UPDATE app.location_revision SET revision = 2 WHERE singleton = 1;
RESET ROLE;
COMMIT;
""",
        "pre0008_mismatch_decreasing_times.sql": pre0008_mismatch_preamble("1", "2")
        + f"""INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot)
VALUES
    (timestamptz '{t1}', 'user:1', 'changed', 'place', 1, 'device', 5, '{unass}'::jsonb, '{study}'::jsonb),
    (timestamptz '{t2}', 'user:1', 'changed', 'place', 2, 'device', 5, '{study}'::jsonb, '{living}'::jsonb),
    (timestamptz '{t3}', 'user:1', 'changed', 'place', 3, 'device', 5, '{living}'::jsonb, '{studio}'::jsonb),
    (timestamptz '{t_dec}', 'user:1', 'changed', 'place', 4, 'device', 5, '{studio}'::jsonb, '{study}'::jsonb);
UPDATE app.location_revision SET revision = 4 WHERE singleton = 1;
RESET ROLE;
COMMIT;
""",
        "pre0008_mismatch_removed_with_retired_audit.sql": f"""BEGIN;
SET LOCAL ROLE penatia_app;
INSERT INTO app.plugins (id, version, sha256, manifest, state)
VALUES ('host', '0.1.0', repeat('a', 64), '{{}}'::jsonb, 'running')
ON CONFLICT (id) DO NOTHING;
INSERT INTO app.sites (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Home');
INSERT INTO app.rooms (id, site_id, name) OVERRIDING SYSTEM VALUE VALUES (1, 1, 'Study'), (2, 1, 'Studio'), (3, 1, 'Living room');
INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
OVERRIDING SYSTEM VALUE VALUES
    (5, 'host', 'nas', 'NAS', 'removed', timestamptz '2026-12-20T02:00:00Z', NULL, NULL);
INSERT INTO app.location_audit (at, principal, outcome, op, revision, target_kind, target_id, before_snapshot, after_snapshot, reason)
VALUES
    (timestamptz '{t1}', 'user:1', 'changed', 'place', 1, 'device', 5, '{unass}'::jsonb, '{study}'::jsonb, NULL),
    (timestamptz '{t2}', 'user:1', 'changed', 'place', 2, 'device', 5, '{studio}'::jsonb, '{living}'::jsonb, NULL),
    (timestamptz '{t3}', 'user:1', 'changed', 'place', 3, 'device', 5, '{living}'::jsonb, '{unass}'::jsonb, 'retired');
UPDATE app.location_revision SET revision = 3 WHERE singleton = 1;
RESET ROLE;
COMMIT;
""",
    }


def main() -> None:
    (OUT_DIR / "base.sql").write_text(generate_seed(relative=False), encoding="utf-8")
    (OUT_DIR / "live.sql").write_text(generate_seed(relative=True), encoding="utf-8")
    (OUT_DIR / "overlay_offline_nas.sql").write_text(generate_overlay_offline_nas(), encoding="utf-8")
    (OUT_DIR / "overlay_reader_hidden.sql").write_text(generate_overlay_reader_hidden(), encoding="utf-8")
    (OUT_DIR / "overlay_same_name.sql").write_text(generate_overlay_same_name(), encoding="utf-8")
    (OUT_DIR / "pre0008_no_audit.sql").write_text(generate_pre0008_no_audit(), encoding="utf-8")
    for name, content in generate_pre0008_mismatches().items():
        (OUT_DIR / name).write_text(content, encoding="utf-8")
    print("Generated fixtures in", OUT_DIR)


if __name__ == "__main__":
    main()
