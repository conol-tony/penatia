# Device adoption, version 2

## Supported profiles

| Kind | Model | Version | Installed plugin |
| --- | --- | --- | --- |
| daikin-remote | sf32 | 2 | dev.conol.daikin-remote |
| host | macos | 2 | dev.conol.host |
| host | linux | 2 | dev.conol.host |

For [computers](host-monitoring.md), run the agent and match the ID in
its log. Use the same Adopt button and removal flow below. In both PD2
and PG2 replace `daikin-remote sf32` with `host macos` or `host linux`.
The relay must recognize the profile too for LAN discovery. Remote TCP
claims use the session listener directly.

## Owner flow

1. Join WiFi on the remote. The SF32 shows **Ready to adopt** and the
   first eight ID characters under ESC → ENTER → 5. Opening that screen
   is optional. USB `wifi status` shows the same ID.
2. In **Overview → Discovered devices**, identify the SF32. Keep the
   suggested name or edit it. Press **Adopt**. No PIN or USB is needed.
3. **Adopting** covers registration and the wait for the first connection.
   Keep the board on WiFi. The normal device tile shows **Online** once
   the first report arrives. Open it for controls, history and activity.
4. To revoke access, open **Gateway access → Remove device → Confirm
   removal** on the device page. WiFi and AC settings survive removal.
   The board returns to discovery with a fresh ID and can be adopted again.

## Trust boundary

Use an isolated, trusted LAN during adoption. An unprovisioned remote
accepts the first valid offer from any controller that can reach it.
There is no physical confirmation or manufacturer identity check.
An active peer can claim an unowned remote, impersonate a candidate,
substitute keys, relay messages or block discovery. Check the ID before
adopting. The ID helps distinguish boards and is public. Only a user with
a current global admin grant can authorize adoption or removal in Penatia.
Keep the owner dashboard on loopback or behind HTTPS.

Ephemeral P-256 ECDH keeps passive observers from deriving the per-device
credential. The offer MAC proves knowledge of the negotiated key, without
authenticating who the controller is. After saving a valid configuration
the device closes discovery and ignores adoption traffic. The existing
[P1 session](device-sessions.md) authenticates both ends and each message.
Traffic remains visible. Protect device flash, the database and backups.
Physical extraction, compromised controllers and denial of service are
outside this trust model.

## Discovery and provisioning

