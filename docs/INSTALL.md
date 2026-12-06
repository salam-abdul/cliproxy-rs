# Local installation

Build this checkout, or download a [prebuilt binary](#prebuilt-binaries). Upstream releases do not contain this fork's native routing.

## Prerequisites

| Need | For |
| --- | --- |
| Rust with edition 2024, at least the `rust-version` in `Cargo.toml` | Every build. `rust-toolchain.toml` pins the exact toolchain that CI and rustup use. |
| CMake, Clang, libclang and Perl | BoringSSL, through `btls-sys` |
| NASM | Native Windows builds only |
| Node.js and npm | Dashboard development only |

```sh
cargo build --release --locked -p cliproxy
```

The dashboard assets in `ui/dist` are checked in and embedded in the binary; rebuild them only after changing `ui/src` ([ui/README.md](../ui/README.md)).

## Native Claude

Follow [the native guide](../native/README.md) for installation, Claude Code, Desktop and Zed setup and qualification. Its installer takes a local binary and keeps releases apart from private credentials and configuration.

Updates are manual. Build and qualify the candidate, then stop the installed service and replace its binary. Keep the previous release for rollback. Never run two credential-refresh owners against the same auth directory.

## Translating proxy

1. Create a private directory for the [configuration](CONFIGURATION.md), auth files and logs.
2. In the configuration, set `server.host: 127.0.0.1`, separate client and management keys, and an explicit `oauth.auth-dir`.
3. Start the binary with an absolute configuration path:

   ```sh
   ./target/release/cliproxy --config /path/to/config.yaml
   ```

4. Open `http://127.0.0.1:8317/management.html` (with your configured port) and sign in with the management key. With `management.local-dashboard: true` and a loopback `server.host` (`127.0.0.1` or `::1`), the dashboard opens without the key.

Client keys go in client settings; never share either key. For access from another machine, bind to a private interface, require client keys and list trusted proxies explicitly. Outside Home mode, the server downloads the model catalog at startup and every three hours, and keeps the catalog embedded in the binary until a download succeeds.

## Prebuilt binaries

CI publishes release builds to the `latest` prerelease after the tests pass on `main` (`.github/workflows/binaries.yml`), for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`. You can also run the workflow by hand from `main`, which publishes without waiting for CI. Like the container's `latest` tag, it moves only to a commit that is still the tip of `main`, and its notes name that commit. Each publish replaces the previous files, so keep your own copy for rollback; `cliproxy --version` prints the commit a binary was built from. Each archive holds the `cliproxy` binary and has a `.sha256` file beside it. The Linux builds link glibc and libstdc++ from Ubuntu 24.04 and need those versions or newer. The macOS build is not signed; after downloading it with a browser, run `xattr -d com.apple.quarantine cliproxy`.

```sh
gh release download latest --repo salam-abdul/cliproxy-rs --pattern 'cliproxy-aarch64-apple-darwin.tar.gz*'
shasum -a 256 -c cliproxy-aarch64-apple-darwin.tar.gz.sha256
tar -xzf cliproxy-aarch64-apple-darwin.tar.gz
```

## Container

CI publishes `ghcr.io/salam-abdul/cliproxy-rs` for linux/amd64 and linux/arm64 after the tests pass on `main` (`.github/workflows/docker.yml`). You can also run the workflow by hand from `main`, which publishes without waiting for CI. Tags are `sha-<first 7 characters of the commit>` and `latest`, which moves only to a published commit that is still the tip of `main`. While the package is private, run `docker login ghcr.io` first.

```sh
docker run --rm -p 127.0.0.1:8317:8317 -p 127.0.0.1:51121:51121 -v /path/to/private/data:/data ghcr.io/salam-abdul/cliproxy-rs:latest
```

To build the same image locally:

```sh
docker build -t cliproxy-local .
docker run --rm -p 127.0.0.1:8317:8317 -p 127.0.0.1:51121:51121 -v /path/to/private/data:/data cliproxy-local
```

The image runs as UID and GID 10001 and reads `/data/config.yaml`. Give that identity access to the mounted directory, and set a listener address the port mapping can reach.

The image's healthcheck sends `GET /healthz` to `127.0.0.1:8317` every 30 seconds. A config that changes `port`, enables TLS or sets a `host` other than loopback or all addresses fails it; override the check with `--health-cmd` or a compose `healthcheck`.

Port 51121 receives Google's redirect while an Antigravity sign-in started from the dashboard is pending. Google sends the browser to `localhost:51121`, so publish it on loopback only, on the machine that runs the browser. Without the mapping, the redirect page fails to load; paste its address into the dashboard's Callback address field to finish the sign-in.

To run [native routing](../native/README.md) in the container, set `native-claude.config-file` to a native JSON under `/data` whose paths are container paths and whose `authDir` no other install refreshes. Set its `httpProxyPort` to `20152` and its `httpProxyHost` to `0.0.0.0`, and publish the port on loopback:

```sh
docker run --rm -p 127.0.0.1:8317:8317 -p 127.0.0.1:51121:51121 -p 127.0.0.1:20152:20152 -v /path/to/private/data:/data ghcr.io/salam-abdul/cliproxy-rs:latest
```

Clients on the host then connect through `http://claude:<proxy secret>@127.0.0.1:20152` and trust `ca.crt` in the directory of the native JSON's `cert`, which signs the router's certificate; the Claude launcher applies the same settings. Off loopback the listener serves only CONNECT, which needs the proxy secret, though other containers on the same Docker network can reach it. Health and status stay on the native `port`, on the container's loopback.
