# syntax=docker/dockerfile:1

# Build stage. BoringSSL (through btls-sys) needs cmake and clang; bindgen needs libclang.
# Matches the channel in rust-toolchain.toml, which cargo follows once it is copied in, so a
# mismatch installs the pinned toolchain rather than building with this image's compiler.
FROM rust:1.99.0-trixie AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libclang-dev perl \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Only what the build reads, so documentation edits do not invalidate the cached build.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
# Patched crates referenced by [patch.crates-io] in Cargo.toml.
COPY vendor vendor
COPY ui/dist ui/dist
# On small machines pass --build-arg BUILD_JOBS=1; the final link needs about 2 GB of memory.
ARG BUILD_JOBS
RUN cargo build --release --locked -p cliproxy ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} \
 && install -m 0755 target/release/cliproxy /usr/local/bin/cliproxy

# Runtime stage. The binary links glibc and libstdc++, so a slim Debian base is the
# smallest image that runs it unchanged.
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 cliproxy \
 && useradd --system --uid 10001 --gid 10001 --home-dir /data --shell /usr/sbin/nologin cliproxy \
 && mkdir -p /data \
 && chown cliproxy:cliproxy /data
COPY --from=build /usr/local/bin/cliproxy /usr/local/bin/cliproxy
USER cliproxy
# Config and credentials live in /data; mount a volume there. No VOLUME instruction:
# some hosts, Railway among them, refuse to build a Dockerfile that has one.
WORKDIR /data
EXPOSE 8317
# bash's /dev/tcp instead of curl, which the image does not have.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
  CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8317 && printf 'GET /healthz HTTP/1.0\\r\\nHost: 127.0.0.1\\r\\n\\r\\n' >&3 && IFS= read -r -t 4 line <&3 && [[ $line == *' 200 '* ]]"]
ENTRYPOINT ["cliproxy"]
CMD ["--config", "/data/config.yaml"]
