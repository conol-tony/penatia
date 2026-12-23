# Device provisioning, version 1

## Lifecycle

1. **Setup.** A board without a valid `/gateway.cfg` joins WiFi using the
   keypad and the C6's NVS. The SF32 TRNG generates an enrollment ID and
   an independent one-time setup secret (16 bytes each). Both live in RAM.
   Open ESC → ENTER → 5 to read the grouped code and match the ID.
2. **Discovered.** The board broadcasts an announcement. The gateway caches
   at most 64 candidates for 150 seconds. Only a user with a live global
   admin grant can list candidates, approve or remove. An announcement
   alone creates no account, registry entry, plugin or network permission.
3. **Paired.** The owner matches the ID, names the remote and enters the
   code on Overview. Penatia verifies the device proof before accepting the
   enrollment. PostgreSQL stores the unique enrollment, name, plugin instance,
   session key and signed delivery packet. The next matching announcement
   gets that packet, so losing a UDP reply or restarting Penatia is harmless.
   The board authenticates the gateway before saving its configuration.
4. **Active.** The board closes discovery and dials the gateway over TCP.
   The first authenticated session and report bring the device online.
   An approved remote awaiting delivery can be removed like an offline one.
5. **Revoked.** Removal retires the instance, invalidates its key and sends
   a signed leave. The board clears only pairing and returns to setup with
   fresh randomness. Local reset also works without a reachable gateway.
   Remove the old entry on Penatia too if resetting locally. A new pairing
   gets a new ID and series. A reboot during setup changes the code and ID.

## Discovery and delivery

Use one ASCII datagram per message, no newline. The ESP32-C6 on ESP-AT 4.1
opens a UDP link with `AT+CIPSTART`, broadcasts to 255.255.255.255 UDP
14627 and receives unicast replies on that link. [ESP-AT TCP/IP commands](https://docs.espressif.com/projects/esp-at/en/release-v4.1.0.0/esp32c6/AT_Command_Set/TCP-IP_AT_Commands.html)
also describe AT+MDNS, an optional service advertiser. UDP avoids requiring
an mDNS browser, an inbound TCP service on the remote or a custom AT build.
The board sends every 5 seconds on the pairing screen, 30 on USB and 60
on battery otherwise. Keep DTIM sleep, the 15-second normal idle timeout,
wake-only first press and the setup screen exception. No discovery after pairing.

Use the same broadcast domain without client isolation. A native gateway
binds UDP 14627. Docker Desktop's VM need not receive LAN broadcast.
Run `python3 deploy/discovery.py` on the gateway host alongside Compose.
It forwards datagrams to loopback UDP 14628 (container 14627) and returns
replies to the originating station. It has no secrets. Allow LAN UDP 14627
and TCP 14626. The advertised gateway host is PENATIA_DEVICE_BIND, never
the relay source or the dashboard URL.

## Trust and wire format

All hex is lowercase. Fields use single ASCII spaces. Let C be the 32 ASCII
hex digits of the setup secret. Strip grouping separators in the dashboard.
H is HMAC-SHA256 with the raw digest encoded as 64 hex digits on the wire.

    A = PD1 <id> daikin-remote sf32 1
    announcement = A <H(C,A)>
    B = PG1 <id> daikin-remote sf32 1 <host> <port> <salt>
    approval = B <H(C,B)>

ID and gateway-generated salt are 32 hex digits each. The three fields
after ID are kind, model and firmware version. The host is a LAN IPv4
address or DNS name and the port is decimal. Both sides derive the credential
from the exact signed B using [HKDF-SHA256](https://datatracker.ietf.org/doc/html/rfc5869).
Extract with ASCII salt and C as input key material. Expand with B as info
and length 32 (one HMAC block over B followed by byte 01, keyed with the
binary extract result). Store the output as 64 lowercase hex digits.
Neither C nor the session key is transmitted between device and gateway.
The SF32 saves host, port, key and ID on flash. No setup secret in logs,
USB status, PostgreSQL, discovery listings or browser storage.

The screen is the trusted out-of-band channel. Keep the dashboard on
loopback or use HTTPS. A rogue LAN peer can announce junk, relay, jam,
delay or suppress packets. Without the code it cannot authorize a destination
or prove possession of the approved device credential. A recorded MAC allows
offline guesses, hence 128 random bits and no short PIN. This design trusts
the person reading the display, the gateway, database and firmware. It offers
no manufacturer attestation, forward secrecy or protection from screen
observation, flash extraction, database compromise or a compromised owner.
Protect backups. [P1](device-sessions.md) authenticates traffic in cleartext.

## Owner API

Use the dashboard token as a bearer token. `GET /api/v1/provisioning`
lists `discovered` candidates (id, kind, model and firmware) and `paired`
enrollments (id, instance and name). Match the first eight ID characters
with the display. `POST /api/v1/provisioning` accepts JSON with the full
`id`, `kind`, `name` and ungrouped lowercase `code`. Success means approval
is stored. The remote needs another announcement to collect it. A 409
can indicate an expired announcement or incorrect code. Verify the ID
again before retrying. `DELETE /api/v1/provisioning/{id}` revokes an
enrollment. The ID here is the enrollment string or `legacy`, distinct
from the integer registry ID in dashboard links. If approval is revoked
before delivery, reboot the still-unpaired remote to generate a new ID.

## Registry, sessions and removal

Only the installed Daikin template matches daikin-remote / sf32. Each
approval creates an isolated instance of that verified Wasm package.
The plugin declares its usual remote and endpoints through the core,
using the chosen display name. The dashboard renders normal capability
controls, activity and history. Future kinds need an explicit model mapping,
installed package and settings. Never load a path supplied by a device.

The shared listener routes P1 by the signed first payload `hello <id>`.
The legacy payload `hello` selects the original instance. No routing hint
alone can attach a guest. On removal stop accepting reports and commands,
send a P1-authenticated `leave` on the active stream and stop the runner.
Keep a tombstone with a one-way release token H(session key, "remove " + id)
in place of the key. On reconnect the gateway may answer the hello with
`removed <token>` instead of ready. The board verifies the token before
reset. Replay affects only the already retired credential. Keep removed
registry rows and series for historical integrity. Never recycle an ID.

## Migration and recovery

Leave device 1's `PENATIA_DAIKIN_KEY`, plugin instance, device key
`remote` and original flash file in place. The optional legacy slot uses
ID `legacy` and the same P1 handshake and series. Removing that slot
persists a tombstone that overrides the environment on restart. Upgrade
firmware before removal to handle leave. Older firmware requires local
re-provisioning. New installs can leave the legacy key empty.

For a reversible hardware check, retain the original host, port and
environment key securely. Locally reset the board's pairing, leave the
legacy slot intact, pair and remove the temporary enrollment, then restore
the original with the USB provisioning script. No WiFi reset is necessary.
