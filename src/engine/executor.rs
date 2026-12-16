use alloy::primitives::{Address, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::Signer as _;
use chrono::NaiveDate;
use eyre::Result;
use futures_util::stream::{FuturesUnordered, StreamExt};
use polymarket_client_sdk_v2::auth::state::{Authenticated, Unauthenticated};
use polymarket_client_sdk_v2::auth::Normal;
use polymarket_client_sdk_v2::clob::types::request::UserRewardsEarningRequest;
use polymarket_client_sdk_v2::clob::types::response::{OpenOrderResponse, UserRewardsEarningResponse};
use polymarket_client_sdk_v2::clob::types::{OrderStatusType, SignatureType, TickSize};
use polymarket_client_sdk_v2::clob::{Client, Config as ClobConfig};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::engine::order_asset::{self, OrderAsset};
use crate::engine::placer::{Bulk, Fate, OrderApi};
use crate::sync_ext::LockExt as _;

const CLOB_URL: &str = "https://clob.polymarket.com";
const POLYGON_CHAIN_ID: u64 = 137;
const TERMINAL_CURSOR: &str = "LTE="; // base64("-1") — signals end of pagination
const RETRY_ATTEMPTS: u32 = 3;
// The retry loops below make at least one attempt, so `last_err` is always set when they give up.
const _: () = assert!(RETRY_ATTEMPTS >= 1);

// Time limits on calls to Polymarket. The SDK's HTTP client has none, so a
// stalled call would otherwise wedge the heartbeat, a placement or a cancel.
// Each retry attempt gets its own limit. A timeout's message says "timed out",
// which the placer treats as an outage (placer::is_transient), not a rejection.
const HEARTBEAT_LIMIT: Duration = Duration::from_secs(5);
const CANCEL_LIMIT: Duration = Duration::from_secs(10);
const LIST_LIMIT: Duration = Duration::from_secs(10);
/// Also how long shutdown waits for a placement still out (`app::SHUTDOWN_SETTLE`).
pub(crate) const PLACE_LIMIT: Duration = Duration::from_secs(15);
const READ_LIMIT: Duration = Duration::from_secs(10);
const REWARDS_LIMIT: Duration = Duration::from_secs(20);
const SIGN_IN_LIMIT: Duration = Duration::from_secs(30);

/// Run one call to Polymarket with a time limit.
async fn bounded<T, E, F>(what: &str, limit: Duration, call: F) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: Into<eyre::Report>,
{
    match tokio::time::timeout(limit, call).await {
        Ok(r) => r.map_err(Into::into),
        Err(_) => Err(eyre::eyre!("{what} timed out after {}s", limit.as_secs())),
    }
}
const RETRY_BASE_MS: u64 = 200;

/// Our token ids are decimal strings; the SDK takes a typed U256.
fn parse_token(token_id: &str) -> Result<U256> {
    U256::from_str(token_id).map_err(|e| eyre::eyre!("invalid token_id {token_id}: {e}"))
}

type AuthClient = Client<Authenticated<Normal>>;

pub struct Executor {
    pub client: AuthClient,
    pub signer: PrivateKeySigner,
    /// The Polymarket wallet orders are made by (and the CLOB's balance is
    /// read for): the funder, or the signer's own address for an EOA wallet.
    wallet: Address,
    /// How orders are signed for `wallet`, which says what kind of wallet it is (see [`Executor::new`]).
    signature_type: SignatureType,
    /// For the one CLOB read the SDK doesn't offer: a market's version.
    http: reqwest::Client,
    /// Each token's market (its condition id), once learned.
    markets: order_asset::Learned<B256>,
    /// Whether each token's market takes token or position orders, once learned.
    assets: order_asset::Learned<OrderAsset>,
    /// Reads a token's tick for [`Executor::refresh_tick`] past `client`'s
    /// cache, by the order library's own request. Nothing else uses it.
    tick_reader: Client<Unauthenticated>,
    /// Keeps the reads of each token's cached tick apart from its refreshes.
    ticks: TickGate,
}

/// Keeps the reads of a token's tick from the order library's cache (a tick
/// check, or an order being built) apart from a refresh of that tick.
///
/// The library can only clear its caches for every token at once, so a
/// refresh reads one token's tick past the cache and then sets it there.
/// Until then the cached tick is in doubt. Reads and refresh starts happen
/// under one lock, so they fall in one order:
/// - A read starts only while no refresh of its token is out. It reads what
///   the last refresh set or, when that one failed, Polymarket: a refresh
///   that ends without a tick clears every cache, as all refreshes once did.
/// - A refresh marks its token as it starts, then reads Polymarket once the
///   reads already in progress are done, so a tick one of them is fetching
///   can't land in the cache after the one the refresh sets.
/// - A read in progress when a refresh starts is void
///   ([`TickGate::current`]): the tick is read again, the order built again.
///
/// Reads of other tokens never wait.
#[derive(Default)]
struct TickGate {
    tokens: std::sync::Mutex<HashMap<U256, TickState>>,
    /// Woken as a refresh ends, and as the last read a refresh waits on ends.
    changed: tokio::sync::Notify,
}

/// One token's reads and refreshes. A token with none in progress and no
/// refresh ever started has no entry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TickState {
    /// Refreshes started on the token so far: kept for the life of the
    /// process once one has, so a read can tell whether one started since
    /// it began.
    started: u64,
    /// Refreshes not yet ended.
    out: usize,
    /// Reads in progress.
    reading: usize,
}

/// What a read saw as it began, for [`TickGate::current`].
#[derive(Debug, Clone, Copy)]
struct TickSeen {
    token: U256,
    started: u64,
}

/// A read of a token's cached tick in progress. Dropping it ends the read.
struct TickRead<'a> {
    gate: &'a TickGate,
    seen: TickSeen,
}

/// A refresh of a token's tick, out. Dropping it ends the refresh, however
/// it ends (its tick set, failed, timed out or its call dropped). Without a
/// tick set, every cache is cleared first, so no read after it can find the
/// old tick.
struct TickRefresh<'a> {
    gate: &'a TickGate,
    client: &'a AuthClient,
    token: U256,
    settled: bool,
}

impl TickGate {
    /// Begin a read of `token`'s cached tick, once no refresh of it is out.
    async fn read(&self, token: U256) -> TickRead<'_> {
        let started = self
            .when(token, |state| {
                (state.out == 0).then(|| {
                    state.reading += 1;
                    state.started
                })
            })
            .await;
        TickRead { gate: self, seen: TickSeen { token, started } }
    }

    /// Whether no refresh of the token started since the read that saw
    /// `seen` began. When one did, what that read found may be the old tick.
    fn current(&self, seen: TickSeen) -> bool {
        self.tokens.lock_or_recover().get(&seen.token).map_or(0, |state| state.started) == seen.started
    }

    /// Put `token`'s cached tick in doubt until the returned refresh ends.
    fn start_refresh<'a>(&'a self, client: &'a AuthClient, token: U256) -> TickRefresh<'a> {
        let mut tokens = self.tokens.lock_or_recover();
        let state = tokens.entry(token).or_default();
        state.started += 1;
        state.out += 1;
        TickRefresh { gate: self, client, token, settled: false }
    }

    /// Wait until no read of `token` is in progress.
    async fn reads_done(&self, token: U256) {
        self.when(token, |state| (state.reading == 0).then_some(())).await;
    }

    /// What `ready` returns for `token`'s state once it returns something,
    /// tried now and after each change.
    async fn when<T>(&self, token: U256, mut ready: impl FnMut(&mut TickState) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            let mut changed = std::pin::pin!(changed);
            // Registered before the state is looked at, so a change between
            // the two still wakes it.
            changed.as_mut().enable();
            {
                let mut tokens = self.tokens.lock_or_recover();
                if let Some(value) = ready(tokens.entry(token).or_default()) {
                    return value;
                }
            }
            changed.await;
        }
    }
}

impl TickRead<'_> {
    /// End the read; what it saw as it began.
    fn end(self) -> TickSeen {
        self.seen
    }
}

impl Drop for TickRead<'_> {
    fn drop(&mut self) {
        let token = self.seen.token;
        let refresh_waits = {
            let mut tokens = self.gate.tokens.lock_or_recover();
            let Some(state) = tokens.get_mut(&token) else {
                return;
            };
            state.reading = state.reading.saturating_sub(1);
            let waits = state.reading == 0 && state.out > 0;
            if *state == TickState::default() {
                tokens.remove(&token);
            }
            waits
        };
        if refresh_waits {
            self.gate.changed.notify_waiters();
        }
    }
}

impl TickRefresh<'_> {
    /// Set the tick just read from Polymarket in the order library's cache,
    /// ending the refresh.
    fn settle(mut self, tick: TickSize) {
        self.client.set_tick_size(self.token, tick);
        self.settled = true;
    }
}

impl Drop for TickRefresh<'_> {
    fn drop(&mut self) {
        // Before the token's reads may start again.
        if !self.settled {
            self.client.invalidate_internal_caches();
        }
        if let Some(state) = self.gate.tokens.lock_or_recover().get_mut(&self.token) {
            state.out = state.out.saturating_sub(1);
        }
        self.gate.changed.notify_waiters();
    }
}

impl Executor {
    /// Authenticate with the Polymarket V2 CLOB using decrypted wallet creds.
    ///
    /// The order's `signatureType` must match how the funder wallet was created,
    /// or the CLOB rejects it. We pick it from the funder address:
    ///   * `funder == EOA`            → `Eoa` (trade directly, no funder)
    ///   * on-chain Deposit Wallet    → `Poly1271` (EIP-1271 / ERC-7739; the
    ///     current Polymarket default, handled natively by SDK >= 0.7)
    ///   * derived Magic/proxy wallet → `Proxy`
    ///   * otherwise                  → `GnosisSafe` (browser-wallet Safe)
    ///
    /// `rpc_url` is the Polygon RPC used only to classify the funder (one
    /// `eth_call`); `None` uses the public fallback list.
    pub async fn new(private_key: &str, proxy_wallet: Address, rpc_url: Option<&str>) -> Result<Self> {
        use polymarket_client_sdk_v2::{derive_proxy_wallet, POLYGON};

        let signer: PrivateKeySigner = private_key.parse()?;
        let signer = signer.with_chain_id(Some(POLYGON_CHAIN_ID));
        let eoa = signer.address();
        info!("Signer address: {eoa}");

        let sig_type = if proxy_wallet == eoa {
            SignatureType::Eoa
        } else {
            // Never guess: the wrong signature type gets every order rejected
            // for the whole session. If Polygon can't be asked, fail this start;
            // the engine retries it shortly.
            let deposit = crate::wallet_detect::deposit_wallet_check(proxy_wallet, rpc_url).await.map_err(|e| {
                eyre::eyre!(
                    "couldn't check your Polymarket wallet's type on Polygon ({e}). Orders signed with the wrong \
                     type would all be rejected, so the engine retries shortly. A reliable POLYGON_RPC_URL avoids this."
                )
            })?;
            if deposit {
                SignatureType::Poly1271
            } else if Some(proxy_wallet) == derive_proxy_wallet(eoa, POLYGON) {
                SignatureType::Proxy
            } else {
                SignatureType::GnosisSafe
            }
        };
        info!("Order maker {proxy_wallet} → signatureType {sig_type:?}");
        Self::sign_in(CLOB_URL, signer, sig_type, proxy_wallet).await
    }

    /// Sign in to the CLOB at `host` as `signer`, with orders made by
    /// `proxy_wallet` under `sig_type` (see [`Executor::new`]).
    async fn sign_in(
        host: &str,
        signer: PrivateKeySigner,
        sig_type: SignatureType,
        proxy_wallet: Address,
    ) -> Result<Self> {
        // A funder with an EOA signature type is rejected by the SDK, so an EOA
        // wallet trades directly (no funder); every managed wallet funds via the
        // proxy / safe / deposit-wallet flow.
        let auth = Client::new(host, ClobConfig::default())?.authentication_builder(&signer);
        let auth = match sig_type {
            SignatureType::Eoa => auth.signature_type(SignatureType::Eoa),
            other => auth.funder(proxy_wallet).signature_type(other),
        };
        let client = bounded("signing in to Polymarket", SIGN_IN_LIMIT, auth.authenticate()).await?;
        let http = reqwest::Client::builder().build()?;
        let tick_reader = Client::new(host, ClobConfig::default())?;

        info!("Authenticated with Polymarket CLOB ({sig_type:?})");
        Ok(Self {
            client,
            signer,
            wallet: proxy_wallet,
            signature_type: sig_type,
            http,
            markets: order_asset::Learned::default(),
            assets: order_asset::Learned::default(),
            tick_reader,
            ticks: TickGate::default(),
        })
    }

