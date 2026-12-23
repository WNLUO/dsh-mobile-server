<h3 align="center">DSH Mobile Server</h3>

<!-- 2026-12-03 Removed WeCom group QR entry and related notes. -->
<p align="center">
  <img src="assets/banner.jpg" alt="AI-HUB: DeepSeek Harness sessions on a phone and a tablet" width="760">
</p>

<p align="center">
  <img alt="license" src="https://img.shields.io/badge/license-MIT-blue?style=flat-square">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=white">
  <a href="README.md"><img alt="中文" src="https://img.shields.io/badge/README-%E4%B8%AD%E6%96%87-2f81f7?style=flat-square"></a>
</p>

<p align="center">Reach the computer at home, from your phone.</p>

**The relay server.** The phone and the computer cannot see each other across the public internet, so this is the address both of them can reach: it forwards HTTP, SSE, and WebSocket, while the desktop plugin dials out from the local network to establish an outbound WSS tunnel. The user's computer therefore needs no public IP address and no port forwarding on the router.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/assets/connection-en-dark.svg">
    <img src="https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/assets/connection-en-light.svg" alt="The phone app reaches the DeepSeek Harness on your computer through a relay, or directly over the LAN" width="720">
  </picture>
</p>

The box in the middle of that diagram is the service you deploy. All it does is match connections and move frames: which model runs, where files land, and where session history lives are all on the user's own computer.

## Features

### Forwarding

- HTTP, SSE, and WebSocket all pass through, frame by frame — the progress bar on the phone is the progress on the computer.
- The tunnel is opened outbound by the computer, and traffic in both directions rides that single connection, which is how a machine inside a LAN becomes reachable.
- The mirror snapshot behind the mobile lists covers short tunnel hiccups, so a flaky link does not blank them out.

### Optional capabilities

- **Relay console**: WeChat login, activation codes, admission mode, controlling and controlled ends — it lives in the same binary as forwarding, so there is no second service to run.
- **iOS push notifications**: handled by the directory service; the relay neither configures nor processes them.
- **Emergency full packages**: OTA payloads for the plugin are served from here as well.

### Operations

- `/healthz` for health checks; put a reverse proxy in front and wire it into monitoring.
- A logrotate template ships in the deploy directory — adjust the paths to match your machine.

## Deployment

Prerequisites: root, `curl`, and systemd or OpenRC. Alpine base images do not ship `curl` — run `apk add --no-cache curl` first (the install script also installs it automatically when it detects Alpine).

On a Linux server, as `root`:

```sh
curl -fsSLO https://cdn.jsdelivr.net/gh/WNLUO/dsh-mobile-server@main/server/relay/rust/deploy/install-binary.sh
sh install-binary.sh
```

You can fetch the script from `https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/server/relay/rust/deploy/install-binary.sh` instead.

It downloads a **prebuilt static binary** (both x86_64 and aarch64 are published), verifies its sha256, runs it once to make sure it actually starts on this machine, then installs a systemd service and writes the self-update config (off by default). No Rust, no build step.

The binary is statically linked against musl, so Rocky / Debian / Ubuntu / Alpine all run the same file — no per-distro choice and no runtime dependencies.

The service listens on `127.0.0.1:18788` by default; put an HTTPS/WSS reverse proxy in front of it — Caddy or Nginx both work, with a certificate from Let's Encrypt or anything that renews itself.

Default sources are tried in order: the domestic mirror, jsDelivr, then raw.githubusercontent. When the manifest points to a GitHub Release that cannot be reached directly, the binary download also tries `GITHUB_MIRROR_PREFIX` (default `https://gh-proxy.com/`). Either way, the downloaded bytes are checked against the manifest's sha256.

With self-update enabled (`SELF_UPDATE=1`), a release is picked up automatically: download → verify → trial run → swap → restart → self-check, with an automatic rollback if the new one doesn't come up. To change the code and ship your own build, use `deploy/install.sh` (source route: installs Rust and compiles).

### Alpine / OpenRC

Alpine has no systemd. `install-binary.sh` installs the init script, confd, `/etc/dsh-relay.env`, and log rotation from `openrc/` and starts the service. Fetch `openrc/` alongside the script:

```sh
apk add --no-cache curl
base=https://cdn.jsdelivr.net/gh/WNLUO/dsh-mobile-server@main/server/relay/rust/deploy
mkdir -p openrc
curl -fsSLO "$base/install-binary.sh"
for f in dsh-relay.initd dsh-relay.confd dsh-relay.env dsh-relay-log-rotate; do
    curl -fsSL "$base/openrc/$f" -o "openrc/$f"
done
sh install-binary.sh
```