Without a valid `/gateway.cfg`, the SF32 generates a random 128-bit
enrollment ID and a fresh P-256 key pair using its hardware RNG and
TinyCrypt. These live in RAM until adoption or reboot. WiFi credentials
stay in C6 NVS. The C6 uses [ESP-AT UDP](https://docs.espressif.com/projects/esp-at/en/release-v4.1.0.0/esp32c6/AT_Command_Set/TCP-IP_AT_Commands.html)
on link 0 to broadcast to 255.255.255.255 UDP 14627. The board sends
every 5 seconds on USB or in Penatia settings, every 60 seconds otherwise
on battery. Normal 15-second blanking, wake-only first press, DTIM sleep
and the WiFi setup exception still apply.

A native gateway binds UDP 14627. With Docker Desktop, run
`python3 deploy/discovery.py` on the Mac host. It forwards discovery to
loopback UDP 14628 (container 14627) and sends unicast replies to the
originating station. It holds no credentials. Allow UDP 14627 and TCP
14626 on the LAN. Use the same broadcast domain without client isolation.
Set PENATIA_DEVICE_BIND to the stable gateway LAN IPv4 address.

Each message is one ASCII datagram with single spaces and no newline.

    PD2 <id> daikin-remote sf32 2 <device-public>
    B = PG2 <id> daikin-remote sf32 2 <host> <port> <controller-public>
    offer = B <tag>

Hex is lowercase. The ID is 32 digits. Public keys are 128 digits, the
64 bytes of uncompressed P-256 X and Y in big-endian order without the
04 prefix. Both sides validate the peer point. The host is a LAN IP or
DNS name (up to 64 characters), the port is decimal. Each adoption uses
a new controller private key. Both sides derive 32 bytes with
[HKDF-SHA256](https://datatracker.ietf.org/doc/html/rfc5869) from the raw
ECDH shared secret, using the ASCII ID as salt and exact ASCII B as info.
The P1 credential K is the 64 ASCII hex digits of that output. The tag is
hex HMAC-SHA256(K, B). The board checks the current ID, profile, host,
port, point and tag before writing host, port, K and ID to `/gateway.cfg`.
The name is controller metadata. The board connects over TCP with
`hello <id>`. No private or session key crosses the network.

## Remote TCP claims

An unpaired host configured with `--gateway HOST:PORT` or `PENATIA_GATEWAY`
opens an outbound TCP connection to the session listener. It reads the
normal P1 challenge and responds **instead of the device nonce** with one
LF-terminated ASCII line. The host model selects the fixed capability set.
The following example shows the fields for a Linux computer.

    PC2 <id> host linux 2 <device-public> via <hostname> <host> <port>

The ID and point use the PD2 encoding. The hostname is a display hint.
The target host and port are the address the agent dialed. This accommodates
a VPN name or forwarded port the server does not know. The server never
dials that address. Only host profiles are accepted on this path.

An unauthenticated claim can create **only** a pending candidate. The
listener releases its handshake worker and the provisioning actor holds
the socket until approval, disconnect, or expiry after 150 seconds.
At most 32 of 64 pending slots can be TCP claims. The actor accepts at
most six attempts per source IP per ten-second window and bounds its
source table to 128 entries. A shared NAT may share a limit. Duplicate
claims cannot extend or replace a pending TCP entry. Rejected sockets
close. The agent retries with the same ID and ephemeral key and backs off
from one second to one minute. A process restart before adoption creates
a fresh identity.

Only an authorized owner can approve the entry using the normal Adopt
button. Approval saves the pairing, then sends the same PG2 offer as LAN
adoption with LF on the **original TCP connection**. The requested host
and port are part of the authenticated offer. The agent rejects redirects,
saves the credential and reconnects using P1. A repeated claim after lost
delivery can retrieve the original offer for the same ID. It cannot change
the pairing. The original private key is required to derive the credential.

The claim, hostname, public keys, target address and subsequent telemetry
are visible to network observers. The per-device key is derived locally
and never transmitted. Neither an ID nor a claimed hostname authenticates
a person or machine. Verify the short ID with the operator. Active peers
can impersonate a controller during initial adoption. Restrict access to
the listener with a trusted network, VPN or authenticated encrypted tunnel.
Keep the dashboard and API private. No UDP forwarding is needed.

## Registry and API

An announcement only enters a bounded cache (64 candidates, 150 seconds).
The dashboard polls `GET /api/v1/provisioning` for discovered and paired
entries. `POST /api/v1/provisioning` accepts the full `id`, `kind` and
optional `name`. Penatia matches the announced kind, model and version
against its installed templates. It stores the name, unique plugin
instance, enrollment, credential and delivery packet in PostgreSQL.
For LAN discovery, the next announcement receives that packet. Retries survive packet loss
and gateway restart. If the board reboots before delivery, remove the
pending entry and adopt the new ID.

The host starts an isolated instance of the verified Wasm package.
The plugin declares its device and endpoints through the core with the
chosen name. The listener routes P1 by authenticated enrollment. Future
models need an explicit profile mapping, installed package and settings.
A device cannot supply a plugin path.

## Removal and migration

`DELETE /api/v1/provisioning/{id}` takes an enrollment ID, distinct from
the numeric registry ID. It retires the instance, drops the credential
and delivery packet and sends signed `leave` to an active peer. An offline
device receives `removed <token>` instead of ready on reconnect. The
stored release token is HMAC-SHA256(K, "remove " + id) in hex. The board
verifies it before clearing the file. Old identities stay revoked across
restarts. Registry rows and series remain for history. Retirement also clears
any site/room placement on the retired device in the same database transaction,
recording one `place` event with `reason: "retired"` in `app.location_audit`
per placed device detached (unassigned devices add none). A normal new adoption
gets a new identity and series and always starts unassigned even if the name
matches. A local reset via the Penatia screen (ENTER twice) or USB
`wifi unpair confirm` works offline. Remove the old entry in the dashboard as
well after resetting locally. Once placements exist, do not downgrade to a
pre-`0005` gateway binary: its retirement update does not clear `site_id` and
violates the `devices_removed_unassigned` constraint.

Existing saved P1 configurations remain compatible. Keep device 1's
original plugin, flash file and PENATIA_DAIKIN_KEY for legacy operation.
Its signed hello has no ID. The legacy enrollment is called `legacy`.
Revoking it permanently overrides the environment key on restart.
Upgrade the firmware before revoking so the device understands leave.
New installations can leave this variable blank. Unprovisioned boards
running the former discovery protocol need the PD2 firmware.

### Retaining history when migrating the same physical board

Ordinary adoption deliberately starts fresh series. For a one-time migration,
verify the new enrollment on that board before retiring the legacy binding.
Back up PostgreSQL and confirm that both sets of endpoints and capabilities
match. With the gateway stopped, an administrator can transfer the new
plugin binding to the original numeric device and archive the temporary
registration in a single transaction. Preserve the original capability IDs,
samples and audit records. Leave the legacy revocation in place. Verify the
original ID reports fresh telemetry after restarting. Never transfer a
binding based solely on the advertised name or short ID.