    /// Compute share quantity from a USD order size and a price.
    /// Returns an error if price is zero or negative to prevent division by zero / nonsensical orders,
    /// and if the size is too large to divide by the price (markets.json sets no upper limit on it).
    pub fn shares_from_usd(order_size_usd: Decimal, price: Decimal) -> Result<Decimal> {
        if price <= Decimal::ZERO {
            eyre::bail!("Cannot compute shares: price is {} (must be > 0)", price);
        }
        let Some(shares) = order_size_usd.checked_div(price) else {
            eyre::bail!("Cannot compute shares: order size ${order_size_usd} is too large to size at price {price}");
        };
        Ok(shares.round_dp(2))
    }

    /// Tick size the order library validates prices against. The SDK caches it
    /// per token for the life of the process, so it can be stale. Never the
    /// tick a refresh holds in doubt ([`TickGate`]): read once no refresh of
    /// the token is out, and again if one started meanwhile.
    pub async fn sdk_tick(&self, token_id: &str) -> Result<Decimal> {
        let token = parse_token(token_id)?;
        bounded("reading the tick size", READ_LIMIT, async {
            loop {
                let read = self.ticks.read(token).await;
                let tick = self.client.tick_size(token).await?.minimum_tick_size;
                if self.ticks.current(read.end()) {
                    return Ok::<_, eyre::Report>(tick.as_decimal());
                }
            }
        })
        .await
    }

    /// Read the current tick size from Polymarket and set it in the order
    /// library's cache, for this token only. The library can only clear its
    /// caches for every token at once, which made every other market's next
    /// order read its tick and neg-risk flag again, so the tick is read past
    /// the cache instead. Until it is set the token's cached tick is in
    /// doubt: no read of it starts, and one in progress is void
    /// ([`TickGate`]). A refresh that ends without a tick (failed, timed out
    /// or dropped) clears every cache, as before, so the old tick is never
    /// read again.
    pub async fn refresh_tick(&self, token_id: &str) -> Result<Decimal> {
        let token = parse_token(token_id)?;
        let refresh = self.ticks.start_refresh(&self.client, token);
        // Reads in progress began before the doubt. None lasts longer than
        // an order's build, within PLACE_LIMIT.
        let reads_done = async {
            self.ticks.reads_done(token).await;
            Ok::<_, eyre::Report>(())
        };
        bounded("waiting for the token's tick reads", PLACE_LIMIT, reads_done).await?;
        // Only refreshes use the reader. Its cache is cleared first, so it
        // asks Polymarket.
        self.tick_reader.invalidate_internal_caches();
        let tick =
            bounded("reading the tick size", READ_LIMIT, self.tick_reader.tick_size(token)).await?.minimum_tick_size;
        refresh.settle(tick);
        Ok(tick.as_decimal())
    }

    /// Tell the order library about a tick size we learned elsewhere (the
    /// market WebSocket). Only Polymarket's known tick sizes are accepted.
    pub fn set_tick(&self, token_id: &str, tick: Decimal) -> Result<()> {
        let token = parse_token(token_id)?;
        let tick = TickSize::try_from(tick).map_err(|e| eyre::eyre!("unknown tick size {tick}: {e}"))?;
        self.client.set_tick_size(token, tick);
        Ok(())
    }

    /// Place a resting GTC BUY order. Returns the order ID.
    /// Price must already be snapped to tick size before calling.
    pub async fn place_buy_order(&self, token_id: &str, price: Decimal, size: Decimal) -> Result<String> {
        use polymarket_client_sdk_v2::clob::types::Side;

        let token_id_u256 = parse_token(token_id)?;
        // A position's order is signed for Exchange V3, a token's for V2. The
        // placer learned which before its last check (`learn_asset`). Nothing
        // is read after that check, so a kind forgotten since (the cache
        // started over) sends nothing: the placer backs off and learns it again.
        let kind = self.assets.get(token_id_u256).ok_or_else(|| {
            eyre::eyre!("{}: the market's kind was forgotten before the order was sent", order_asset::LOOKUP_FAILED)
        })?;
        // The SDK compares decimal places, not value: 0.210 fails on a 0.01
        // tick although it is 0.21. Drop trailing zeros first.
        let price = price.normalize();

        // One limit over building (may read market info), signing and
        // posting: shutdown waits that long for a placement still out.
        let response = bounded("placing the order", PLACE_LIMIT, async {
            let signed = loop {
                // The builder checks the price against the cached tick: never
                // one a refresh holds in doubt ([`TickGate`]).
                let read = self.ticks.read(token_id_u256).await;
                let order = match kind {
                    OrderAsset::Token => self.client.limit_order().token_id(token_id_u256),
                    OrderAsset::Position => self.client.limit_order().position_id(token_id_u256),
                };
                let order = order.price(price).size(size).side(Side::Buy).build().await?;
                let seen = read.end();
                let signed = self.client.sign(&self.signer, order).await?;
                if self.ticks.current(seen) {
                    break signed;
                }
                let short = token_id.get(..8).unwrap_or(token_id);
                info!("Token {short}…: its tick was refreshed while its order was built; building it again");
            };
            Ok::<_, eyre::Report>(self.client.post_order(signed).await?)
        })
        .await?;
        let order_id = accepted_order_id(response.success, &response.order_id, response.error_msg.as_deref())?;

        info!("Order placed: {} @ {} size {}", order_id, price, size);
        Ok(order_id)
    }

    /// Learn whether `token_id`'s market takes token or position orders, so
    /// the placement that follows signs its order for the right exchange.
    /// Read once per token; see [`Executor::order_asset`].
    pub async fn learn_asset(&self, token_id: &str) -> Result<()> {
        self.order_asset(parse_token(token_id)?).await.map(|_| ())
    }

    /// Whether `token`'s market takes token or position orders: learned once
    /// per token, from its market's version on the CLOB, both reads within
    /// one [`READ_LIMIT`]. When that can't be learned the error starts with
    /// [`order_asset::LOOKUP_FAILED`], which the placer counts as an outage.
    async fn order_asset(&self, token: U256) -> Result<OrderAsset> {
        if let Some(kind) = self.assets.get(token) {
            return Ok(kind);
        }
        let read = async {
            let market = self.market_of(token).await?;
            order_asset::read(&self.http, self.client.host().as_str(), market).await
        };
        let kind = match bounded("reading the market's version", READ_LIMIT, read).await {
            Ok(kind) => kind,
            Err(e) => {
                // Nothing of a failed lookup is kept, the token's market
                // included: the next attempt, after the placer's wait, starts
                // again from the token rather than from a market id
                // Polymarket couldn't describe.
                self.markets.forget(token);
                return Err(eyre::eyre!("{}: {e}", order_asset::LOOKUP_FAILED));
            }
        };
        info!("Token {}…: its market takes {kind:?} orders", token.to_string().get(..8).unwrap_or_default());
        self.assets.keep(token, kind);
        Ok(kind)
    }

    /// The condition id of `token`'s market (`GET /markets-by-token/{token}`),
    /// for both its orders' kind and the listing of its open orders. Kept
    /// once a lookup succeeds; two callers that miss at the same moment
    /// both ask. The caller bounds it in time.
    async fn market_of(&self, token: U256) -> Result<B256> {
        if let Some(market) = self.markets.get(token) {
            return Ok(market);
        }
        let market = self.client.market_by_token(token).await?.condition_id;
        self.markets.keep(token, market);
        Ok(market)
    }