The service lives at `/etc/init.d/dsh-relay` (added to the default runlevel), log rotation is linked into `/etc/periodic/daily/` and `/etc/periodic/hourly/`. Check it with `rc-service dsh-relay status`; runtime config and the self-update switch live in `/etc/dsh-relay.env` (mode 600). See `deploy/openrc/README.md` for details.

## Environment variables (optional capabilities)

A pure forwarding deployment needs no environment variables at all. The ones below switch on **optional** capabilities:

- Console (WeChat login / activation codes / admission): enable with `PLATFORM_ENABLED=1`; the rest lives in `console/config.rs`.
- Mirror fallback: `MIRROR_CACHE=0` turns it off (on by default); `MIRROR_FALLBACK_MS` sets the threshold.
- **iOS push notifications**: handled by the directory service; the relay has no push-related configuration.
- **Tunnel registration secret**: `TUNNEL_REGISTER_SECRET=...` (**unset by default = no check**). When set, every host's plugin must carry the same value (the "registration secret" in the desktop settings, or the `DSH_RELAY_REGISTER_SECRET` env var for headless deployments) and the relay verifies it at tunnel registration, rejecting the tunnel on mismatch. It prevents someone who knows an instance id from evicting that host's tunnel and intercepting its phone requests (credentials included). Recommended on shared/public relays; unset keeps the previous behavior where any client that can reach `/tunnel` may claim an instance id.
- **Console admins**: `PLATFORM_ADMIN_SUBS` is a comma-separated whitelist of OIDC subs that become admins. `PLATFORM_BOOTSTRAP_FIRST_ADMIN=1` is required for "the first user to log in becomes admin when the DB has no users", and it is **off by default**. On a fresh self-hosted first deployment, either turn that flag on explicitly or put your own accounts in `PLATFORM_ADMIN_SUBS`, otherwise logging in does not grant admin rights (`/overview` and `/nodes` are admin-only; claim codes in the node list are hidden from non-admins).
- **OTA publish token**: `PLATFORM_OTA_CONTROL_TOKEN=...`. Publishing a plugin OTA package requires `Authorization: Bearer <token>`; if unset, the publish endpoint is closed (downloads are unaffected). The token is checked *before* the upload body is read, so unauthorized requests can't tie up the memory reserved for a package of up to 32MB.
- **Self-update source**: `SELF_UPDATE_SOURCE` (comma-separated) accepts only `https://` (loopback `127.0.0.1` / `localhost` is allowed for local test directories). The self-update manifest and the binary URLs it declares travel the same link; cleartext `http://` hands integrity to a network attacker, so non-https sources are rejected, logged, and skipped.

## Development and testing

Requires a Rust toolchain and Node.js:

```sh
npm ci
npm ci --prefix server/relay/rust/console
npm run test:relay-core
npm run test:relay
npm run build:relay
npm run test:e2e
```

- `server/relay/`: the Rust relay service and the optional management console.
- `server/relay-core/`: protocol type tables shared by the relay and the plugin, plus the Rust codec implementations and the protocol documentation.

The frame type table in `server/relay-core/protocol-types.js` is authoritative. The copy inside the plugin must stay in sync with it; the Rust conformance tests use the repository's JS test implementation as the byte-level reference.

## Why I built this

DeepSeek Harness runs on the computer at home, and people take their phones everywhere. The trouble is that neither side can reach the other: almost no home broadband comes with a public address, opening a port on the router is neither practical nor safe, and the phone has no other way to find that machine.

So you need one host with a public address for both ends to connect to, and something to match them up. That is what this relay is, and it is deliberately narrow — match the connections, move the frames, and leave the rest on the user's own computer.

## Alternatives

**Off-the-shelf tunnels (frp, ngrok and friends)**: the network connects, but the configuration is yours to maintain, and they know nothing about the protocol between the app and the plugin — pairing, QR codes, and device credentials would all need a solution of their own.

**A VPN (Tailscale, WireGuard)**: it works at the network layer, at the cost of a VPN that has to stay on, and it only covers devices you own — someone else who installs the app still cannot reach your machine.

**Exposing a port to the public internet**: needs a public IP, DDNS, and TLS you look after yourself; most home broadband has no fixed address, and the whole security surface is yours to watch.

## The companion clients

The desktop plugin and the phone app both live at <https://github.com/WNLUO/dsh-mobile-plugin>; download links and pairing steps are in that README.

## Contact

Email <admin@wnluo.com> or <wnluo2@gmail.com>. If it works well for you, a star on the repository helps.

## License

MIT, see [LICENSE](LICENSE).
