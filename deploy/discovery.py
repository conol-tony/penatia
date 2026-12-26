"""Docker Desktop companion. Run on the LAN host, no keys or API access."""
import re
import socket
import selectors
import time

LAN = ("", 14627)
GATEWAY = ("127.0.0.1", 14628)


def forward(bind=LAN, gateway=GATEWAY):
    selector = selectors.DefaultSelector()
    lan = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    lan.bind(bind)
    local = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    local.connect(gateway)
    for sock in (lan, local):
        selector.register(sock, selectors.EVENT_READ)
    peers = {}
    while True:
        for event, _ in selector.select():
            try:
                data, src = event.fileobj.recvfrom(384)
                if event.fileobj is lan:
                    match = re.fullmatch(rb"PD2 ([a-f0-9]{32}) (?:daikin-remote sf32|host (?:macos|linux|windows)) 2 [a-f0-9]{128}", data)
                    if match:
                        now = time.monotonic()
                        peers = {k: p for k, p in peers.items() if now - p[1] < 5}
                        if len(peers) < 128:
                            peers[match[1]] = (src, now)
                            local.send(data)
                elif data.startswith(b"PG2 "):
                    peer = peers.pop(data.split(b" ")[1], None)
                    if peer and time.monotonic() - peer[1] < 5:
                        lan.sendto(data, peer[0])
            except OSError:
                # The container can be down during a restart.
                continue


if __name__ == "__main__":
    forward()