    /// Cancel a single order by ID.
    /// Retries up to RETRY_ATTEMPTS times on transient errors (cancel is idempotent).
    /// Returns `Gone` or `Filled` once confirmed off the book, `Open` otherwise
    /// (logs reason if available).
    pub async fn cancel_order(&self, order_id: &str) -> Result<Fate> {
        let mut last_err = None;
        for attempt in 1..=RETRY_ATTEMPTS {
            // Use the bulk endpoint — the singular DELETE /order endpoint returns
            // "can't be found" even for live orders (confirmed Polymarket bug).
            // The bulk endpoint (DELETE /orders) works correctly.
            match bounded("cancelling the order", CANCEL_LIMIT, self.client.cancel_orders(&[order_id])).await {
                Ok(response) => {
                    let id_lower = order_id.to_lowercase();
                    let cancelled = response.canceled.iter().any(|id| id.to_lowercase() == id_lower);
                    if cancelled {
                        return Ok(Fate::Gone);
                    }

                    // Look for the order ID as the key (normal Polymarket response).
                    let keyed_reason = response.not_canceled.get(order_id).or_else(|| {
                        response.not_canceled.iter().find(|(k, _)| k.to_lowercase() == id_lower).map(|(_, v)| v)
                    });

                    if let Some(reason) = keyed_reason {
                        let fate = refusal_fate(reason);
                        if fate == Fate::Open {
                            warn!("Order {} NOT cancelled — reason: {}", order_id, reason);
                        } else {
                            info!("Order {} already gone ({})", order_id, reason);
                        }
                        return Ok(fate);
                    }

                    // Ambiguous response — Polymarket sometimes returns not_canceled
                    // with an empty-string key ("can't be found") even for orders that are
                    // still active on the CLOB. Do NOT treat as confirmed cancel here.
                    // Callers that need certainty should use cancel_order_verified().
                    warn!(
                        "Order {} status unclear — canceled={:?} not_canceled={:?}",
                        order_id, response.canceled, response.not_canceled
                    );
                    return Ok(Fate::Open);
                }
                Err(e) => {
                    warn!("cancel_order attempt {}/{}: {}", attempt, RETRY_ATTEMPTS, e);
                    last_err = Some(e);
                    if attempt < RETRY_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(RETRY_BASE_MS * attempt as u64)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| eyre::eyre!("no attempt was made")))
    }

    /// Cancel an order and verify the result via GET /order when the cancel
    /// response is ambiguous (i.e. cancel_order returned `Open`).
    ///
    /// Returns:
    ///   Ok(Gone)   — order confirmed off the CLOB: cancelled, or GET /order
    ///                says it doesn't exist (404) or is CANCELED
    ///   Ok(Filled) — order confirmed off the CLOB because it filled: GET
    ///                /order says MATCHED
    ///   Ok(Open)   — GET /order shows it still resting and a second cancel
    ///                didn't confirm either
    ///   Err(_)     — couldn't tell (network / API failure, including a failed
    ///                GET /order)
    ///
    /// Only an order off the CLOB frees a leg: anything else leaves it
    /// Cancelling and the engine's 30s timer retries, so an order that may
    /// still rest is never forgotten (which could leave two orders up, or one
    /// up on a paused leg).
    pub async fn cancel_order_verified(&self, order_id: &str) -> Result<Fate> {
        let first = self.cancel_order(order_id).await?;
        if first != Fate::Open {
            return Ok(first);
        }
        info!("cancel_order ambiguous for {} — verifying via GET /order", order_id);
        let looked = match tokio::time::timeout(CANCEL_LIMIT, self.client.order(order_id)).await {
            Ok(r) => r,
            Err(_) => return Err(eyre::eyre!("checking order {order_id} timed out after {}s", CANCEL_LIMIT.as_secs())),
        };
        match looked {
            Err(e) if is_not_found(&e) => {
                info!("Order {} confirmed gone via GET /order", order_id);
                Ok(Fate::Gone)
            }
            Err(e) => Err(eyre::eyre!("could not check order {order_id} after an unclear cancel: {e}")),
            Ok(o) if is_off_book(&o.status) => {
                info!("Order {} already off the book ({:?})", order_id, o.status);
                Ok(status_fate(&o.status))
            }
            Ok(o) => {
                warn!("Order {} still {:?} per GET /order — retrying cancel", order_id, o.status);
                match self.cancel_order(order_id).await {
                    Ok(Fate::Open) => {
                        // Possibly mid-match (Polymarket can answer "can't be found" while the
                        // record still says live). Not treated as gone: the timer retries, and
                        // a later GET shows it MATCHED or not found.
                        warn!("Order {} still resting after two cancel attempts — will retry", order_id);
                        Ok(Fate::Open)
                    }
                    other => other,
                }
            }
        }
    }

    /// Look an order up via GET /order, without cancelling it. `Gone` or
    /// `Filled` once it is off the CLOB by the same rule as
    /// `cancel_order_verified`: MATCHED / CANCELED, or no such order (404).
    /// `Open` while it rests. `Err` when that couldn't be established. One
    /// call, not retried: the order check that asks runs again on the next
    /// timer tick.
    pub async fn order_gone(&self, order_id: &str) -> Result<Fate> {
        Ok(self.look_up(order_id).await?.map_or(Fate::Gone, |o| status_fate(&o.status)))
    }

    /// The fills of order `order_id` so far, by GET /order: the trades
    /// Polymarket lists for it (`associate_trades`, maybe none) and the
    /// amount matched, once it is MATCHED or some of it matched
    /// (`size_matched`). That shows a partial fill while the rest still rests
    /// or after it was cancelled, where [`Executor::order_gone`] says only
    /// resting or cancelled. `None` while nothing of it matched, or for no
    /// such order (404). One call, not retried.
    pub async fn order_fills(&self, order_id: &str) -> Result<Option<(Vec<String>, Decimal)>> {
        let order = self.look_up(order_id).await?;
        Ok(order
            .filter(|o| o.size_matched > Decimal::ZERO || status_fate(&o.status) == Fate::Filled)
            .map(|o| (o.associate_trades, o.size_matched)))
    }

    /// GET /order, bounded: `None` when there is no such order (404).
    async fn look_up(&self, order_id: &str) -> Result<Option<OpenOrderResponse>> {
        let looked = match tokio::time::timeout(READ_LIMIT, self.client.order(order_id)).await {
            Ok(r) => r,
            Err(_) => return Err(eyre::eyre!("looking up order {order_id} timed out after {}s", READ_LIMIT.as_secs())),
        };
        match looked {
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(eyre::eyre!("could not look up order {order_id}: {e}")),
            Ok(o) => Ok(Some(o)),
        }
    }

    /// Cancel a specific list of order IDs (bot-managed orders only).
    /// Uses the bulk SDK endpoint — one API call for all IDs. Retries on transient errors.
    ///
    /// Returns the IDs that are **still open** (see [`still_open`]): callers must
    /// only treat the others as gone, or the bot would place over orders that are
    /// still resting. Of the others, those that filled are named too
    /// ([`bulk_answer`]).
    pub async fn cancel_orders(&self, order_ids: &[String]) -> Result<Bulk> {
        if order_ids.is_empty() {
            info!("cancel_orders: nothing to cancel");
            return Ok(Bulk::default());
        }
        info!("cancel_orders: cancelling {} orders", order_ids.len());
        let ids_ref: Vec<&str> = order_ids.iter().map(|s| s.as_str()).collect();
        let mut last_err = None;
        for attempt in 1..=RETRY_ATTEMPTS {
            match bounded("cancelling orders", CANCEL_LIMIT, self.client.cancel_orders(&ids_ref)).await {
                Ok(response) => {
                    for id in &response.canceled {
                        info!("Cancelled order {}", id);
                    }
                    for (id, reason) in &response.not_canceled {
                        if already_gone(reason) {
                            info!("Order {} already gone ({})", id, reason);
                        } else {
                            warn!("Order {} NOT cancelled — reason: {}", id, reason);
                        }
                    }
                    return Ok(bulk_answer(order_ids, &response.canceled, &response.not_canceled));
                }
                Err(e) => {
                    warn!("cancel_orders attempt {}/{}: {}", attempt, RETRY_ATTEMPTS, e);
                    last_err = Some(e);
                    if attempt < RETRY_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(RETRY_BASE_MS * attempt as u64)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| eyre::eyre!("no attempt was made")))
    }

    /// Fetch all open order IDs for a single token_id, handling pagination.
    /// Retries each page fetch on transient errors. Polymarket lists a
    /// token's orders only when told its market too (from December 14, 2026
    /// it refuses the token alone), so the market is looked up first
    /// ([`Executor::market_of`]). If that fails the listing fails, and
    /// nothing is listed.
    pub async fn fetch_open_order_ids(&self, token_id: &str) -> Result<Vec<String>> {
        use polymarket_client_sdk_v2::clob::types::request::OrdersRequest;
        let asset_id = U256::from_str(token_id).map_err(|e| eyre::eyre!("invalid token_id {token_id}: {e}"))?;
        let market = bounded("the lookup", READ_LIMIT, self.market_of(asset_id))
            .await
            .map_err(|e| eyre::eyre!("couldn't find the token's market: {e}"))?;
        let req = OrdersRequest::builder().market(market).asset_id(asset_id).build();
        let mut ids = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let mut last_err = None;
            let page = 'retry: {
                for attempt in 1..=RETRY_ATTEMPTS {
                    match bounded("listing open orders", LIST_LIMIT, self.client.orders(&req, cursor.clone())).await {
                        Ok(p) => break 'retry p,
                        Err(e) => {
                            warn!("orders() attempt {}/{}: {}", attempt, RETRY_ATTEMPTS, e);
                            last_err = Some(e);
                            if attempt < RETRY_ATTEMPTS {
                                tokio::time::sleep(Duration::from_millis(RETRY_BASE_MS * attempt as u64)).await;
                            }
                        }
                    }
                }
                return Err(eyre::eyre!("{}", last_err.unwrap_or_else(|| eyre::eyre!("no attempt was made"))));
            };
            for order in &page.data {
                ids.push(order.id.clone());
            }
            pages += 1;
            match next_page(&page.next_cursor, pages) {
                Ok(Some(next)) => cursor = Some(next),
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(ids)
    }

    /// Connectivity + auth health check.
    /// Calls GET /api-keys (L2-authenticated) every 5s.
    /// This verifies both network reachability and that our credentials are still valid.
    /// 3 consecutive failures trigger selective cancel of bot-managed orders as a safety net.
    /// Note: GTC orders do NOT expire without this call — it is purely a watchdog.
    pub async fn send_heartbeat(&self) -> Result<()> {
        bounded("the heartbeat", HEARTBEAT_LIMIT, self.client.api_keys()).await?;
        Ok(())
    }

    // ── Reward data (read-only, display) ────────────────────────────────────
    // No retry/backoff here, unlike the order-management methods above — these
    // back dashboard reads, not money-moving actions. A transient failure just
    // propagates to the caller (the web handler shows "try again").

    /// Batch scoring check — one call for the whole markets table instead of
    /// one per row.
    pub async fn are_orders_scoring(&self, order_ids: &[&str]) -> Result<HashMap<String, bool>> {
        bounded("checking scoring", READ_LIMIT, self.client.are_orders_scoring(order_ids)).await
    }

    /// Your reward-eligible markets with both the market's reward config and
    /// your own earning_percentage/earnings for the given date.
    ///
    /// Unfiltered, this endpoint returns *every* reward-eligible market on the
    /// platform (14,000+) with your (mostly-zero) numbers attached, and the
    /// SDK's typed request doesn't expose an only-my-markets filter. So it is
    /// walked twice, each sorted descending and stopped at the first market
    /// that doesn't matter: by `earnings` (markets that paid you today,
    /// including ones you have since paused or left) and by
    /// `earning_percentage` (markets you hold a share in right now, including
    /// ones that haven't paid yet). The two lists are merged. Sorting by share
    /// alone lost paused markets: their share drops to 0 and they sink among
    /// thousands of zero rows, past the page cap.
    pub async fn user_earnings_and_markets_config(&self, date: NaiveDate) -> Result<Vec<UserRewardsEarningResponse>> {
        let (paid, sharing) = tokio::try_join!(
            self.reward_markets_walk(date, "earnings", has_earnings),
            self.reward_markets_walk(date, "earning_percentage", has_share),
        )?;
        Ok(merge_reward_markets(paid, sharing))
    }

    /// One descending walk of `rewards/user/markets`, keeping the rows for
    /// which `relevant` holds and stopping at the first one that doesn't (the
    /// rest of a descending sort can't be relevant either), or at the page cap.
    async fn reward_markets_walk(
        &self,
        date: NaiveDate,
        order_by: &str,
        relevant: fn(&UserRewardsEarningResponse) -> bool,
    ) -> Result<Vec<UserRewardsEarningResponse>> {
        const MAX_PAGES: u32 = 5;
        let request = UserRewardsEarningRequest::builder().date(date).order_by(order_by).position("DESC").build();
        let mut kept = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page = bounded(
                "reading rewards",
                REWARDS_LIMIT,
                self.client.user_earnings_and_markets_config(&request, cursor.clone()),
            )
            .await?;
            let reached_end = page.data.iter().any(|e| !relevant(e));
            kept.extend(page.data.into_iter().filter(relevant));
            if reached_end || page.next_cursor == TERMINAL_CURSOR {
                break;
            }
            cursor = Some(page.next_cursor);
        }
        Ok(kept)
    }

    /// The Polymarket wallet this executor trades from.
    pub fn wallet(&self) -> Address {
        self.wallet
    }

    /// How orders are signed for [`Executor::wallet`], chosen at sign-in: what kind of wallet it is.
    pub fn signature_type(&self) -> SignatureType {
        self.signature_type
    }

    /// Collateral (pUSD) balance available to the exchange, in USD. Read-only;
    /// the CLOB reports collateral in 6-decimal base units.
    pub async fn collateral_balance(&self) -> Result<Decimal> {
        use polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest;
        use polymarket_client_sdk_v2::clob::types::AssetType;
        let req = BalanceAllowanceRequest::builder().asset_type(AssetType::Collateral).build();
        let resp = bounded("reading the balance", READ_LIMIT, self.client.balance_allowance(req)).await?;
        Ok(resp.balance / Decimal::from(1_000_000u32))
    }
}

fn has_earnings(e: &UserRewardsEarningResponse) -> bool {
    e.earnings.iter().map(|a| a.earnings).sum::<Decimal>() > Decimal::ZERO
}

fn has_share(e: &UserRewardsEarningResponse) -> bool {
    e.earning_percentage > Decimal::ZERO
}

/// Union of the two reward-market walks, one row per market (`paid` first).
fn merge_reward_markets(
    paid: Vec<UserRewardsEarningResponse>,
    sharing: Vec<UserRewardsEarningResponse>,
) -> Vec<UserRewardsEarningResponse> {
    let mut merged = paid;
    for e in sharing {
        if !merged.iter().any(|m| m.condition_id == e.condition_id) {
            merged.push(e);
        }
    }
    merged
}

/// GET /order failed because the order doesn't exist: a 404, or the empty
/// reply the SDK also reports as a 404. A timeout or server error is not this.
fn is_not_found(e: &polymarket_client_sdk_v2::error::Error) -> bool {
    use polymarket_client_sdk_v2::error::{Kind, Status, StatusCode};
    e.kind() == Kind::Status && e.downcast_ref::<Status>().is_some_and(|s| s.status_code == StatusCode::NOT_FOUND)
}

/// Statuses that mean the order no longer rests on the book. Anything else
/// (LIVE, DELAYED, UNMATCHED, or a status we don't know) counts as resting.
fn is_off_book(status: &OrderStatusType) -> bool {
    matches!(status, OrderStatusType::Matched | OrderStatusType::Canceled)
}

/// What a cancel refusal (Polymarket's `not_canceled` reason) says became of
/// the order, whatever the case. "order already matched" (or "filled") is a
/// fill, unless the words also speak of a cancel: then it can't be told, and
/// a lookup decides. "already canceled" is gone, "not found or already
/// canceled" too. Anything else leaves it open.
fn refusal_fate(reason: &str) -> Fate {
    let r = reason.to_ascii_lowercase();
    if (r.contains("already matched") || r.contains("already filled")) && !r.contains("cancel") {
        Fate::Filled
    } else if r.contains("already canceled") || r.contains("already cancelled") {
        Fate::Gone
    } else {
        Fate::Open
    }
}

/// What a GET /order status says became of the order: MATCHED is a fill,
/// CANCELED gone, anything else still resting ([`is_off_book`]).
fn status_fate(status: &OrderStatusType) -> Fate {
    match status {
        OrderStatusType::Matched => Fate::Filled,
        s if is_off_book(s) => Fate::Gone,
        _ => Fate::Open,
    }
}

/// The order id from a place reply, or an error with Polymarket's message.
/// The reply can arrive as HTTP 200 with `success: false` (and an empty id);
/// that is a rejection, not a placed order — treating it as placed left the
/// leg "live" on an order that doesn't exist, stuck cancelling it forever. A
/// refusal for funds keeps its text, so it reaches the "No balance" handling.
fn accepted_order_id(success: bool, order_id: &str, error_msg: Option<&str>) -> Result<String> {
    let id = order_id.trim();
    if success && !id.is_empty() {
        return Ok(id.to_string());
    }
    let why = error_msg.map(str::trim).filter(|m| !m.is_empty()).unwrap_or("no order id in Polymarket's reply");
    Err(eyre::eyre!("order rejected: {why}"))
}

/// Most pages of open orders read for one token before giving up (a cursor
/// that never ends would otherwise loop forever).
const MAX_ORDER_PAGES: usize = 50;

/// The next page to read after `cursor`, given `pages` read so far: `None` at
/// the end (Polymarket's `LTE=`, or an empty cursor), an error past
/// [`MAX_ORDER_PAGES`].
fn next_page(cursor: &str, pages: usize) -> Result<Option<String>> {
    if cursor.is_empty() || cursor == TERMINAL_CURSOR {
        return Ok(None);
    }
    if pages >= MAX_ORDER_PAGES {
        return Err(eyre::eyre!("open orders still not exhausted after {MAX_ORDER_PAGES} pages"));
    }
    Ok(Some(cursor.to_string()))
}

/// On startup: fetch and cancel any open orders on the given token_ids.
/// Only touches bot-tracked tokens — manual orders on other markets are untouched.
/// Through [`OrderApi`], so it runs against the test fake too.
pub async fn cancel_orders_for_tokens<A: OrderApi>(api: &A, token_ids: &[String]) -> Result<()> {
    if token_ids.is_empty() {
        info!("cancel_orders_for_tokens: no tracked tokens, skipping");
        return Ok(());
    }
    info!("cancel_orders_for_tokens: checking {} tokens for open orders", token_ids.len());
    // Cancel what was found, then fail if any market couldn't be listed:
    // its old orders may still be resting, and trading beside them is what
    // this check exists to prevent. The caller retries the whole start.
    let (all_ids, unlisted) = list_markets(api, token_ids).await;
    let Bulk { open, filled } = api.cancel_many(&all_ids).await?;
    if !filled.is_empty() {
        // No leg holds an order from before the start: none to pause.
        warn!("cancel_orders_for_tokens: order(s) {filled:?} had filled");
    }
    if unlisted > 0 {
        return Err(eyre::eyre!("could not list the open orders of {unlisted} market(s)"));
    }
    if !open.is_empty() {
        return Err(eyre::eyre!("{} open order(s) could not be cancelled", open.len()));
    }
    Ok(())
}

/// Lists the open orders of each market, one after another: every order ID
/// found, and how many markets couldn't be listed.
async fn list_markets<A: OrderApi>(api: &A, token_ids: &[String]) -> (Vec<String>, usize) {
    let mut listings = Vec::with_capacity(token_ids.len());
    for token_id in token_ids {
        let listing = api.open_orders(token_id).await;
        match &listing {
            Ok(ids) => info!("  token {}...: {} open orders", token_id.get(..8).unwrap_or(token_id), ids.len()),
            Err(e) => {
                error!("Failed to fetch orders for token {}...: {}", token_id.get(..8).unwrap_or(token_id), e)
            }
        }
        listings.push(listing);
    }
    gather_listings(listings)
}

/// Which markets the shutdown sweep is listing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SweepStage {
    /// Those farmed now.
    Current,
    /// Those farmed only at the stop.
    StopOnly,
    Done,
}

