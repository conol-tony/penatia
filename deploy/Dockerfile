# The single image (DR-0003): Debian slim, glibc, the binary as PID 1.
# PostgreSQL is not in here; where it runs in a container deployment is an open
# question in the design.
#
# Built by the release workflow, which places the aarch64 binary next to this
# file. To build by hand: cp target/release/penatia deploy/ && docker build deploy
FROM debian:trixie-slim

RUN useradd --system --home-dir /var/lib/penatia --create-home penatia
COPY penatia /usr/local/bin/penatia

USER penatia
WORKDIR /var/lib/penatia
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/penatia"]
CMD ["serve", "--listen", "0.0.0.0:8080"]
