# Contributing to Polyfarmer

Thanks for helping. Polyfarmer trades real money, so the bar for changes is "easy to review and
hard to get wrong". This page tells you how to get set up and what a good contribution looks like.

## Community, Support and Questions

- **Discord Server:** All active developer discussion, real-time support, and questions happen on our **[Discord Server (https://discord.gg/DEsbgyxC3z)](https://discord.gg/DEsbgyxC3z)**.
- **Bugs:** Open an [issue](https://github.com/Vayz0001/polyfarmer/issues/new/choose) using the bug report form. It asks for your operating system, how you run Polyfarmer, the version or commit, and the relevant log lines. **Remove private keys, setup codes, wallet addresses you want to keep private, and session cookies from anything you paste.**
- **Ideas and feature requests:** Use the feature request form and describe the problem first; a solution can come after.
- **Questions:** Search the [FAQ in the README](README.md#faq-and-troubleshooting) and ask in the `#support` or `#dev` channel on [Discord](https://discord.gg/DEsbgyxC3z).
- **Security problems:** Never in public. See [SECURITY.md](SECURITY.md).
## Before you start

- **Security problems:** do not open a public issue. Follow [SECURITY.md](SECURITY.md).
- **Find or open an issue first:** To avoid duplicate work, check existing issues before starting. Comment on an issue to claim it before opening a PR.
- **One issue per contributor:** Please claim only one issue at a time. If an assigned issue has no activity or draft PR within 7 days, it will be unassigned for others.
- **New features, and anything that changes trading behaviour** (how orders are priced, when they
  are placed, cancelled or replaced, what counts as protection): please **open an issue and agree
  the approach first**. Those changes move money, so they are discussed before they are written.
- **Hacktoberfest & quality standards:** We welcome open-source contributors! To keep review overhead manageable, PRs that only fix trivial typos in markdown, reorder imports, or submit unverified mass-refactorings will be marked `invalid`/`spam`. Every code change must add or update tests.
- Never include a private key, token, or `.env` in a commit, an issue, or a log you paste.
## Setting up

Polyfarmer builds on Linux, macOS and Windows. Install the toolchain for your system by following the
[Install section of the README](README.md#install) (Rust via [rustup](https://rustup.rs), plus the C/C++
build tools for your OS), then:

```bash
git clone https://github.com/Vayz0001/polyfarmer.git
cd polyfarmer
cargo test                           # unit and integration tests; no network or wallet needed
DEMO=1 cargo run --example serve     # dashboard with fake orders; password: demo-password
```

On Windows PowerShell, set the demo variable first: `$env:DEMO = "1"`. The build needs no extra setup; the
project's `.cargo/config.toml` already lets it work without NASM.

The demo mode shows real Polymarket reward markets and order books but trades nothing, so it is the right way
to work on the dashboard without a wallet. If you fork the repository, enable GitHub Actions on your fork so
the same checks run on your branch.

## Checks that must pass

Run `./check` before you push. It is the one command that decides "passes": CI runs the same script.
It runs steps 1 to 3 below, then `shellcheck` and the `gitleaks` secret scan (each skipped with a note if
it isn't installed), and `cargo deny check` if cargo-deny is installed (CI runs it as a separate job).
Step 4 is part of step 3. To run the steps one by one:

```bash
# 1. Rust code formatting
cargo fmt --all --check

# 2. Rust Clippy lints (zero warnings allowed)
cargo clippy --all-targets --locked -- -D warnings

# 3. Unit and integration tests
cargo test --locked

# 4. End-to-end live TCP server & quoter tests
cargo test --test e2e --locked

# 5. Dependency policy & license audit
cargo deny check
```

`cargo fmt --all` fixes formatting for you (settings are in `rustfmt.toml`). `Cargo.lock` is
committed; commit it with any dependency change. Cargo won't pick a crate version published less than
7 days ago (`.cargo/config.toml`, Rust 1.100 or newer).

## How the code is laid out

| Path | What lives there |
| --- | --- |
| `src/engine/` | The trading engine: order book, quoting rules, order placement and cancellation, WebSocket feed, heartbeat |
| `src/rewards/` | Polymarket reward data: market lookup, scoring maths, positions, payouts, rewards rank |
| `src/web/` | The dashboard: routes, authentication, sessions, security headers, input validation |
| `templates/`, `assets/` | Askama HTML templates, CSS and the small JavaScript files (htmx is vendored) |
| `src/creds.rs`, `src/fsutil.rs`, `src/storage.rs` | Encrypted credentials and owner-only, atomic file writes |
| `src/wallet_detect.rs` | On-chain detection of your Polymarket wallet and its balance |
| `tests/web.rs` | Integration tests that drive the whole router in memory |
| `deploy/` | The systemd unit |
| `site/` | The website, [polyfarmer.xyz](https://polyfarmer.xyz): plain HTML, CSS and JavaScript, no build step |

## Writing a change

- **Keep it small and focused.** One topic per pull request, with the reason in the description.
  Avoid drive-by reformatting; the codebase is already formatted.
- **Add tests.** Logic gets a unit test next to the code; anything that touches routes, login,
  sessions or headers gets an integration test in `tests/web.rs`. A bug fix should come with a test
  that fails without the fix.
- **Match the surrounding code:** naming, comment density and idiom. Comments explain *why*, not
  what.
- **Handle input defensively.** User-supplied values go through the validated parsers in
  `src/web/input.rs`, which bound everything; a handler must never panic on bad input.
- **Keep all three platforms working.** CI builds and tests on Linux, macOS and Windows. Anything specific to
  one system (file modes, signals, `libc`) belongs behind `#[cfg(unix)]` with a sensible fallback for the
  others, as `src/fsutil.rs` and `src/app.rs` do.
- **Treat secrets carefully.** Key material goes in `Zeroizing` wrappers, files are written with
  `fsutil` (owner-only, atomic), and nothing secret is logged or rendered into a page.
- **Browser code must respect the CSP.** The Content-Security-Policy forbids inline scripts and
  `eval`; there is a test (`templates_are_csp_clean`) that fails if a template adds one.
- **UI changes:** include a screenshot in the pull request.
- **Docs:** if you change a setting, a command or the install steps, update the README (and `.env.example`,
  `CHANGELOG.md` under "Unreleased") in the same pull request. Screenshots in `docs/screenshots` come from
  demo mode.
- **Dependencies:** add one only when it earns its place, and say why in the pull request.
  `alloy` and `polymarket_client_sdk_v2` majors move together because we share the SDK's `alloy`;
  do not bump either major on its own. `reqwest` is not pinned by the SDK: ours is 0.12, the SDK's
  is 0.13, and the binary carries both. Moving ours to 0.13 is a separate change that needs the
  owner's approval. Any new license or advisory has to pass `cargo deny check`.
- **Settings:** if you add an environment variable, document it in `.env.example`; a test fails
  otherwise.

## Git branch and commit conventions

Use descriptive branch names:
- `feat/short-description` for new features or capabilities
- `fix/short-description` for bug fixes
- `docs/short-description` for documentation improvements
- `test/short-description` for test harness enhancements

Commit messages follow the Conventional Commits format (`type: Imperative description`):
```
feat: add automated E2E daemon lifecycle test suite
fix: prevent race condition in order replacement depth check
docs: add Hacktoberfest contribution guidelines
```

1. Fork, create a branch, make your change, and run the checks above.
2. Open the pull request against `main` and describe what and why, how you tested it, and anything a reviewer should look at closely (especially security or trading behaviour).
3. **Tag Maintainers on Discord:** After submitting your PR, post the link in our **[Discord Server (https://discord.gg/DEsbgyxC3z)](https://discord.gg/DEsbgyxC3z)** in the `#pr-reviews` / `#dev` channel and tag the maintainers so it is queued for review.
4. Be ready for review feedback. Small, clear pull requests are merged faster.

## The website

`site/` is the project website. It is plain files with no build step and no dependencies: preview it with
any static file server (for example `python3 -m http.server -d site 8000`). Vercel deploys it from `main`
whenever something under `site/` changes, using `site/vercel.json` for the security headers. Keep it free of
third-party scripts, fonts and trackers, keep the strict Content-Security-Policy, and make every animation
respect `prefers-reduced-motion`. The demo on the page is simulated and must stay clearly labelled as such.

## Releasing (maintainers)

Users install tagged releases; `main` is the development line.

1. In a pull request: move the "Unreleased" entries in `CHANGELOG.md` under the new version and date, set
   `version` in `Cargo.toml`, and change the three `git clone --branch vX.Y.Z` lines in the README's Install
   section to the new tag. On the website (`site/index.html`), change the hero badge (its release link and
   version) and the three `git clone` lines too. `tests/docs.rs` fails until all of them match `Cargo.toml`.
2. Merge it, wait for the checks on `main`, then on GitHub go to **Releases → Draft a new release**, create the
   tag `vX.Y.Z` on `main`, and publish it (as a pre-release while the version is 0.x).

By contributing you agree that your work is released under the project's license, the [GNU AGPL v3.0](LICENSE)
(AGPL-3.0-only).