/// The shutdown sweep. At once, cancel `maybe_open` (orders held at the stop
/// or landed since, not confirmed gone) by id, listed or not: a listing can
/// lag a new order. Meanwhile list the markets farmed now, one by one, and
/// the moment they are done cancel what they show plus every `maybe_open`
/// order not confirmed gone by then, even one whose cancel is still out.
/// Then list the markets farmed only at the stop and cancel what they show.
///
/// No cancel waits on another's answer: a slow, failed or missing one could
/// otherwise use up the caller's time limit before the next is sent. An
/// order counts as gone once any answer confirms it (a second answer can't
/// undo that), and one confirmed gone, in `gone` or by an answer so far, is
/// never sent again: a listing that lags may still show it, and a second
/// cancel's unclear answer would read as an order not cancelled.
///
/// Done once every market is listed and every cancel has answered, or every
/// order sent is confirmed gone. Fails if one isn't (with a failed cancel's
/// error, if any) or a market couldn't be listed. Each order an answer says
/// filled goes in `fills` the moment it is answered, so the caller has it
/// even if it gives up on the sweep.
pub async fn shutdown_sweep<A: OrderApi>(
    api: &A,
    current: &[String],
    stop_only: &[String],
    maybe_open: &[String],
    gone: &[String],
    fills: &mut Vec<String>,
) -> Result<()> {
    info!(
        "Shutdown sweep: {} order(s) by id, {} market(s) farmed now, {} only at the stop",
        maybe_open.len(),
        current.len(),
        stop_only.len()
    );
    let cancel = move |ids: Vec<String>| async move {
        let answer = api.cancel_many(&ids).await;
        (ids, answer)
    };
    let mut confirmed: HashSet<String> = gone.iter().cloned().collect();
    let (mut sent, mut calls) = (HashSet::new(), FuturesUnordered::new());
    send_cancel(not_confirmed(maybe_open, &confirmed), cancel, &mut sent, &mut calls);
    let mut listing = std::pin::pin!(list_markets(api, current));
    let (mut stage, mut unlisted, mut failure) = (SweepStage::Current, 0, None);
    loop {
        if stage == SweepStage::Done && (calls.is_empty() || sent.is_subset(&confirmed)) {
            break;
        }
        // Answers first: what they confirm is left out of a cancel sent next.
        tokio::select! {
            biased;
            Some((ids, answer)) = calls.next() => match answer {
                Ok(Bulk { open, filled }) => {
                    fills.extend(filled);
                    confirmed.extend(ids.into_iter().filter(|id| !open.contains(id)));
                }
                Err(e) => {
                    warn!("Shutdown sweep: cancelling {} order(s) failed: {e}", ids.len());
                    failure = Some(e);
                }
            },
            (found, failed) = &mut listing, if stage != SweepStage::Done => {
                unlisted += failed;
                if stage == SweepStage::Current {
                    let ids = not_confirmed(found.iter().chain(maybe_open), &confirmed);
                    send_cancel(ids, cancel, &mut sent, &mut calls);
                    listing.set(list_markets(api, stop_only));
                    stage = SweepStage::StopOnly;
                } else {
                    send_cancel(not_confirmed(&found, &confirmed), cancel, &mut sent, &mut calls);
                    stage = SweepStage::Done;
                }
            }
            else => break,
        }
    }
    let open = sent.difference(&confirmed).count();
    if let Some(e) = failure.filter(|_| open > 0) {
        return Err(e);
    }
    if unlisted > 0 {
        return Err(eyre::eyre!("could not list the open orders of {unlisted} market(s)"));
    }
    if open > 0 {
        return Err(eyre::eyre!("{open} open order(s) could not be cancelled"));
    }
    Ok(())
}

