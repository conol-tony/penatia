# syntax=docker/dockerfile:1
# The single image (DR-0003): Debian slim, glibc, the binary as PID 1, plus the
# first-party plugin packages. PostgreSQL is not in here.
#
# Build from the repository root:  docker build -f deploy/Dockerfile .
FROM rust:1 AS build
WORKDIR /src
# The toolchain and the wasm target named in rust-toolchain.toml, as their own
# layer so a source change does not download them again.
COPY rust-toolchain.toml .
RUN rustup show
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p penatia \
    && cargo xtask plugins \
    && mkdir -p /out/plugins \
    && cp target/release/penatia /out/penatia \
    && cp -r target/plugins/daikin-remote /out/plugins/

FROM debian:trixie-slim
RUN useradd --system --home-dir /var/lib/penatia --create-home penatia
COPY --from=build /out/penatia /usr/local/bin/penatia
COPY --from=build /out/plugins /usr/share/penatia/plugins

USER penatia
WORKDIR /var/lib/penatia
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/penatia"]
CMD ["serve", "--listen", "0.0.0.0:8080"]
