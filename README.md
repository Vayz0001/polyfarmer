<div align="center">

<img src="docs/brand/polyfarmer-mark.svg" alt="Polyfarmer logo" width="80" height="80">

# Polyfarmer

**Farm liquidity rewards on Polymarket from your own machine. Your keys never leave it.**

[![CI](https://github.com/Vayz0001/polyfarmer/actions/workflows/ci.yml/badge.svg)](https://github.com/Vayz0001/polyfarmer/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Vayz0001/polyfarmer?include_prereleases&label=release&color=4a6cf7)](https://github.com/Vayz0001/polyfarmer/releases)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-4a6cf7.svg)](#license-and-credits)
[![Status: beta](https://img.shields.io/badge/status-beta-f0b04a.svg)](#project-status)

[Install](#install) · [Try the demo](#try-it-without-a-wallet) · [Security](#security) · [FAQ](#faq-and-troubleshooting) · [Website](https://polyfarmer.xyz) · [Discord](https://discord.gg/DEsbgyxC3z)

</div>

> [!WARNING]
> **Polyfarmer trades real money.** There are no guarantees: resting orders can fill, markets can move,
> and software has bugs. Use a dedicated wallet holding only what you can afford to lose, start with one
> small market, and watch it. Nothing here is financial advice, and Polymarket may not be available where
> you live.

## What it does

Polymarket pays market makers every day for resting limit orders near a market's midpoint. Polyfarmer
keeps a resting **BUY** a distance you choose below the best bid on the markets you pick, follows the
order book as it moves, and pulls the order whenever the protection you configured isn't there. You
manage everything from a local web dashboard.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="docs/readme/follow-the-book-light.svg">
    <img src="docs/readme/follow-the-book-dark.svg" width="720" alt="Illustration in four steps. One: your buy order rests 2 cents below the best bid. Two: the best bid moves up a cent; the old order is cancelled, then a new one is placed 2 cents below the new best bid. Three: the depth ahead of your order drops under your minimum, and the order is pulled right away. Four: the depth comes back, and the order is placed again.">
  </picture>
  <br>
  <sub>Illustration. A real order can still fill before it is pulled.</sub>
</p>

- **Self-hosted.** One program on your computer or server. Your private key is encrypted on that machine's disk
  and never leaves it: orders, close-outs of resolved positions and the sign-in to Polymarket are signed there, and
  only those signed messages are sent, never the key.
  The key you paste in Settings goes to that machine, so for a remote server use one of the private ways in
  [Reaching the dashboard remotely](#reaching-the-dashboard-remotely).
- **Limits on every order.** Each order follows settings you control (below), and is cancelled when that
  protection isn't there. If a cancel can't be confirmed, check your open orders on Polymarket.
- **One dashboard.** Live order book, reward score for each order, positions, today's rewards by market, daily
  payouts and your rank by rewards earned (from PolyRewards). Each market's page also shows its biggest holders
  and latest large trades ($100+ to $100k+), from Polymarket's public data. Optional Discord alerts tell you
  about fills, pauses and errors. Overview shows the money in orders and recent fills; Rewards charts your payouts
  (today so far, 7 days, 30 days or all) and shows the all-time total.
- **It only buys.** When an order fills, the shares are yours. Polyfarmer never sells or hedges them:
  you sell on Polymarket or, with a Polymarket wallet, close out in the dashboard once the market has resolved.

### Protection for every order

| Setting | What it does |
| --- | --- |
| **Distance** | How far below the best bid your order rests. It is re-pegged as the bid moves. |
| **Depth ahead** (USD) | The minimum of other bids above yours, up to and including the best bid, so others get filled first. With less, the order is pulled or not placed. |
| **Auto-pause** | Pauses the leg and cancels its order if the best bid moves this many cents either way. Resuming restarts it from the price then. |
| **Expires** | After this time the order is cancelled and the leg stops. Set a new expiry in Edit to extend it. One click on Farms also renews it to your default expiry, counted from now (which can be no expiry); a paused leg stays paused. |
| **Reward-zone fallback** | Off by default, one switch per market. Without enough depth ahead at your distance, a new order goes to the closest lower price that has enough depth ahead inside the *estimated* reward zone; if none qualifies, the leg waits. |
| **Shutdown, disconnect, heartbeat that keeps failing** | It cancels all resting orders. If a cancel can't be confirmed (for example after a crash), check your open orders on Polymarket. |

<details>
<summary><b>How the reward-zone fallback works</b></summary>

Off by default; one switch per market, shared by both sides (Start or Edit). When there is not enough depth
ahead at your distance, a new order goes to the closest lower price that has enough depth ahead, is inside the
market's reward zone (estimated from the order book) and buys at least the reward minimum size; if no price
qualifies, the leg waits. Such an order stays while it is protected and still in the zone. An order below your
price that leaves the reward zone moves or is pulled without waiting. Moves down and pulls are instant.

While the current order is still protected and earning, it moves up only after some higher price with enough
depth ahead has stayed available for 5 seconds without a break, and then goes to the best such price at that
moment (your price if safe, else the best fallback).

Turning the switch off stops new fallback placements; an order already resting keeps following the normal
rules. It uses the market's reward terms from Polymarket, refreshed in the background; once they could not be
refreshed for 15 minutes, the fallback is skipped.

</details>

## The dashboard

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/market-view-light.png">
  <img src="docs/screenshots/market-view-dark.png" width="100%" alt="Market view in demo mode: a live order book with cumulative USD depth and the reward zone, your Yes order marked with the depth ahead of it and your No order marked by its price, your share of today's rewards, and the new-order form.">
</picture>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/farms-light.png">
  <img src="docs/screenshots/farms-dark.png" width="100%" alt="Farms page in demo mode: every leg with its side, status, bid, distance from the midpoint, reward score, distance below the bid, size, minimum depth and expiry, with pause, edit and remove buttons.">
</picture>

<sub>Demo mode: real markets and order books. The orders, earnings and rank are sample numbers.</sub>

## Security

The short version, since this program holds a wallet key:

- The wallet key is encrypted with ChaCha20-Poly1305, and so is the Polymarket builder key the bot creates at
  your first close-out (`data/builder.enc`). The encryption key (`data/master.key`) sits **next to** them so
  the bot can restart unattended. That means anyone who can read your whole `data` folder can decrypt both.
  Protect the machine and its backups, and use a dedicated wallet.
- Passwords are stored as argon2 hashes, and sessions expire after 24 hours idle or 7 days in total. Failed
  logins are throttled. Each address is locked out after 5 failures, for longer each time (30 seconds, then
  60, up to 15 minutes); a reverse proxy on another host counts as one address. Connections over loopback
  (Tailscale Serve, a reverse proxy on the same machine, or the machine itself) all look the same, so there
  the lock is a flat 30 seconds after 15 failures: a stranger can't lock you out for long. On top, 60 failures
  from anywhere lock everyone out for a minute.
- Every form post carries a CSRF token, pages are served with a strict Content-Security-Policy, and every
  value you enter is range-checked.
- Secrets are written owner-only and atomically on Linux and macOS. The process turns off core dumps on Linux
  and macOS, and on Linux also stops other programs of the same user from reading its memory. The systemd
  unit drops everything it does not need.
- Polyfarmer talks only to Polymarket, a Polygon RPC, the browser you connect and, if you save a webhook in
  Settings, Discord, to send your alerts there. The one other exception is the rewards rank on the Rewards
  page: it downloads the public leaderboard files of [PolyRewards](https://polyrewards.fun), a community site,
  and finds your wallet in them locally. Your address is never sent to it.

Details, the limits of what is covered, and how to report a vulnerability privately are in
[SECURITY.md](SECURITY.md).

## Install

Polyfarmer is built from source with the Rust toolchain; it is a single self-contained program.
Pick your system. The first build takes a few minutes; later starts are instant.

<details open>
<summary><b>Linux</b></summary>

1. Install the build tools and Git.

   ```bash
   # Debian / Ubuntu
   sudo apt install build-essential cmake pkg-config libssl-dev git curl
   # Fedora
   sudo dnf install gcc cmake pkgconf-pkg-config openssl-devel git curl
   # Arch
   sudo pacman -S base-devel cmake openssl pkgconf git curl
   ```

2. Install Rust with [rustup](https://rustup.rs). Then restart your terminal, or load Rust into the one
   you have open with the second line.

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   . "$HOME/.cargo/env"
   ```

3. Download and run Polyfarmer.

   ```bash
   git clone --branch v0.3.0 https://github.com/Vayz0001/polyfarmer.git
   cd polyfarmer
   cargo run --release
   ```

</details>

<details>
<summary><b>macOS</b></summary>

1. Open **Terminal** (press `⌘ Space`, type "Terminal") and check whether Rust is already installed:

   ```bash
   rustc --version
   ```

   If it prints a version (for example because you installed Rust with Homebrew), **skip to step 3**.
   If it says `command not found`, do step 2.

2. Install Apple's developer tools and Rust. If a pop-up window opens for the developer tools, let it
   finish. Then close Terminal and open it again (or run `. "$HOME/.cargo/env"` to keep using this one).

   ```bash
   xcode-select --install
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   ```

3. Download and run Polyfarmer. When the build finishes, Terminal prints a setup link, and you continue with
   [First run](#first-run).

   ```bash
   git clone --branch v0.3.0 https://github.com/Vayz0001/polyfarmer.git
   cd polyfarmer
   cargo run --release
   ```

</details>

<details>
<summary><b>Windows 10 and 11</b></summary>

1. Open **PowerShell** (Start menu, type "PowerShell") and install Git, Rust and the C++ build tools with
   Windows' built-in package manager, `winget`. The build tools are a large download. When it finishes, close
   PowerShell and open it again.

   ```powershell
   winget install --id Git.Git -e
   winget install --id Rustlang.Rustup -e
   winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override "--passive --wait --add Microsoft.VisualStudio.Component.VC.Tools.x86.x64 --add Microsoft.VisualStudio.Component.Windows11SDK.22621"
   ```

2. Download and run Polyfarmer. When the build finishes, PowerShell prints a setup link, and you continue with
   [First run](#first-run).

   ```powershell
   git clone --branch v0.3.0 https://github.com/Vayz0001/polyfarmer.git
   cd polyfarmer
   cargo run --release
   ```

**Windows notes**

- Stop Polyfarmer with **Ctrl+C** in its window, or just close the window. With both, it cancels your resting
  orders before it exits, and so do logging off and shutting Windows down; if it says a cancel couldn't be
  confirmed, check your open orders on Polymarket. Ending it from Task Manager does not cancel them: its
  orders then stay on Polymarket until you start Polyfarmer again (at startup it cancels leftovers on the
  outcomes it farms) or cancel them on polymarket.com.
- Files are stored in the `data` folder next to where you started it. Windows does not get the owner-only
  file permissions that Linux and macOS do, so keep the folder inside your own user profile and don't
  share it.
- WSL 2 works too: follow the Linux steps inside your Ubuntu shell.

</details>

These steps install the latest release (`v0.3.0`), the version that has been released and described in the
[changelog](CHANGELOG.md). Git may print a note about a "detached HEAD": that is expected on a release.

### Try it without a wallet

In the `polyfarmer` folder, start the demo instead of the real program:

```bash
DEMO=1 cargo run --example serve        # Linux and macOS
```

```powershell
$env:DEMO = "1"; cargo run --example serve    # Windows PowerShell
```

Open the printed link and log in with the password `demo-password`. You get real reward markets and live
order books with fake orders, and nothing is traded.

### Updating

When a new version is out (see [Releases](https://github.com/Vayz0001/polyfarmer/releases)), read its
changelog entry, stop Polyfarmer, and in the `polyfarmer` folder run the following, with `<tag>` replaced by
the new release's tag:

```bash
git fetch --tags
git checkout <tag>
cargo run --release
```

Your settings, wallet, markets, reward-zone switches (`zone.json`) and watchlist (`watchlist.json`) are in the
`data` folder (by default) and are kept.

If you run it as a service, build it instead of running it, install the new program where the service starts
it, and restart the service (it cancels its orders as it stops):

```bash
git fetch --tags
git checkout <tag>
cargo build --release
sudo install -m 0755 target/release/polyfarmer /opt/polyfarmer/polyfarmer
sudo systemctl restart polyfarmer
```

## First run

1. When it starts, the terminal prints a link. Open it in your browser and choose a password of 12 to 128
   characters. The link already contains a one-time setup code, which proves you control the machine running
   Polyfarmer, so nobody else can claim a fresh install before you.

   ```text
   First run — create your admin password:
     setup code:  abcd-efgh
     open:        http://127.0.0.1:8080/welcome?code=abcd-efgh
   ```

   If you open the page without the link, it asks for the code instead. It is in the same terminal output, and
   saved in `data/setup.code`. Run as a service, it is in the log (`journalctl -u polyfarmer`) and in
   `/opt/polyfarmer/data/setup.code`.
2. Go to **Settings → Wallet** and paste your private key. It is encrypted on disk, and your Polymarket
   wallet address is detected from the chain.
3. Go to **Find Markets**, pick a market that pays rewards, and start with a **small size**.

Your state lives in the `data` folder: the encrypted wallet, the encrypted builder key (`builder.enc`, once
you have closed out a position), your password hash and your market settings. Back it up like a wallet. It is
excluded from Git.

## Running on a server

### Where to run it

Polyfarmer only follows the book and pulls your orders while it is running. A small always-on Linux server (a
VPS or cloud VM) suits it better than a laptop: it doesn't sleep or switch networks, and it can sit close to
Polymarket's servers, so orders follow the book and get pulled sooner. Run it as a service there (see
[Running as a service](#running-as-a-service)) so it starts again after a reboot. When it stops, it tries to
cancel its orders; after a crash or a lost connection, check your open orders on Polymarket.

- **Your own rules come first.** Only use Polymarket where you are allowed to. Where the server runs doesn't
  change which rules apply to you.
- **Region.** Polymarket's main servers are in `eu-west-2` (AWS London), but the UK is
  [restricted](https://docs.polymarket.com/developers/CLOB/geoblock) and can't place new orders. Polymarket
  names `eu-west-1` (AWS Ireland) as the closest region where placing orders through the API is not
  restricted.
- **Check the server before you start.** Polyfarmer sends orders from the server, so run
  `curl -s https://polymarket.com/api/geoblock` there. It shows the `country` and `region` Polymarket sees. Make
  sure neither is restricted for placing orders through the API on
  [Polymarket's list](https://docs.polymarket.com/developers/CLOB/geoblock); some countries, Ireland among them,
  are restricted only on the website, and `blocked` may be true for them.
- **Size.** As a starting point, one or two CPU cores and 2 GB of memory are enough to run it. Building from
  source needs more memory than running it: on a small server, build with fewer jobs
  (`cargo build --release -j 1`) rather than adding swap. Swap that stays on while the bot runs can write
  memory, including your unlocked wallet key, to disk.

### Reaching the dashboard remotely

The dashboard listens on `127.0.0.1`, which means only the machine it runs on can open it. That is on
purpose. **Never put it on the public internet.** To use it from a laptop or phone when it runs on a
server, pick one of these.

> [!CAUTION]
> Do not use `tailscale funnel` for this. Funnel publishes the service to the whole internet.

#### Tailscale (recommended)

A private network between your own devices: no open ports, real HTTPS, and it is free for personal use.

```bash
# on the server
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up
sudo tailscale serve --bg 8080          # gives you https://<server>.<tailnet>.ts.net
tailscale serve status                  # check it; `sudo tailscale serve reset` turns it off
```

Install Tailscale on your phone or laptop, sign in to the same tailnet, and open that address. Because it
is HTTPS, set `DASHBOARD_SECURE_COOKIES=true` (see [Configuration](#configuration)). Tailscale may ask you
to enable HTTPS certificates for your tailnet the first time. On macOS and Windows, install the Tailscale app
and run `tailscale serve --bg 8080` in a terminal.

#### SSH tunnel

```bash
ssh -L 8080:127.0.0.1:8080 you@your-server       # then open http://127.0.0.1:8080
```

No setup needed, and fine for occasional use. Windows 10 and 11 include the same `ssh` command.

#### Other

An HTTPS reverse proxy such as Caddy or nginx in front of `127.0.0.1:8080` also works. Do not bind
`DASHBOARD_BIND` to `0.0.0.0` on a public address without one, and set `DASHBOARD_SECURE_COOKIES=true`.

**First-run safety:** until the admin password exists, the setup page needs the one-time code from the
log, so a stranger who finds the address first can't claim your install. On a server running the service, read
it with `journalctl -u polyfarmer` or `sudo cat /opt/polyfarmer/data/setup.code`.

### Running as a service

On Linux, [`deploy/polyfarmer.service`](deploy/polyfarmer.service) is a hardened systemd unit, with install
steps in its header. `systemctl stop` sends SIGTERM and Polyfarmer cancels its resting orders before it exits;
if a cancel can't be confirmed, it says so in the log.

There is no packaged service for macOS or Windows yet. Run it in a terminal (or `tmux`), or use your own
service manager, and make sure it stops Polyfarmer with Ctrl+C or SIGTERM so the orders get cancelled.

## Configuration

Everything is optional and has a default. [`.env.example`](.env.example) lists every setting with its
default and what it does; copy it to `.env` and uncomment what you want to change. The ones you are most
likely to need:

| Setting | Why you might change it |
| --- | --- |
| `DASHBOARD_BIND` | Use a different port, or listen on a tailnet address. |
| `DASHBOARD_SECURE_COOKIES` | Set to `true` when the dashboard is served over HTTPS. |
| `POLYGON_RPC_URL` | Use your own reliable RPC for the balance and wallet detection. |

Your private key is **not** configured here; it is entered in Settings.

## FAQ and troubleshooting

<details>
<summary><b>The balance shows "—".</b></summary>

The balance is read from the wallet set in Settings, and shows "—" until the first read succeeds. A wallet
switch on a running bot takes effect when Polyfarmer restarts. After a wallet switch it shows "—" until the new
wallet's balance is read, never the old wallet's balance. If it stays empty, set your own `POLYGON_RPC_URL`: the
public endpoints are sometimes rate-limited.
</details>

<details>
<summary><b>I lost the setup code or the password.</b></summary>

Before a password exists, the setup code is printed at startup and saved in `data/setup.code`. If you
forgot the password afterwards, stop Polyfarmer, delete `data/admin.json`, and start it again to set a new
one. Your encrypted wallet and markets are kept.
</details>

<details>
<summary><b>"Address already in use".</b></summary>

Something else is using port 8080. Set `DASHBOARD_BIND=127.0.0.1:8090` (or any free port) in `.env`.
</details>

<details>
<summary><b>The build fails on Windows with "link.exe not found" or a NASM error.</b></summary>

Run the third `winget` command from step 1 of the Windows instructions again, to install the C++ build tools,
then open a new PowerShell window. A NASM error should not happen, because the project is set up to build without
it. If you see one, please open an issue with the full error text.
</details>

<details>
<summary><b>The build fails on Linux with "could not find OpenSSL".</b></summary>

Install the development packages from step 1 of the Linux instructions (`pkg-config` and `libssl-dev` on
Debian and Ubuntu).
</details>

<details>
<summary><b>An order filled. What now?</b></summary>

When a resting bid fills, you own that position and see it under **Positions**. Polyfarmer does not sell or
hedge it: sell it on Polymarket or, once the market has resolved, close it out from **Positions**. That works
with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet, not with a plain wallet (EOA), and only for
current (V2) positions.
</details>

## Project status

Polyfarmer is in **beta**: it works and is tested, but expect rough edges, and settings or screens may change
between releases (see the [changelog](CHANGELOG.md)). Known limits today:

- One wallet at a time. Switching accounts doesn't cancel the old account's orders, so pause or remove your
  markets first, and restart Polyfarmer after saving the new key so it trades with the new wallet.
- Orders you place by hand on an outcome Polyfarmer farms (the Yes or No side it buys, paused and expired farms
  included) are cancelled, at startup and while it runs. The other side of a one-sided farm is not touched.
- Orders follow the best bid, not the midpoint, and a one-sided order earns nothing when the midpoint is
  outside 10 to 90 cents. The dashboard shows your reward weight before you start.
- It runs from source. Prebuilt downloads and Docker images are not available yet.

## Community & Contributing

Support and discussion happen on our **[Discord Server](https://discord.gg/DEsbgyxC3z)**.

Bug reports, ideas, and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first; it
covers setup on Linux, macOS, and Windows, the checks every change must pass, and our PR review process (tagging maintainers on Discord for review). Found a security problem? Please follow [SECURITY.md](SECURITY.md) instead of opening a public issue.

## License and credits

Released under the [GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only). You can run, change and
share Polyfarmer freely, including running it for your own earnings. If you distribute it, or let other people use a
changed version over a network, you must give them its source under the same license. Versions up to and including
v0.2.0 were released under the MIT license, and copies of those stay under MIT.

The dashboard uses [htmx](https://htmx.org) and the
[Geist](https://github.com/vercel/geist-font) fonts; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
Trading goes through the official [Polymarket Rust SDK](https://github.com/Polymarket/rs-clob-client-v2).
Polyfarmer is an independent project and is not affiliated with or endorsed by Polymarket.