/// `ids` not confirmed gone, each once, in order.
fn not_confirmed<'a>(ids: impl IntoIterator<Item = &'a String>, confirmed: &HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !confirmed.contains(id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// Sends the cancel of `ids`, unless there are none, and notes them as sent.
fn send_cancel<F>(
    ids: Vec<String>,
    cancel: impl FnOnce(Vec<String>) -> F,
    sent: &mut HashSet<String>,
    calls: &mut FuturesUnordered<F>,
) {
    if !ids.is_empty() {
        sent.extend(ids.iter().cloned());
        calls.push(cancel(ids));
    }
}

/// All order IDs found across the markets' listings, and how many markets
/// couldn't be listed.
fn gather_listings(listings: Vec<Result<Vec<String>>>) -> (Vec<String>, usize) {
    let mut ids = Vec::new();
    let mut failed = 0;
    for l in listings {
        match l {
            Ok(found) => ids.extend(found),
            Err(_) => failed += 1,
        }
    }
    (ids, failed)
}

/// A cancel refusal that means the order is off the book anyway.
fn already_gone(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("already canceled") || r.contains("already cancelled") || r.contains("already matched")
}

/// Which of `requested` are still open after a bulk cancel answered with
/// `canceled` and `not_canceled` (id → reason). Gone: cancelled now, or already
/// cancelled or matched. Anything else — refused for another reason, or missing
/// from the answer — counts as still open (the cautious reading).
pub fn still_open(
    requested: &[String],
    canceled: &[String],
    not_canceled: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    requested
        .iter()
        .filter(|id| !canceled.contains(id) && !not_canceled.get(*id).is_some_and(|r| already_gone(r)))
        .cloned()
        .collect()
}

/// Which of `requested` a bulk cancel's refusals (`not_canceled`, id →
/// reason) say filled ([`refusal_fate`]). One missing from the answer never is.
fn filled_ids(requested: &[String], not_canceled: &HashMap<String, String>) -> Vec<String> {
    requested
        .iter()
        .filter(|id| not_canceled.get(*id).is_some_and(|r| refusal_fate(r) == Fate::Filled))
        .cloned()
        .collect()
}

/// A bulk cancel's answer: the orders [`still_open`], and, apart from those,
/// the ones that filled ([`filled_ids`]).
fn bulk_answer(requested: &[String], canceled: &[String], not_canceled: &HashMap<String, String>) -> Bulk {
    let filled = filled_ids(requested, not_canceled);
    let open = still_open(requested, canceled, not_canceled).into_iter().filter(|id| !filled.contains(id)).collect();
    Bulk { open, filled }
}

#[cfg(test)]
mod verify_tests {
    use super::*;
    use polymarket_client_sdk_v2::error::{Error, Kind, StatusCode};

    #[test]
    fn only_a_404_counts_as_not_found() {
        let status = |code| Error::status(code, reqwest::Method::GET, "/data/order/x".into(), "msg");
        assert!(is_not_found(&status(StatusCode::NOT_FOUND)));
        for code in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::UNAUTHORIZED,
        ] {
            assert!(!is_not_found(&status(code)), "{code}");
        }
        let timeout =
            Error::with_source(Kind::Internal, std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"));
        assert!(!is_not_found(&timeout), "a timeout is not proof the order is gone");
    }

    #[test]
    fn only_matched_or_canceled_is_off_the_book() {
        assert!(is_off_book(&OrderStatusType::Matched) && is_off_book(&OrderStatusType::Canceled));
        for s in [
            OrderStatusType::Live,
            OrderStatusType::Delayed,
            OrderStatusType::Unmatched,
            OrderStatusType::Unknown("SOMETHING_NEW".into()),
        ] {
            assert!(!is_off_book(&s), "{s:?}");
        }
    }

    #[test]
    fn a_status_is_a_fill_only_when_matched() {
        assert_eq!(status_fate(&OrderStatusType::Matched), Fate::Filled);
        assert_eq!(status_fate(&OrderStatusType::Canceled), Fate::Gone);
        for s in [
            OrderStatusType::Live,
            OrderStatusType::Delayed,
            OrderStatusType::Unmatched,
            OrderStatusType::Unknown("SOMETHING_NEW".into()),
        ] {
            assert_eq!(status_fate(&s), Fate::Open, "{s:?}");
        }
    }

    /// Polymarket's refusals, whatever the case: a fill only when they say
    /// matched (or filled) and nothing of a cancel; words that speak of both
    /// are left to the lookup that follows an unclear answer.
    #[test]
    fn a_cancel_refusal_is_a_fill_only_when_it_says_matched() {
        for r in ["order already matched", "Order already matched", "ORDER ALREADY MATCHED", "Order already filled"] {
            assert_eq!(refusal_fate(r), Fate::Filled, "{r}");
        }
        for r in [
            "Order already canceled",
            "order already cancelled",
            "Order not found or already canceled",
            "order already canceled or matched",
        ] {
            assert_eq!(refusal_fate(r), Fate::Gone, "{r}");
        }
        for r in ["Order not found", "rate limited", "", "order already matched, can't cancel"] {
            assert_eq!(refusal_fate(r), Fate::Open, "{r}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call to Polymarket that never answers ends at its limit, with an
    /// error the placer treats as an outage (not a rejection).
    #[tokio::test(start_paused = true)]
    async fn a_stalled_call_times_out_as_an_outage() {
        let stalled = std::future::pending::<std::result::Result<(), eyre::Report>>();
        let err = bounded("the heartbeat", HEARTBEAT_LIMIT, stalled).await.unwrap_err().to_string();
        assert_eq!(err, "the heartbeat timed out after 5s");
        assert!(crate::engine::placer::is_transient(&err));
        // A quick answer passes through, errors included.
        assert_eq!(bounded("x", READ_LIMIT, async { Ok::<_, eyre::Report>(7) }).await.unwrap(), 7);
        assert!(bounded("x", READ_LIMIT, async { Err::<(), _>(eyre::eyre!("nope")) }).await.is_err());
    }

    #[test]
    fn a_rejected_reply_is_an_error_not_a_placed_order() {
        assert_eq!(accepted_order_id(true, "0xabc", None).unwrap(), "0xabc");
        let msg = |r: Result<String>| format!("{:#}", r.unwrap_err());
        // HTTP 200 but success=false: an error, with Polymarket's reason.
        let e = msg(accepted_order_id(false, "", Some("not enough balance / allowance")));
        assert!(e.contains("not enough balance"), "{e}");
        assert!(crate::engine::placer::is_low_balance(&e), "reaches the No balance handling");
        // success=true but no id: still not something we can track or cancel.
        assert!(msg(accepted_order_id(true, "  ", None)).contains("no order id"));
        assert!(msg(accepted_order_id(false, "0xabc", Some(""))).contains("rejected"));
    }

    /// A market whose open orders can't be listed fails the startup check:
    /// carrying on as if it had none would trade beside its old orders.
    #[test]
    fn a_market_that_cannot_be_listed_fails_the_startup_check() {
        let ok = |v: &[&str]| Ok(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let (ids, failed) = gather_listings(vec![ok(&["a", "b"]), Err(eyre::eyre!("502")), ok(&["c"])]);
        assert_eq!(ids, vec!["a", "b", "c"], "what was found is still cancelled");
        assert_eq!(failed, 1);
        assert_eq!(gather_listings(vec![ok(&[]), ok(&["x"])]), (vec!["x".to_string()], 0));
    }

    /// The shutdown sweep cancels the orders that may still be open first, by
    /// id, listed or not, then what the listings show, each once, and never an
    /// order confirmed gone. A market that can't be listed doesn't hold those
    /// back. At startup (no such orders) only what is listed is cancelled.
    #[tokio::test]
    async fn the_sweep_cancels_orders_that_may_be_open_listed_or_not_never_one_confirmed_gone() {
        use crate::engine::test_support::{Fake, TOKEN};
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let tokens = ids(&[TOKEN]);

        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), ids(&["listed", "gone", "landed-listed"]));
        let maybe_open = ids(&["landed-listed", "landed-unlisted", "gone"]);
        shutdown_sweep(&*api, &tokens, &[], &maybe_open, &ids(&["gone"]), &mut Vec::new()).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), ids(&["landed-listed", "landed-unlisted", "listed"]));

        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.list_fails.lock().unwrap() = true;
        assert!(shutdown_sweep(&*api, &tokens, &[], &ids(&["landed"]), &[], &mut Vec::new()).await.is_err());
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), ids(&["landed"]), "the listing failed");

        let api = Fake::new(dec!(0.01), dec!(0.01));
        shutdown_sweep(&*api, &[], &[], &ids(&["landed"]), &[], &mut Vec::new()).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), ids(&["landed"]), "no market left to list");

        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), ids(&["old"]));
        cancel_orders_for_tokens(&*api, &tokens).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), ids(&["old"]), "startup");
    }

    /// Unchanged: an order the startup check finds that filled before its
    /// cancel is off the book: the start goes on.
    #[tokio::test]
    async fn the_startup_check_counts_an_order_that_filled_as_gone() {
        use crate::engine::test_support::{Fake, TOKEN};
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["old".into()]);
        api.filled.lock().unwrap().push("old".into());
        cancel_orders_for_tokens(&*api, &[TOKEN.to_string()]).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["old".to_string()]);
    }

    #[test]
    fn order_pages_end_on_the_terminal_or_an_empty_cursor_and_are_capped() {
        assert_eq!(next_page("LTE=", 1).unwrap(), None);
        assert_eq!(next_page("", 1).unwrap(), None, "an empty cursor ends instead of restarting at page 1");
        assert_eq!(next_page("MTAw", 1).unwrap().as_deref(), Some("MTAw"));
        assert!(next_page("MTAw", MAX_ORDER_PAGES).is_err(), "never loops forever");
    }

    #[test]
    fn only_confirmed_cancels_count_as_gone() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let requested = ids(&["a", "b", "c", "d", "e"]);
        let canceled = ids(&["a"]);
        let not_canceled: std::collections::HashMap<String, String> = [
            ("b".to_string(), "order already canceled".to_string()),
            ("c".to_string(), "Order Already Matched".to_string()),
            ("d".to_string(), "rate limited".to_string()),
        ]
        .into();
        // e is missing from the answer: not known to be gone.
        assert_eq!(still_open(&requested, &canceled, &not_canceled), ids(&["d", "e"]));
        assert!(still_open(&[], &canceled, &not_canceled).is_empty());
    }

    /// A bulk answer names the filled orders apart from the rest: cancelled
    /// now or already cancelled is gone, already matched or filled is filled,
    /// refused otherwise or missing from the answer is still open, never filled.
    #[test]
    fn a_bulk_answer_tells_filled_orders_from_open_and_cancelled_ones() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let not_canceled: HashMap<String, String> = [
            ("matched", "Order already matched"),
            ("filled", "order already filled"),
            ("cancelled", "Order already canceled"),
            ("refused", "rate limited"),
        ]
        .map(|(id, why)| (id.to_string(), why.to_string()))
        .into();
        let requested = ids(&["now", "matched", "filled", "cancelled", "refused", "missing"]);
        let answer = bulk_answer(&requested, &ids(&["now"]), &not_canceled);
        assert_eq!(answer, Bulk { open: ids(&["refused", "missing"]), filled: ids(&["matched", "filled"]) });
    }
    use rust_decimal_macros::dec;

    fn entry(cid: u8, pct: &str, earned: &str) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{cid:064x}"),
            "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": pct,
            "earnings": [{ "asset_address": zero, "earnings": earned, "asset_rate": "1" }],
        }))
        .unwrap()
    }

    #[test]
    fn paused_market_with_earnings_is_kept_and_markets_are_not_doubled() {
        // Paused: no share any more, but it paid earlier today.
        let paused = entry(1, "0", "0.40");
        // Farming now and already paid: comes back from both walks.
        let active = entry(2, "12.5", "0.10");
        // Just started: a share, nothing paid yet.
        let fresh = entry(3, "3", "0");

        assert!(has_earnings(&paused) && !has_share(&paused));
        assert!(has_share(&fresh) && !has_earnings(&fresh));

        let merged = merge_reward_markets(vec![paused.clone(), active.clone()], vec![active, fresh]);
        let ids: Vec<_> = merged.iter().map(|e| e.condition_id).collect();
        assert_eq!(
            ids,
            vec![entry(1, "0", "0").condition_id, entry(2, "0", "0").condition_id, entry(3, "0", "0").condition_id]
        );
        let total: Decimal = merged.iter().flat_map(|e| &e.earnings).map(|a| a.earnings).sum();
        assert_eq!(total, dec!(0.50));
    }

    /// Shares to two decimals; a price of zero or less, or a size too large
    /// to divide by the price (markets.json has no upper limit on it), is an
    /// error, never a panic.
    #[test]
    fn shares_are_worked_out_or_refused_never_a_panic() {
        assert_eq!(Executor::shares_from_usd(dec!(50), dec!(0.29)).unwrap(), dec!(172.41));
        assert!(Executor::shares_from_usd(dec!(50), dec!(0)).is_err());
        let huge = Decimal::from_i128_with_scale(10_i128.pow(28), 0);
        let err = Executor::shares_from_usd(huge, dec!(0.10)).unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
    }
}

/// Orders on a "v2" market (a Polymarket V2 position) are signed for Exchange
/// V3, those on a "v1" market (a CTF token) for Exchange V2 as before, and a
/// market whose version can't be read gets no order. A token's open orders
/// are listed with its market, looked up once for both. A tick refresh reads
/// and sets one token's tick, and no order or tick check uses a tick it holds
/// in doubt. Run against a CLOB on loopback, with a throwaway key made up for
/// each test.
#[cfg(test)]
mod order_asset_tests {
    use super::*;
    use crate::engine::placer::{begin_place, run_place, Outcome};
    use crate::engine::test_support::{env, leg, protected_book, Env, TOKEN};
    use crate::types::OrderStatus;
    use alloy::sol_types::Eip712Domain;
    use polymarket_client_sdk_v2::POLYGON;
    use rust_decimal_macros::dec;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;
    use tokio::time::Instant;

    const CID: &str = "0xabababababababababababababababababababababababababababababababab";
    /// The deposit wallet that makes the orders (Poly1271, the failing case).
    const FUNDER: Address = Address::repeat_byte(0x42);

    /// A status line and a body.
    type Reply = (&'static str, String);

    fn ok(body: &str) -> Reply {
        ("200 OK", body.to_string())
    }

    /// `/clob-markets/{cid}` for a market of version `v`, neg-risk or not.
    fn market(v: &str, neg_risk: bool) -> Reply {
        ok(&serde_json::json!({ "c": CID, "v": v, "mts": 0.01, "nr": neg_risk }).to_string())
    }

    fn found() -> Reply {
        ok(&serde_json::json!({ "condition_id": CID, "primary_token_id": TOKEN, "secondary_token_id": "1" })
            .to_string())
    }

    /// `/markets-by-token/{id}` placing [`TOKEN`] in the market `cid`.
    fn found_in(cid: &str) -> Reply {
        ok(&serde_json::json!({ "condition_id": cid, "primary_token_id": TOKEN, "secondary_token_id": "1" })
            .to_string())
    }

    /// `/data/orders` as Polymarket answers it from December 14, 2026: a
    /// token without its market is refused. [`TOKEN`] in the market [`CID`]
    /// has two open orders, one per page; any other pair has none.
    fn open_orders_page(query: &str) -> Reply {
        let params: Vec<(&str, &str)> = query.split('&').filter_map(|p| p.split_once('=')).collect();
        let param = |name: &str| params.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        if param("asset_id").is_some() && param("market").is_none() {
            return ("400 Bad Request", r#"{"error":"asset_id requires market"}"#.to_string());
        }
        let ours = param("asset_id") == Some(TOKEN) && param("market") == Some(CID);
        let (ids, next_cursor): (&[&str], &str) = match (ours, param("next_cursor")) {
            (false, _) => (&[], "LTE="),
            (true, None) => (&["0xopen-1"], "MQ=="),
            (true, Some(_)) => (&["0xopen-2"], "LTE="),
        };
        let data: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id, "status": "LIVE", "owner": "ffffffff-ffff-ffff-ffff-ffffffffffff",
                    "maker_address": FUNDER, "market": CID, "asset_id": TOKEN, "side": "BUY",
                    "original_size": "10", "size_matched": "0", "price": "0.21", "associate_trades": [],
                    "outcome": "Yes", "created_at": 1_765_000_000, "expiration": "0", "order_type": "GTC",
                })
            })
            .collect();
        let count = data.len();
        ok(&serde_json::json!({ "data": data, "next_cursor": next_cursor, "limit": 1, "count": count }).to_string())
    }

    /// What the fake CLOB saw: each request as "METHOD /path", and each
    /// order posted.
    #[derive(Default)]
    struct Seen {
        requests: Vec<String>,
        orders: Vec<serde_json::Value>,
        /// The query of each `/data/orders` request.
        order_queries: Vec<String>,
    }

    impl Seen {
        fn asked(&self, prefix: &str) -> usize {
            self.requests.iter().filter(|r| r.starts_with(prefix)).count()
        }
    }

    /// A CLOB on loopback with what signing in and placing an order use, for
    /// a 1¢ market. `/markets-by-token/{id}` answers `by_token`,
    /// `/clob-markets/{cid}` answers `info` (a test may change it), and
    /// `/neg-risk` says `neg_risk`.
    struct FakeClob {
        url: String,
        by_token: Reply,
        info: Mutex<Reply>,
        neg_risk: bool,
        /// While set, each `/clob-markets/{cid}` read waits for it to be
        /// notified before it answers.
        info_gate: Mutex<Option<Arc<Notify>>>,
        /// Notified as each `/clob-markets/{cid}` read arrives.
        info_asked: Notify,
        /// What `/tick-size` answers: a 1¢ tick unless a test changes it.
        tick: Mutex<Reply>,
        /// While set, each `/tick-size` read waits for it to be notified
        /// before it answers.
        tick_gate: Mutex<Option<Arc<Notify>>>,
        /// Notified as each `/tick-size` read arrives.
        tick_asked: Notify,
        /// While set, each `/version` read waits for it to be notified
        /// before it answers.
        version_gate: Mutex<Option<Arc<Notify>>>,
        /// Notified as each `/version` read arrives.
        version_asked: Notify,
        seen: Mutex<Seen>,
    }

    /// Say that a read arrived, then, while `gate` is set, hold it until
    /// the gate is notified.
    async fn hold(asked: &Notify, gate: &Mutex<Option<Arc<Notify>>>) {
        asked.notify_one();
        let gate = gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
    }

    impl FakeClob {
        async fn start(by_token: Reply, info: Reply, neg_risk: bool) -> Arc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let clob = Arc::new(Self {
                url: format!("http://{}/", listener.local_addr().unwrap()),
                by_token,
                info: Mutex::new(info),
                neg_risk,
                info_gate: Mutex::new(None),
                info_asked: Notify::new(),
                tick: Mutex::new(ok(r#"{"minimum_tick_size":0.01}"#)),
                tick_gate: Mutex::new(None),
                tick_asked: Notify::new(),
                version_gate: Mutex::new(None),
                version_asked: Notify::new(),
                seen: Mutex::new(Seen::default()),
            });
            let serving = Arc::clone(&clob);
            tokio::spawn(async move {
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(Arc::clone(&serving).answer(sock));
                }
            });
            clob
        }

        fn set_info(&self, info: Reply) {
            *self.info.lock().unwrap() = info;
        }

        async fn answer(self: Arc<Self>, mut sock: tokio::net::TcpStream) {
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_string();
            let length = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap());
            while req.len() < head_end + length {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let mut words = head.split_whitespace();
            let (method, target) = (words.next().unwrap().to_string(), words.next().unwrap().to_string());
            let path = target.split('?').next().unwrap();
            let query = target.split_once('?').map_or("", |(_, q)| q);
            self.seen.lock().unwrap().requests.push(format!("{method} {path}"));
            let (status, body) = match (method.as_str(), path) {
                ("POST", "/auth/api-key") => ok(&serde_json::json!({
                    "apiKey": uuid::Uuid::new_v4().to_string(),
                    "secret": hex::encode([7u8; 24]),
                    "passphrase": "pass",
                })
                .to_string()),
                ("GET", p) if p.starts_with("/markets-by-token/") => self.by_token.clone(),
                ("GET", p) if p.starts_with("/clob-markets/") => {
                    self.info_asked.notify_one();
                    let gate = self.info_gate.lock().unwrap().clone();
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    self.info.lock().unwrap().clone()
                }
                ("GET", "/tick-size") => {
                    hold(&self.tick_asked, &self.tick_gate).await;
                    self.tick.lock().unwrap().clone()
                }
                ("GET", "/neg-risk") => ok(&serde_json::json!({ "neg_risk": self.neg_risk }).to_string()),
                ("GET", "/version") => {
                    hold(&self.version_asked, &self.version_gate).await;
                    ok(r#"{"version":2}"#)
                }
                ("GET", "/data/orders") => {
                    self.seen.lock().unwrap().order_queries.push(query.to_string());
                    open_orders_page(query)
                }
                ("POST", "/order") => {
                    let order = serde_json::from_slice(&req[head_end..head_end + length]).unwrap();
                    self.seen.lock().unwrap().orders.push(order);
                    ok(
                        r#"{"errorMsg":"","makingAmount":"","takingAmount":"","orderID":"0xfeed","status":"live","success":true}"#,
                    )
                }
                _ => ("404 Not Found", "{}".to_string()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    }

    /// Signed in to the CLOB at `url` with a key made up here, orders made
    /// by a deposit wallet.
    async fn executor(url: &str) -> Executor {
        let signer = PrivateKeySigner::random().with_chain_id(Some(POLYGON_CHAIN_ID));
        Executor::sign_in(url, signer, SignatureType::Poly1271, FUNDER).await.unwrap()
    }

    /// The EIP-712 domain separator of the exchange an order is signed for
    /// (`version` "2" or "3", for a neg-risk market or not), in hex. A
    /// deposit wallet's (Poly1271) signature carries it.
    fn domain(version: &'static str, neg_risk: bool) -> String {
        let config = polymarket_client_sdk_v2::contract_config(POLYGON, neg_risk).unwrap();
        let exchange = if version == "3" { config.exchange_v3 } else { config.exchange_v2 };
        let domain = Eip712Domain::new(
            Some("Polymarket CTF Exchange".into()),
            Some(version.into()),
            Some(U256::from(POLYGON_CHAIN_ID)),
            exchange,
            None,
        );
        hex::encode(domain.separator())
    }

    fn signature(order: &serde_json::Value) -> String {
        order["order"]["signature"].as_str().unwrap().to_lowercase()
    }

    /// The executor names the wallet it trades from: the funder, not the
    /// signer's own address.
    #[tokio::test]
    async fn the_executor_names_the_wallet_it_trades_from() {
        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let ex = executor(&clob.url).await;
        assert_eq!(ex.wallet(), FUNDER);
        assert_ne!(ex.wallet(), ex.signer.address());
    }

    /// A leg "a" on [`TOKEN`] with a 1¢ tick and a book deep enough ahead of
    /// its 21¢ order ([`protected_book`]).
    async fn one_leg() -> Env {
        let e = env(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), protected_book());
        e
    }

    /// One placement for leg "a" at 21¢, claimed at `now`, run to its end.
    async fn place(e: &Env, ex: &Arc<Executor>, now: Instant) -> Outcome {
        let attempt = begin_place(&mut *e.state.write().await, "a", dec!(0.21), now).unwrap();
        run_place(
            Arc::clone(ex),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            attempt,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        )
        .await
    }

    /// When leg "a"'s wait after a failed placement ends.
    async fn retry_at(e: &Env) -> Instant {
        e.state.read().await.place_retry_at["a"]
    }

    /// The bug: Polymarket refused every order on a V2 position market with
    /// "invalid POLY_1271 signature: signature does not match order hash",
    /// because it was signed for Exchange V2. The market's version is read
    /// once per token. (The four markets that failed were neg-risk.)
    #[tokio::test]
    async fn an_order_on_a_v2_position_market_is_signed_for_exchange_v3() {
        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let ex = executor(&clob.url).await;
        for price in [dec!(0.21), dec!(0.22)] {
            ex.learn_asset(TOKEN).await.unwrap();
            assert_eq!(ex.place_buy_order(TOKEN, price, dec!(10)).await.unwrap(), "0xfeed");
        }
        let seen = clob.seen.lock().unwrap();
        assert_eq!(seen.orders.len(), 2);
        for order in &seen.orders {
            let sig = signature(order);
            assert!(sig.contains(&domain("3", true)), "signed for Exchange V3: {sig}");
            for v2 in [domain("2", true), domain("2", false)] {
                assert!(!sig.contains(&v2), "not for Exchange V2: {sig}");
            }
            assert_eq!(order["order"]["tokenId"], TOKEN, "the position id goes out as the order's asset");
        }
        assert_eq!(seen.asked("GET /markets-by-token/"), 1, "{:?}", seen.requests);
        assert_eq!(seen.asked("GET /clob-markets/"), 1, "the version is read once per token: {:?}", seen.requests);
    }

    /// Unchanged: an order on a "v1" market (a CTF token) is signed for
    /// Exchange V2, at the size asked for (two decimals, which the order
    /// library's rounding down to the lot size leaves alone).
    #[tokio::test]
    async fn an_order_on_a_v1_market_is_signed_for_exchange_v2_at_its_size() {
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = executor(&clob.url).await;
        let shares = Executor::shares_from_usd(dec!(50), dec!(0.29)).unwrap();
        assert_eq!(shares, dec!(172.41));
        ex.learn_asset(TOKEN).await.unwrap();
        assert_eq!(ex.place_buy_order(TOKEN, dec!(0.29), shares).await.unwrap(), "0xfeed");
        let seen = clob.seen.lock().unwrap();
        let order = &seen.orders[0];
        let sig = signature(order);
        assert!(sig.contains(&domain("2", false)), "signed for Exchange V2: {sig}");
        assert!(!sig.contains(&domain("3", false)), "not for Exchange V3: {sig}");
        assert_eq!(order["order"]["takerAmount"], "172410000", "172.41 shares, not rounded");
        assert_eq!(order["order"]["makerAmount"], "49998900", "172.41 × 0.29 = $49.9989");
        assert_eq!(seen.asked("GET /clob-markets/"), 1);
    }

    /// Unchanged: an order on an older ("v1") neg-risk market is signed for
    /// the neg-risk Exchange V2, as on the neg-risk markets that placed fine.
    #[tokio::test]
    async fn an_order_on_a_v1_neg_risk_market_is_signed_for_the_neg_risk_exchange_v2() {
        let clob = FakeClob::start(found(), market("v1", true), true).await;
        let ex = executor(&clob.url).await;
        ex.learn_asset(TOKEN).await.unwrap();
        assert_eq!(ex.place_buy_order(TOKEN, dec!(0.21), dec!(10)).await.unwrap(), "0xfeed");
        let sig = signature(&clob.seen.lock().unwrap().orders[0]);
        assert!(sig.contains(&domain("2", true)), "signed for the neg-risk Exchange V2: {sig}");
        assert!(!sig.contains(&domain("2", false)), "not for the plain Exchange V2: {sig}");
        assert!(!sig.contains(&domain("3", true)), "not for Exchange V3: {sig}");
    }

    /// A market whose version can't be read (Polymarket down, no version,
    /// one we don't know, a reply that isn't JSON, or the token not found)
    /// gets no order. The placer backs off as for an outage: no failure is
    /// counted, so it never pauses the leg, and as nothing was sent there is
    /// no open-orders check of the market. Nothing is cached: the next
    /// attempt, after the wait, asks again.
    #[tokio::test]
    async fn a_failed_version_lookup_places_nothing_and_backs_off() {
        let cases = [
            (found(), ("503 Service Unavailable", "{}".to_string())),
            (found(), ok(&serde_json::json!({ "c": CID, "mts": 0.01 }).to_string())),
            (found(), market("v3", false)),
            (found(), ok("<html>busy</html>")),
            (("404 Not Found", r#"{"error":"market not found"}"#.to_string()), market("v2", false)),
        ];
        for (by_token, info) in cases {
            let case = format!("{by_token:?} {info:?}");
            let clob = FakeClob::start(by_token, info, false).await;
            let ex = Arc::new(executor(&clob.url).await);
            let e = one_leg().await;
            assert_eq!(place(&e, &ex, Instant::now()).await, Outcome::Outage { tries: 1 }, "{case}");
            assert!(e.state.read().await.reconcile_tokens.is_empty(), "no open-orders check: {case}");
            assert_eq!(place(&e, &ex, retry_at(&e).await).await, Outcome::Outage { tries: 2 }, "{case}");
            let s = e.state.read().await;
            assert!(s.reconcile_tokens.is_empty(), "no open-orders check: {case}");
            assert!(!s.configs[0].paused, "{case}");
            assert!(s.place_failures.is_empty(), "never counted as a rejection: {case}");
            assert!(s.place_retry_at.contains_key("a"), "backs off: {case}");
            let seen = clob.seen.lock().unwrap();
            assert!(seen.orders.is_empty(), "nothing placed: {case}");
            assert_eq!(seen.asked("POST /order"), 0, "{case}");
            assert_eq!(seen.asked("GET /markets-by-token/"), 2, "asked again, not cached: {case}");
        }
    }

    /// Once the market's version can be read again, the next attempt after
    /// the wait places the order, signed for the right exchange.
    #[tokio::test]
    async fn after_a_failed_lookup_the_next_attempt_places_once_the_version_is_read() {
        let clob = FakeClob::start(found(), ("503 Service Unavailable", "{}".to_string()), true).await;
        let ex = Arc::new(executor(&clob.url).await);
        let e = one_leg().await;
        assert_eq!(place(&e, &ex, Instant::now()).await, Outcome::Outage { tries: 1 });
        assert!(e.state.read().await.reconcile_tokens.is_empty(), "nothing was sent: no open-orders check");

        clob.set_info(market("v2", true));
        assert_eq!(place(&e, &ex, retry_at(&e).await).await, Outcome::Placed);
        let s = e.state.read().await;
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. })), "{:?}", s.order_status);
        assert!(s.place_outage.is_empty() && s.place_retry_at.is_empty());
        let seen = clob.seen.lock().unwrap();
        assert_eq!(seen.orders.len(), 1);
        assert!(signature(&seen.orders[0]).contains(&domain("3", true)), "signed for Exchange V3");
    }

    /// Nothing is read after the placement's last check: a kind forgotten
    /// between `learn_asset` and the order (the cache started over) sends
    /// nothing and reads nothing, and fails as a lookup the placer backs off
    /// from.
    #[tokio::test]
    async fn a_kind_forgotten_before_the_order_sends_and_reads_nothing() {
        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let ex = executor(&clob.url).await;
        ex.learn_asset(TOKEN).await.unwrap();
        ex.assets.forget_all();
        let err = ex.place_buy_order(TOKEN, dec!(0.21), dec!(10)).await.unwrap_err().to_string();
        assert!(order_asset::lookup_failure(&err).is_some(), "{err}");
        let seen = clob.seen.lock().unwrap();
        assert!(seen.orders.is_empty(), "nothing sent");
        assert_eq!(seen.asked("GET /markets-by-token/"), 1, "read once, before the check: {:?}", seen.requests);
        assert_eq!(seen.asked("GET /clob-markets/"), 1, "{:?}", seen.requests);
    }

    /// The market's version is read before the last check before sending:
    /// a leg paused while that read is out sends nothing.
    #[tokio::test]
    async fn a_leg_paused_while_its_market_version_is_read_sends_nothing() {
        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let reply = Arc::new(Notify::new());
        *clob.info_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let ex = Arc::new(executor(&clob.url).await);
        let e = one_leg().await;
        let attempt = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let placing = tokio::spawn(run_place(
            Arc::clone(&ex),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            attempt,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        clob.info_asked.notified().await;
        e.state.write().await.configs[0].paused = true;
        reply.notify_one();
        assert_eq!(placing.await.unwrap(), Outcome::Superseded);
        let seen = clob.seen.lock().unwrap();
        assert_eq!(seen.asked("POST /order"), 0, "{:?}", seen.requests);
        assert!(seen.orders.is_empty());
    }

    /// The error of a failed lookup says what came back, for the log and
    /// the "Can't place" alert.
    #[tokio::test]
    async fn a_failed_version_lookup_says_what_came_back() {
        let cases = [
            (found(), ("503 Service Unavailable", "{}".to_string()), format!("market info for {CID} answered 503")),
            (found(), ok(r#"{"c":"0xab"}"#), r#"no market version ("v") in the market info: {"c":"0xab"}"#.into()),
            (found(), market("v3", false), r#"unknown market version "v3""#.into()),
            (found(), ok("<html>busy</html>"), "unreadable market info (".into()),
            (("404 Not Found", "{}".to_string()), market("v2", false), "404 Not Found".into()),
        ];
        for (by_token, info, says) in cases {
            let clob = FakeClob::start(by_token, info, false).await;
            let err = executor(&clob.url).await.learn_asset(TOKEN).await.unwrap_err().to_string();
            assert!(err.starts_with(&format!("{}: ", order_asset::LOOKUP_FAILED)), "{err}");
            assert!(err.contains(&says), "{err}");
            assert!(clob.seen.lock().unwrap().orders.is_empty(), "{err}");
        }
    }

    /// From December 14, 2026 Polymarket refuses to list a token's open
    /// orders without its market: "asset_id requires market". The listing
    /// names the token's market (its condition id) on every page, looked up
    /// once per token, and needs nothing else of the market.
    #[tokio::test]
    async fn listing_open_orders_names_the_tokens_market_on_every_page() {
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = executor(&clob.url).await;
        for _ in 0..2 {
            assert_eq!(OrderApi::open_orders(&ex, TOKEN).await.unwrap(), ["0xopen-1", "0xopen-2"]);
        }
        let seen = clob.seen.lock().unwrap();
        assert_eq!(seen.order_queries.len(), 4, "two pages a listing: {:?}", seen.order_queries);
        for query in &seen.order_queries {
            assert!(query.contains(&format!("market={CID}")), "{query}");
            assert!(query.contains(&format!("asset_id={TOKEN}")), "{query}");
        }
        assert_eq!(seen.asked("GET /markets-by-token/"), 1, "once per token: {:?}", seen.requests);
        assert_eq!(seen.asked("GET /clob-markets/"), 0, "{:?}", seen.requests);
    }

    /// A token whose market can't be looked up (not found, Polymarket down,
    /// a reply that isn't JSON) can't be listed: an error, never an empty
    /// list, and never the listing without its market. Nothing is kept: the
    /// next listing asks again.
    #[tokio::test]
    async fn a_failed_market_lookup_fails_the_listing_and_sends_none() {
        let cases = [
            ("404 Not Found", r#"{"error":"market not found"}"#.to_string()),
            ("503 Service Unavailable", "{}".to_string()),
            ok("<html>busy</html>"),
        ];
        for by_token in cases {
            let case = format!("{by_token:?}");
            let clob = FakeClob::start(by_token, market("v1", false), false).await;
            let ex = executor(&clob.url).await;
            for _ in 0..2 {
                let err = OrderApi::open_orders(&ex, TOKEN).await.unwrap_err().to_string();
                assert!(err.starts_with("couldn't find the token's market: "), "{case}: {err}");
            }
            let seen = clob.seen.lock().unwrap();
            assert_eq!(seen.asked("GET /data/orders"), 0, "nothing listed: {case}");
            assert_eq!(seen.asked("GET /markets-by-token/"), 2, "asked again, not kept: {case}");
        }
    }

    /// The listing and the order's kind share one lookup of the token's
    /// market, whichever comes first.
    #[tokio::test]
    async fn the_listing_and_the_order_kind_share_the_market_lookup() {
        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let ex = executor(&clob.url).await;
        ex.learn_asset(TOKEN).await.unwrap();
        assert_eq!(ex.fetch_open_order_ids(TOKEN).await.unwrap(), ["0xopen-1", "0xopen-2"]);
        assert_eq!(clob.seen.lock().unwrap().asked("GET /markets-by-token/"), 1);

        let clob = FakeClob::start(found(), market("v2", true), true).await;
        let ex = executor(&clob.url).await;
        assert_eq!(ex.fetch_open_order_ids(TOKEN).await.unwrap(), ["0xopen-1", "0xopen-2"]);
        ex.learn_asset(TOKEN).await.unwrap();
        assert_eq!(clob.seen.lock().unwrap().asked("GET /markets-by-token/"), 1);
    }

    /// A market whose version can't be read is still listed: the listing
    /// needs only its condition id.
    #[tokio::test]
    async fn a_market_whose_version_cant_be_read_is_still_listed() {
        for info in [("503 Service Unavailable", "{}".to_string()), market("v3", false)] {
            let clob = FakeClob::start(found(), info, false).await;
            let ex = executor(&clob.url).await;
            assert!(ex.learn_asset(TOKEN).await.is_err());
            assert_eq!(ex.fetch_open_order_ids(TOKEN).await.unwrap(), ["0xopen-1", "0xopen-2"]);
        }
    }

    /// A market that can't be looked up is one whose open orders couldn't
    /// be listed, never one without any, to every caller: the startup check
    /// and the shutdown sweep fail, and the order check leaves the market
    /// marked to be checked again, where a market listed with no open
    /// orders is checked clean. Nothing is listed or cancelled.
    #[tokio::test]
    async fn a_market_that_cant_be_looked_up_is_never_taken_for_one_without_orders() {
        let tokens = [TOKEN.to_string()];
        let unlisted = "could not list the open orders of 1 market(s)";
        let clob = FakeClob::start(("503 Service Unavailable", "{}".to_string()), market("v1", false), false).await;
        let ex = executor(&clob.url).await;
        assert_eq!(cancel_orders_for_tokens(&ex, &tokens).await.unwrap_err().to_string(), unlisted);
        let swept = shutdown_sweep(&ex, &tokens, &[], &[], &[], &mut Vec::new()).await;
        assert_eq!(swept.unwrap_err().to_string(), unlisted);
        let e = one_leg().await;
        e.state.write().await.reconcile_tokens.insert(TOKEN.into());
        assert_eq!(crate::engine::placer::reconcile(&ex, &e.state, &e.alerter, TOKEN).await, 0);
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "still to be checked");
        {
            let seen = clob.seen.lock().unwrap();
            assert_eq!(seen.asked("GET /data/orders"), 0, "{:?}", seen.requests);
            assert_eq!(seen.asked("DELETE "), 0, "{:?}", seen.requests);
        }

        let empty = "0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let clob = FakeClob::start(found_in(empty), market("v1", false), false).await;
        let ex = executor(&clob.url).await;
        let e = one_leg().await;
        e.state.write().await.reconcile_tokens.insert(TOKEN.into());
        assert_eq!(crate::engine::placer::reconcile(&ex, &e.state, &e.alerter, TOKEN).await, 0);
        assert!(e.state.read().await.reconcile_tokens.is_empty(), "listed, none open: checked clean");
        assert_eq!(clob.seen.lock().unwrap().asked("GET /data/orders"), 1);
    }

    /// Another market's token, for what a tick refresh must leave alone.
    const OTHER: &str = "12345678901234567890";

    /// `f`, or the test fails instead of hanging.
    async fn soon<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), f).await.expect("still waiting after 5 s")
    }

    /// A refresh of [`TOKEN`]'s tick, started: polled once, so it has
    /// marked the token, then left to run.
    fn started_refresh(ex: &Arc<Executor>) -> tokio::task::JoinHandle<Result<Decimal, String>> {
        use futures_util::FutureExt as _;
        let ex = Arc::clone(ex);
        let mut refresh = Box::pin(async move { ex.refresh_tick(TOKEN).await.map_err(|e| e.to_string()) });
        assert!((&mut refresh).now_or_never().is_none(), "the refresh is out");
        tokio::spawn(refresh)
    }

    /// A tick refresh on one token reads that token's tick from Polymarket
    /// and sets it, and leaves every other token's cached tick and neg-risk
    /// flag alone: the next order on another market reads nothing before it
    /// is posted.
    #[tokio::test]
    async fn a_tick_refresh_on_one_token_leaves_other_tokens_cached() {
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = executor(&clob.url).await;
        for token in [TOKEN, OTHER] {
            ex.learn_asset(token).await.unwrap();
            assert_eq!(ex.place_buy_order(token, dec!(0.21), dec!(10)).await.unwrap(), "0xfeed");
        }
        ex.set_tick(TOKEN, dec!(0.001)).unwrap();
        let before = clob.seen.lock().unwrap().requests.len();

        assert_eq!(ex.refresh_tick(TOKEN).await.unwrap(), dec!(0.01), "read from Polymarket");
        assert_eq!(ex.sdk_tick(TOKEN).await.unwrap(), dec!(0.01), "set in the cache");
        assert_eq!(ex.place_buy_order(OTHER, dec!(0.22), dec!(10)).await.unwrap(), "0xfeed");

        let seen = clob.seen.lock().unwrap();
        let after = &seen.requests[before..];
        assert_eq!(after, ["GET /tick-size", "POST /order"], "only the refreshed token's tick is read");
    }

    /// A tick refresh that fails reads as the order library's own failure:
    /// Polymarket down or a reply that can't be read is an outage the placer
    /// backs off from, a refusal is not. The token's old tick is not kept:
    /// the next read asks Polymarket.
    #[tokio::test]
    async fn a_failed_tick_refresh_is_an_outage_or_a_refusal_and_keeps_no_old_tick() {
        use crate::engine::placer::is_transient;
        let cases = [
            (("503 Service Unavailable", "{}".to_string()), true),
            (ok("<html>busy</html>"), true),
            (("400 Bad Request", r#"{"error":"bad token"}"#.to_string()), false),
            (ok("null"), false),
        ];
        for (reply, outage) in cases {
            let clob = FakeClob::start(found(), market("v1", false), false).await;
            let ex = executor(&clob.url).await;
            ex.set_tick(TOKEN, dec!(0.001)).unwrap();
            *clob.tick.lock().unwrap() = reply.clone();
            let err = ex.refresh_tick(TOKEN).await.unwrap_err().to_string();
            assert_eq!(is_transient(&err), outage, "{reply:?}: {err}");
            *clob.tick.lock().unwrap() = ok(r#"{"minimum_tick_size":0.01}"#);
            assert_eq!(ex.sdk_tick(TOKEN).await.unwrap(), dec!(0.01), "old tick kept: {reply:?}");
        }
    }

    /// While a refresh of a token's tick is out, an order on that token is
    /// not built on its old tick: it waits for the refresh, then builds on
    /// what the refresh read (0.215 is off the 1¢ grid, refused before it is
    /// sent) or, if the refresh failed, reads the tick itself (still down).
    /// Either way nothing is posted on the old tick. An order on another
    /// token goes out meanwhile, reading nothing.
    #[tokio::test]
    async fn an_order_waits_for_its_tokens_tick_refresh_and_never_posts_on_the_old_tick() {
        for answer in [ok(r#"{"minimum_tick_size":0.01}"#), ("503 Service Unavailable", "{}".to_string())] {
            let clob = FakeClob::start(found(), market("v1", false), false).await;
            let ex = Arc::new(executor(&clob.url).await);
            for token in [TOKEN, OTHER] {
                ex.learn_asset(token).await.unwrap();
                assert_eq!(ex.place_buy_order(token, dec!(0.21), dec!(10)).await.unwrap(), "0xfeed");
            }
            ex.set_tick(TOKEN, dec!(0.001)).unwrap(); // the old tick; Polymarket's is now 1¢
            let held = Arc::new(Notify::new());
            *clob.tick_gate.lock().unwrap() = Some(Arc::clone(&held));
            *clob.tick.lock().unwrap() = answer.clone();
            let refresh = started_refresh(&ex);
            soon(clob.tick_asked.notified()).await;
            let posted = clob.seen.lock().unwrap().asked("POST /order");

            let placing = {
                let ex = Arc::clone(&ex);
                tokio::spawn(async move { ex.place_buy_order(TOKEN, dec!(0.215), dec!(10)).await })
            };
            let other = soon(ex.place_buy_order(OTHER, dec!(0.22), dec!(10))).await;
            assert_eq!(other.unwrap(), "0xfeed", "{answer:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!placing.is_finished(), "built while its tick was in doubt: {answer:?}");
            assert_eq!(clob.seen.lock().unwrap().asked("POST /order"), posted + 1, "{answer:?}");

            *clob.tick_gate.lock().unwrap() = None;
            held.notify_one();
            assert_eq!(soon(refresh).await.unwrap().is_ok(), answer.0 == "200 OK", "{answer:?}");
            assert!(soon(placing).await.unwrap().is_err(), "{answer:?}");
            let posted_after = clob.seen.lock().unwrap().asked("POST /order");
            assert_eq!(posted_after, posted + 1, "posted on the old tick: {answer:?}");
        }
    }

    /// An order being built when a refresh of its token's tick starts (it
    /// read the old tick and now waits on the market's version) is not sent
    /// as built. The refresh reads Polymarket once that build is done, and
    /// the order is built again on what it read: at 0.215, off the new 1¢
    /// grid, it is refused before it is sent; at 0.21 it is sent once.
    #[tokio::test]
    async fn an_order_built_as_a_tick_refresh_starts_is_built_again_on_the_new_tick() {
        for (price, sent) in [(dec!(0.215), false), (dec!(0.21), true)] {
            let clob = FakeClob::start(found(), market("v1", false), false).await;
            let ex = Arc::new(executor(&clob.url).await);
            ex.learn_asset(TOKEN).await.unwrap();
            ex.set_tick(TOKEN, dec!(0.001)).unwrap(); // the old tick; Polymarket's is now 1¢
            let held = Arc::new(Notify::new());
            *clob.version_gate.lock().unwrap() = Some(Arc::clone(&held));
            let placing = {
                let ex = Arc::clone(&ex);
                tokio::spawn(async move { ex.place_buy_order(TOKEN, price, dec!(10)).await })
            };
            soon(clob.version_asked.notified()).await;

            let refresh = started_refresh(&ex);
            tokio::time::sleep(Duration::from_millis(50)).await;
            let read = clob.seen.lock().unwrap().asked("GET /tick-size");
            assert_eq!(read, 0, "the refresh reads once the build is done: {price}");

            *clob.version_gate.lock().unwrap() = None;
            held.notify_one();
            assert_eq!(soon(refresh).await.unwrap().unwrap(), dec!(0.01), "{price}");
            let placed = soon(placing).await.unwrap();
            assert_eq!(placed.is_ok(), sent, "{price}: {placed:?}");
            assert_eq!(clob.seen.lock().unwrap().asked("POST /order"), usize::from(sent), "{price}");
        }
    }

    /// A tick check asked while a refresh of the token's tick is out (a
    /// re-peg's, before it cancels the working order) waits for the
    /// refresh, and never approves a price on the old tick: 0.215 doesn't
    /// fit the new 1¢ tick, so the price is quoted again and nothing is
    /// cancelled.
    #[tokio::test]
    async fn a_tick_check_during_a_tick_refresh_approves_nothing_on_the_old_tick() {
        use crate::engine::placer::{check_tick, TickCheck};
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = Arc::new(executor(&clob.url).await);
        ex.set_tick(TOKEN, dec!(0.001)).unwrap(); // the old tick; Polymarket's is now 1¢
        let held = Arc::new(Notify::new());
        *clob.tick_gate.lock().unwrap() = Some(Arc::clone(&held));
        let refresh = started_refresh(&ex);
        soon(clob.tick_asked.notified()).await;

        let e = one_leg().await;
        let checking = {
            let (ex, state, alerter) = (Arc::clone(&ex), Arc::clone(&e.state), Arc::clone(&e.alerter));
            tokio::spawn(async move { check_tick(&*ex, &state, &alerter, TOKEN, dec!(0.001), dec!(0.215)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!checking.is_finished(), "checked on the old tick while the refresh was out");

        *clob.tick_gate.lock().unwrap() = None;
        held.notify_waiters(); // every read held: the refresh's, and any the check sent itself
        assert_eq!(soon(refresh).await.unwrap().unwrap(), dec!(0.01));
        assert_eq!(soon(checking).await.unwrap(), TickCheck::Requote);
        assert_eq!(clob.seen.lock().unwrap().asked("DELETE "), 0, "nothing cancelled");
    }

    /// A tick read in progress when a refresh of that token starts (here the
    /// order library's own read: the tick wasn't cached) is not returned.
    /// The refresh reads Polymarket once that read is done, and the tick is
    /// read again from what the refresh set. Polymarket said 0.1¢ to the
    /// first read and 1¢ to the refresh: 1¢ comes back, and stays cached.
    #[tokio::test]
    async fn a_tick_read_in_progress_when_a_refresh_starts_is_read_again() {
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = Arc::new(executor(&clob.url).await);
        *clob.tick.lock().unwrap() = ok(r#"{"minimum_tick_size":0.001}"#);
        let held = Arc::new(Notify::new());
        *clob.tick_gate.lock().unwrap() = Some(Arc::clone(&held));
        let reading = {
            let ex = Arc::clone(&ex);
            tokio::spawn(async move { ex.sdk_tick(TOKEN).await.map_err(|e| e.to_string()) })
        };
        soon(clob.tick_asked.notified()).await;

        let refresh = started_refresh(&ex);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let read = clob.seen.lock().unwrap().asked("GET /tick-size");
        assert_eq!(read, 1, "the refresh reads once the read in progress is done");
        held.notify_one(); // the first read is answered 0.1¢
        soon(clob.tick_asked.notified()).await;
        *clob.tick.lock().unwrap() = ok(r#"{"minimum_tick_size":0.01}"#);
        *clob.tick_gate.lock().unwrap() = None;
        held.notify_one(); // the refresh's read is answered 1¢

        assert_eq!(soon(refresh).await.unwrap().unwrap(), dec!(0.01));
        assert_eq!(soon(reading).await.unwrap().unwrap(), dec!(0.01), "read again after the refresh");
        assert_eq!(ex.sdk_tick(TOKEN).await.unwrap(), dec!(0.01), "the refresh's tick stays cached");
        assert_eq!(clob.seen.lock().unwrap().asked("GET /tick-size"), 2);
    }

    /// A refresh dropped while its read is out (its call cancelled) leaves
    /// no old tick behind, and holds up nothing: the next order on the token
    /// reads the tick itself, and 0.215 (fine on the old 0.1¢ tick, off
    /// Polymarket's 1¢ one) is refused before it is sent.
    #[tokio::test]
    async fn a_dropped_tick_refresh_leaves_no_old_tick_and_holds_up_nothing() {
        let clob = FakeClob::start(found(), market("v1", false), false).await;
        let ex = Arc::new(executor(&clob.url).await);
        ex.learn_asset(TOKEN).await.unwrap();
        ex.set_tick(TOKEN, dec!(0.001)).unwrap(); // the old tick; Polymarket's is now 1¢
        *clob.tick_gate.lock().unwrap() = Some(Arc::new(Notify::new())); // never answers
        let refresh = started_refresh(&ex);
        soon(clob.tick_asked.notified()).await;
        refresh.abort();
        assert!(refresh.await.unwrap_err().is_cancelled());

        *clob.tick_gate.lock().unwrap() = None;
        let placed = soon(ex.place_buy_order(TOKEN, dec!(0.215), dec!(10))).await;
        assert!(placed.is_err(), "{placed:?}");
        assert_eq!(clob.seen.lock().unwrap().asked("POST /order"), 0, "nothing sent on the old tick");
        assert_eq!(ex.sdk_tick(TOKEN).await.unwrap(), dec!(0.01));
    }
}
