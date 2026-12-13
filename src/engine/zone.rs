//! Reward-zone math for the fallback price: where a bid still earns liquidity
//! rewards, and the highest price in that zone that is protected when the
//! preferred price is not. Pure functions over one token's book, used by
//! `quoter::evaluate_zoned` for markets with the fallback on.
//!
//! Polymarket scores an order by its distance `s` from the midpoint as
//! `((v - s) / v)^2`, with `v` the market's max spread, so an order exactly at
//! `mid - v` earns nothing. Polymarket doesn't publish the midpoint it uses
//! (a size-cutoff-adjusted one), so we estimate it two ways and only trust the
//! prices that are inside the band under both.

use crate::engine::executor::Executor;
use crate::engine::orderbook::TokenBook;
use eyre::{bail, Result};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

/// The widest max spread a reward program can have, in cents.
const MAX_SPREAD_CENTS: Decimal = dec!(50);
/// Reward min sizes above this are a bad reply, not a real program.
const MAX_MIN_SIZE_SHARES: Decimal = dec!(1000000);

/// A market's reward terms, validated: only [`ZoneTerms::new`] makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneTerms {
    /// In price units (0.03 for a 3 cent spread).
    max_spread: Decimal,
    min_size_shares: Decimal,
}

impl ZoneTerms {
    /// Terms from the program's max spread in cents (as Polymarket gives it)
    /// and its min size in shares. Refuses values no real program has.
    pub fn new(max_spread_cents: Decimal, min_size_shares: Decimal) -> Result<Self> {
        if max_spread_cents <= Decimal::ZERO || max_spread_cents > MAX_SPREAD_CENTS {
            bail!("reward max spread {max_spread_cents}c is outside (0, {MAX_SPREAD_CENTS}c]");
        }
        if min_size_shares < Decimal::ZERO || min_size_shares > MAX_MIN_SIZE_SHARES {
            bail!("reward min size {min_size_shares} shares is outside [0, {MAX_MIN_SIZE_SHARES}]");
        }
        Ok(Self { max_spread: max_spread_cents / dec!(100), min_size_shares })
    }
}

/// Other traders' USD at a bid level: the level less our own orders at that
/// price, never below zero. `None` on overflow.
fn others_bid_usd(price: Decimal, size: Decimal, own: &[(Decimal, Decimal)]) -> Option<Decimal> {
    let mine =
        own.iter().filter(|(p, _)| *p == price).try_fold(Decimal::ZERO, |acc, (_, usd)| acc.checked_add(*usd))?;
    Some(price.checked_mul(size)?.checked_sub(mine)?.max(Decimal::ZERO))
}

/// Other traders' shares at an ask level: the level less our bids on the
/// market's other outcome that show here (a bid there for `usd / q` shares at
/// `q` is an ask here at `1 - q`), never below zero. `None` on overflow.
fn others_ask_shares(price: Decimal, size: Decimal, other_outcome: &[(Decimal, Decimal)]) -> Option<Decimal> {
    let mut mine = Decimal::ZERO;
    for &(q, usd) in other_outcome {
        if Decimal::ONE.checked_sub(q)? == price {
            mine = mine.checked_add(usd.checked_div(q)?)?;
        }
    }
    Some(size.checked_sub(mine)?.max(Decimal::ZERO))
}

/// The midpoint of the best others' bid and the best others' ask, counting
/// only levels above zero and of at least `min_shares`, and only levels at or
/// inside the top of book `(bid, ask)`. `None` without both sides or on
/// overflow.
fn midpoint(
    book: &TokenBook,
    own: &[(Decimal, Decimal)],
    other_outcome: &[(Decimal, Decimal)],
    min_shares: Decimal,
    top: (Decimal, Decimal),
) -> Option<Decimal> {
    let mut best_bid: Option<Decimal> = None;
    for (&price, &size) in book.bids.iter().filter(|(&p, _)| p <= top.0) {
        let others = others_bid_usd(price, size, own)?;
        // Compared in USD: turning USD back into shares would round.
        let qualifies = others > Decimal::ZERO && others >= price.checked_mul(min_shares)?;
        if qualifies && best_bid.is_none_or(|b| price > b) {
            best_bid = Some(price);
        }
    }
    let mut best_ask: Option<Decimal> = None;
    for (&price, &size) in book.asks.iter().filter(|(&p, _)| p >= top.1) {
        let others = others_ask_shares(price, size, other_outcome)?;
        if others > Decimal::ZERO && others >= min_shares && best_ask.is_none_or(|a| price < a) {
            best_ask = Some(price);
        }
    }
    // Never crossed or locked: bid <= top bid < top ask <= ask.
    best_bid?.checked_add(best_ask?)?.checked_div(dec!(2))
}

/// `price` moved onto the tick grid by `round` (floor or ceil).
fn on_grid(price: Decimal, tick: Decimal, round: fn(&Decimal) -> Decimal) -> Option<Decimal> {
    round(&price.checked_div(tick)?).checked_mul(tick)
}

/// Where a bid earns rewards under every midpoint estimate, on the tick grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone {
    /// Lowest price a new order may take: the lowest grid price strictly
    /// above the lower edge, and at least one tick.
    entry_floor: Decimal,
    /// Highest price a new order may take: the highest grid price strictly
    /// below the upper edge.
    /// Below the entry floor when no new order may enter.
    entry_ceiling: Decimal,
    /// At or below this an order earns nothing under any estimate.
    exit_floor: Decimal,
    /// The grid and min size it was worked out for, which
    /// [`Zone::fallback`] searches with.
    tick: Decimal,
    min_size_shares: Decimal,
}

impl Zone {
    /// The zone from this token's book with our own orders left out: our bids
    /// on this token (`own`) and on the market's other outcome
    /// (`other_outcome`), which show here as asks; `(price, usd)` each.
    /// `None` only when it can't be known: no top of book, a crossed or
    /// locked one (read before ours are left out, from the prices the quoter
    /// works from), no level that meets the min size, a bad tick, or
    /// overflow. A level beyond the top of book is one the feed left behind:
    /// it counts for nothing. The entry band may be empty (estimates too far
    /// apart, or a tick too coarse): no new order may enter it, but the exit
    /// floor still tells which orders earn nothing.
    pub fn estimate(
        book: &TokenBook,
        own: &[(Decimal, Decimal)],
        other_outcome: &[(Decimal, Decimal)],
        terms: &ZoneTerms,
        tick: Decimal,
    ) -> Option<Self> {
        if tick <= Decimal::ZERO || tick >= Decimal::ONE {
            return None;
        }
        let top = (book.best_bid?, book.best_ask?);
        if top.0 >= top.1 {
            return None;
        }
        let raw = midpoint(book, own, other_outcome, Decimal::ZERO, top)?;
        let cutoff = midpoint(book, own, other_outcome, terms.min_size_shares, top)?;
        let (low_mid, high_mid) = (raw.min(cutoff), raw.max(cutoff));
        let spread = terms.max_spread;
        // One tick past the edge rounded outward: strictly inside, even when the
        // edge is on the grid (an order there earns nothing).
        let entry_floor = on_grid(high_mid.checked_sub(spread)?, tick, Decimal::floor)?.checked_add(tick)?.max(tick);
        let entry_ceiling = on_grid(low_mid.checked_add(spread)?, tick, Decimal::ceil)?.checked_sub(tick)?;
        let exit_floor = low_mid.checked_sub(spread)?;
        Some(Self { entry_floor, entry_ceiling, exit_floor, tick, min_size_shares: terms.min_size_shares })
    }

    /// [`Zone::estimate`] with none of our orders on the other outcome, and
    /// `None` too when no new order may enter the band.
    pub fn from_book(book: &TokenBook, own: &[(Decimal, Decimal)], terms: &ZoneTerms, tick: Decimal) -> Option<Self> {
        Self::estimate(book, own, &[], terms, tick).filter(|z| z.entry_floor <= z.entry_ceiling)
    }

    /// An order at `price` still earns: it is above the exit floor, so at
    /// least one midpoint estimate scores it. At or below the floor it earns
    /// nothing under any estimate.
    pub fn still_earns(&self, price: Decimal) -> bool {
        price > self.exit_floor
    }

    /// The highest price `p` in the entry band and in `[entry floor, target -
    /// tick]` where other traders' bids above `p` (up to the best bid, our own
    /// (`own`) never counted) hold at least `min_depth_usd`, and `order_usd`
    /// buys at least the reward min size, sized as the executor sizes it.
    /// `None` when there is no such price. Always above the exit floor.
    pub fn fallback(
        &self,
        book: &TokenBook,
        own: &[(Decimal, Decimal)],
        min_depth_usd: Decimal,
        order_usd: Decimal,
        target: Decimal,
    ) -> Option<Decimal> {
        let (tick, best_bid) = (self.tick, book.best_bid?);
        let highest = on_grid(target.checked_sub(tick)?, tick, Decimal::floor)?.min(self.entry_ceiling);
        // Tick indices: whole numbers, since both ends are on the grid.
        let mut lo = self.entry_floor.checked_div(tick)?;
        let mut hi = highest.checked_div(tick)?;
        // Both conditions only get harder as the price rises (less depth above it,
        // fewer shares for the same USD), so the protected prices run from the
        // floor up. An order too large to size at the floor (the lowest price, so
        // the most shares) has no fallback.
        let protected = |index: Decimal| -> Option<bool> {
            let price = index.checked_mul(tick)?;
            let shares = Executor::shares_from_usd(order_usd, price).ok()?;
            Some(shares >= self.min_size_shares && book.others_depth_between(price, best_bid, own) >= min_depth_usd)
        };
        if lo > hi || !protected(lo)? {
            return None;
        }
        // Invariant: `lo` is protected and nothing above `hi` is.
        while lo < hi {
            let mid = lo.checked_add(hi)?.checked_add(Decimal::ONE)?.checked_div(dec!(2))?.floor();
            if protected(mid)? {
                lo = mid;
            } else {
                hi = mid.checked_sub(Decimal::ONE)?;
            }
        }
        lo.checked_mul(tick)
    }
}

/// [`Zone::fallback`] in the zone [`Zone::from_book`] gives. `None` when there
/// is no such price or the zone is unknown.
pub fn fallback_price(
    book: &TokenBook,
    own: &[(Decimal, Decimal)],
    min_depth_usd: Decimal,
    order_usd: Decimal,
    tick: Decimal,
    target: Decimal,
    terms: &ZoneTerms,
) -> Option<Decimal> {
    Zone::from_book(book, own, terms, tick)?.fallback(book, own, min_depth_usd, order_usd, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)]) -> TokenBook {
        let mut b = TokenBook::default();
        b.bids.extend(bids.iter().copied());
        b.asks.extend(asks.iter().copied());
        b.best_bid = bids.iter().filter(|l| l.1 > dec!(0)).map(|l| l.0).max();
        b.best_ask = asks.iter().filter(|l| l.1 > dec!(0)).map(|l| l.0).min();
        b
    }

    fn terms(cents: Decimal, min_size: Decimal) -> ZoneTerms {
        ZoneTerms::new(cents, min_size).unwrap()
    }

    fn zone(b: &TokenBook, own: &[(Decimal, Decimal)], t: &ZoneTerms, tick: Decimal) -> Zone {
        Zone::from_book(b, own, t, tick).unwrap()
    }

    #[test]
    fn terms_take_cents_and_refuse_values_no_program_has() {
        let t = terms(dec!(3), dec!(50));
        assert_eq!((t.max_spread, t.min_size_shares), (dec!(0.03), dec!(50)));
        assert_eq!(terms(dec!(50), dec!(0)).max_spread, dec!(0.5));
        assert_eq!(terms(dec!(0.5), dec!(1000000)).max_spread, dec!(0.005));
        for (cents, size) in [(dec!(0), dec!(10)), (dec!(-1), dec!(10)), (dec!(50.01), dec!(10)), (dec!(3), dec!(-1))] {
            assert!(ZoneTerms::new(cents, size).is_err(), "{cents} {size}");
        }
        assert!(ZoneTerms::new(dec!(3), dec!(1000001)).is_err());
    }

    /// Mid 0.50, 3c spread: the edge 0.47 earns nothing, so entry starts at
    /// the next tick inside it and an order at the edge is out.
    #[test]
    fn the_band_sits_strictly_inside_the_zero_weight_edge() {
        let b = book(&[(dec!(0.48), dec!(100))], &[(dec!(0.52), dec!(100))]);
        let z = zone(&b, &[], &terms(dec!(3), dec!(0)), dec!(0.01));
        assert_eq!((z.entry_floor, z.entry_ceiling, z.exit_floor), (dec!(0.48), dec!(0.52), dec!(0.47)));
        assert!(z.still_earns(dec!(0.471)));
        assert!(!z.still_earns(dec!(0.47)));
        // Mid 0.505: the floor rounds up onto the grid, never down to the edge.
        let b = book(&[(dec!(0.49), dec!(100))], &[(dec!(0.52), dec!(100))]);
        assert_eq!(zone(&b, &[], &terms(dec!(3), dec!(0)), dec!(0.01)).entry_floor, dec!(0.48));
    }

    /// The owner's real book: tick 1c, 6.5c spread, 20 share min size, mid
    /// 0.21 under both estimates, so the edge is 0.145. A new order may take
    /// 0.15, the first grid price strictly inside it, where the depth ahead
    /// (~$108k) clears $100k; at 0.16 it is only ~$9k.
    #[test]
    fn a_new_order_may_sit_one_tick_inside_the_edge_owners_eisenkot_book() {
        let bids = [
            (dec!(0.20), dec!(30)),
            (dec!(0.19), dec!(34356)),
            (dec!(0.18), dec!(1826)),
            (dec!(0.17), dec!(14055)),
            (dec!(0.16), dec!(617873)),
            (dec!(0.15), dec!(288734)),
            (dec!(0.14), dec!(828)),
        ];
        let asks = [(dec!(0.22), dec!(292.43)), (dec!(0.23), dec!(620.1)), (dec!(0.24), dec!(3238.16))];
        let b = book(&bids, &asks);
        let tick = dec!(0.01);
        let t = terms(dec!(6.5), dec!(20));
        for usd in [dec!(10), dec!(3900)] {
            assert_eq!(fallback_price(&b, &[], dec!(100000), usd, tick, dec!(0.16), &t), Some(dec!(0.15)), "${usd}");
        }
        let z = zone(&b, &[], &t, tick);
        assert_eq!((z.entry_floor, z.entry_ceiling, z.exit_floor), (dec!(0.15), dec!(0.27), dec!(0.145)));
        // With a 6c spread both edges land on a tick (0.15 and 0.27): an order
        // there earns nothing, so neither is ever an entry.
        let t = terms(dec!(6), dec!(20));
        let z = zone(&b, &[], &t, tick);
        assert_eq!((z.entry_floor, z.entry_ceiling, z.exit_floor), (dec!(0.16), dec!(0.26), dec!(0.15)));
        assert!(!z.still_earns(dec!(0.15)));
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), tick, dec!(0.16), &t), None);
    }

    /// A thin best bid moves the raw mid but not the size-cutoff one: entry
    /// takes the stricter estimate, exit the looser.
    #[test]
    fn both_midpoint_estimates_bound_the_zone() {
        let b = book(&[(dec!(0.49), dec!(10)), (dec!(0.45), dec!(500))], &[(dec!(0.51), dec!(500))]);
        let z = zone(&b, &[], &terms(dec!(3), dec!(50)), dec!(0.01));
        // raw mid 0.50 -> entry floor 0.48; cutoff mid 0.48 -> exit floor 0.45.
        assert_eq!((z.entry_floor, z.exit_floor), (dec!(0.48), dec!(0.45)));
        assert!(z.still_earns(dec!(0.46)));
        assert!(!z.still_earns(dec!(0.45)));
        // An ask level below the min size is ignored by the cutoff estimate too.
        let b = book(&[(dec!(0.49), dec!(500))], &[(dec!(0.51), dec!(10)), (dec!(0.55), dec!(500))]);
        assert_eq!(zone(&b, &[], &terms(dec!(3), dec!(50)), dec!(0.01)).exit_floor, dec!(0.47));
    }

    /// Our own bids are no evidence of the market's mid: each level loses our
    /// USD at that price (two orders at one level add up), never below zero.
    #[test]
    fn our_own_bids_are_left_out_of_the_midpoint() {
        let asks = [(dec!(0.51), dec!(500))];
        let b = book(&[(dec!(0.49), dec!(100)), (dec!(0.45), dec!(500))], &asks);
        let t = terms(dec!(3), dec!(0));
        // All of 0.49 is ours (two orders): the best bid is 0.45, mid 0.48.
        let own = [(dec!(0.49), dec!(20)), (dec!(0.49), dec!(29)), (dec!(0.30), dec!(5))];
        assert_eq!(zone(&b, &own, &t, dec!(0.01)).exit_floor, dec!(0.45));
        // More of ours than the level holds still leaves it at zero, not below.
        assert_eq!(zone(&b, &[(dec!(0.49), dec!(100))], &t, dec!(0.01)).exit_floor, dec!(0.45));
        // Part of 0.49 is someone else's: it stays the best bid, mid 0.50...
        let own = [(dec!(0.49), dec!(40))];
        assert_eq!(zone(&b, &own, &t, dec!(0.01)).exit_floor, dec!(0.47));
        // ...but the other trader's 18 shares are below a 50 share cutoff.
        assert_eq!(zone(&b, &own, &terms(dec!(3), dec!(50)), dec!(0.01)).exit_floor, dec!(0.45));
    }

    #[test]
    fn a_book_with_no_usable_mid_has_no_zone() {
        let t = terms(dec!(3), dec!(50));
        let tick = dec!(0.01);
        let unknown = [
            book(&[], &[]),
            book(&[(dec!(0.49), dec!(100))], &[]),
            book(&[], &[(dec!(0.51), dec!(100))]),
            book(&[(dec!(0.52), dec!(100))], &[(dec!(0.50), dec!(100))]), // crossed
            book(&[(dec!(0.50), dec!(100))], &[(dec!(0.50), dec!(100))]), // locked
            book(&[(dec!(0.49), dec!(0))], &[(dec!(0.51), dec!(0))]),     // zero-size levels
            book(&[(dec!(0.49), dec!(10))], &[(dec!(0.51), dec!(500))]),  // no bid meets the min size
        ];
        for b in &unknown {
            assert_eq!(Zone::from_book(b, &[], &t, tick), None, "{b:?}");
            assert_eq!(fallback_price(b, &[], dec!(0), dec!(50), tick, dec!(0.45), &t), None);
        }
        let b = book(&[(dec!(0.49), dec!(100))], &[(dec!(0.51), dec!(100))]);
        for bad_tick in [dec!(0), dec!(-0.01), dec!(1)] {
            assert_eq!(Zone::from_book(&b, &[], &t, bad_tick), None);
        }
        // Estimates further apart than two spreads share no band.
        let b = book(&[(dec!(0.60), dec!(1)), (dec!(0.40), dec!(500))], &[(dec!(0.62), dec!(500))]);
        assert_eq!(Zone::from_book(&b, &[], &terms(dec!(3), dec!(50)), tick), None);
    }

    /// Best bid 0.50 ($50), 0.48 ($48), 0.47 ($470), an empty 0.45; ask 0.52.
    fn ladder() -> TokenBook {
        let bids = [(dec!(0.50), dec!(100)), (dec!(0.48), dec!(100)), (dec!(0.47), dec!(1000)), (dec!(0.45), dec!(0))];
        book(&bids, &[(dec!(0.52), dec!(100))])
    }

    #[test]
    fn the_fallback_is_the_highest_protected_price_in_the_zone() {
        let t = terms(dec!(4), dec!(0));
        let tick = dec!(0.01);
        // Mid 0.51, 4c: zone floor 0.48. Depth above 0.49 and 0.48 is $50.
        assert_eq!(fallback_price(&ladder(), &[], dec!(50), dec!(10), tick, dec!(0.50), &t), Some(dec!(0.49)));
        assert_eq!(fallback_price(&ladder(), &[], dec!(60), dec!(10), tick, dec!(0.50), &t), None);
        assert_eq!(fallback_price(&ladder(), &[], dec!(0), dec!(10), tick, dec!(0.49), &t), Some(dec!(0.48)));
        // Our own order at a level others share counts nothing; two at one level add up.
        let own = [(dec!(0.50), dec!(10)), (dec!(0.50), dec!(15))];
        assert_eq!(fallback_price(&ladder(), &own, dec!(50), dec!(10), tick, dec!(0.50), &t), None);
        assert_eq!(fallback_price(&ladder(), &own, dec!(25), dec!(10), tick, dec!(0.50), &t), Some(dec!(0.49)));
        // Target at or below the entry floor: nothing in range.
        assert_eq!(fallback_price(&ladder(), &[], dec!(0), dec!(10), tick, dec!(0.48), &t), None);
        assert_eq!(fallback_price(&ladder(), &[], dec!(0), dec!(10), tick, dec!(0.30), &t), None);
    }

    /// The min size is checked on shares as the executor rounds them.
    #[test]
    fn the_min_size_is_met_on_rounded_shares() {
        let t = terms(dec!(5), dec!(50));
        let bids = [(dec!(0.40), dec!(1000)), (dec!(0.35), dec!(1000))];
        let b = book(&bids, &[(dec!(0.42), dec!(1000))]);
        // Zone floor 0.37. $18.998 / 0.38 = 49.9947 -> 49.99 shares: too few.
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(18.998), dec!(0.01), dec!(0.39), &t), Some(dec!(0.37)));
        // $18.9982 / 0.38 = 49.9953 -> 50.00: exactly the min size, so it qualifies.
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(18.9982), dec!(0.01), dec!(0.39), &t), Some(dec!(0.38)));
    }

    /// A band one tick wide, (0.495, 0.505): only 0.50 is strictly inside it,
    /// so a target below it has no fallback.
    #[test]
    fn a_band_one_tick_wide_holds_only_the_price_strictly_inside_it() {
        let b = book(&[(dec!(0.49), dec!(1000))], &[(dec!(0.51), dec!(1000))]);
        let t = terms(dec!(0.5), dec!(0));
        let one_price = Zone {
            entry_floor: dec!(0.50),
            entry_ceiling: dec!(0.50),
            exit_floor: dec!(0.495),
            tick: dec!(0.01),
            min_size_shares: dec!(0),
        };
        assert_eq!(Zone::from_book(&b, &[], &t, dec!(0.01)), Some(one_price));
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), dec!(0.01), dec!(0.48), &t), None);
        // The same band fits a finer tick.
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), dec!(0.001), dec!(0.499), &t), Some(dec!(0.498)));
    }

    /// A tick too coarse for the band, (0.50, 0.51) on a 1c grid: no grid
    /// price is strictly inside, so no new order may enter, though the exit
    /// floor is still known. A finer tick fits.
    #[test]
    fn a_coarse_tick_with_no_price_strictly_inside_the_band_has_no_fallback() {
        let b = book(&[(dec!(0.49), dec!(1000))], &[(dec!(0.52), dec!(1000))]);
        let t = terms(dec!(0.5), dec!(0));
        let z = Zone::estimate(&b, &[], &[], &t, dec!(0.01)).unwrap();
        assert_eq!((z.entry_floor, z.entry_ceiling, z.exit_floor), (dec!(0.51), dec!(0.50), dec!(0.50)));
        assert_eq!(Zone::from_book(&b, &[], &t, dec!(0.01)), None);
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), dec!(0.01), dec!(0.51), &t), None);
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), dec!(0.001), dec!(0.505), &t), Some(dec!(0.504)));
    }

    /// Near zero the band reaches below the grid: the floor is one tick, never 0.
    #[test]
    fn the_fallback_is_never_below_one_tick() {
        let b = book(&[(dec!(0.02), dec!(5000)), (dec!(0.01), dec!(5000))], &[(dec!(0.04), dec!(5000))]);
        let t = terms(dec!(5), dec!(0));
        assert_eq!(zone(&b, &[], &t, dec!(0.01)).entry_floor, dec!(0.01));
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(1), dec!(0.01), dec!(0.02), &t), Some(dec!(0.01)));
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(1), dec!(0.01), dec!(0.01), &t), None);
    }

    /// Our bid on the other outcome at `q` shows here as an ask at `1 - q` for
    /// the same shares (`usd / q`). It is no evidence of the midpoint either:
    /// each ask level loses it (two at one level add up), never below zero.
    #[test]
    fn our_bids_on_the_other_outcome_are_left_out_of_the_asks() {
        let (t, tick) = (terms(dec!(3), dec!(0)), dec!(0.01));
        // Ask 0.51 is 100 shares; others also ask 0.53.
        let b = book(&[(dec!(0.49), dec!(500))], &[(dec!(0.51), dec!(100)), (dec!(0.53), dec!(500))]);
        let est = |other: &[(Decimal, Decimal)], t: &ZoneTerms| Zone::estimate(&b, &[], other, t, tick).unwrap();
        // None of ours there: the zone from_book gives, mid 0.50.
        assert_eq!(Zone::estimate(&b, &[], &[], &t, tick), Zone::from_book(&b, &[], &t, tick));
        assert_eq!(est(&[], &t).exit_floor, dec!(0.47));
        // All of 0.51 is ours (No bids at 0.49 for 100 shares): mid 0.51.
        for ours in [vec![(dec!(0.49), dec!(49))], vec![(dec!(0.49), dec!(24.5)); 2], vec![(dec!(0.49), dec!(98))]] {
            let z = est(&ours, &t);
            assert_eq!((z.entry_floor, z.exit_floor), (dec!(0.49), dec!(0.48)), "{ours:?}");
            // A fallback at 0.48 would earn only by our own order's count.
            assert_eq!(z.fallback(&b, &[], dec!(0), dec!(10), dec!(0.49)), None);
        }
        assert_eq!(fallback_price(&b, &[], dec!(0), dec!(10), tick, dec!(0.49), &t), Some(dec!(0.48)));
        // 60 of the 100 shares are ours: others still ask 0.51...
        let part = [(dec!(0.49), dec!(29.4))];
        assert_eq!(est(&part, &t).entry_floor, dec!(0.48));
        // ...but their 40 shares are below a 50 share cutoff.
        assert_eq!(est(&part, &terms(dec!(3), dec!(50))).entry_floor, dec!(0.49));
        // One at a price whose mirror is no ask level changes nothing.
        assert_eq!(est(&[(dec!(0.30), dec!(30))], &t), est(&[], &t));
    }

    /// The estimates too far apart to share a band, or a tick too coarse for
    /// it: no new order may enter, but the exit floor is still known, so an
    /// order resting at or below it is known to earn nothing.
    #[test]
    fn the_exit_floor_is_known_with_an_empty_entry_band() {
        let tick = dec!(0.01);
        let b = book(&[(dec!(0.60), dec!(1)), (dec!(0.40), dec!(500))], &[(dec!(0.62), dec!(500))]);
        let t = terms(dec!(3), dec!(50));
        assert_eq!(Zone::from_book(&b, &[], &t, tick), None);
        // Raw mid 0.61, size-cutoff mid 0.51: it still earns above 0.48.
        let z = Zone::estimate(&b, &[], &[], &t, tick).unwrap();
        assert_eq!(z.exit_floor, dec!(0.48));
        assert!(z.still_earns(dec!(0.49)) && !z.still_earns(dec!(0.48)));
        assert_eq!(z.fallback(&b, &[], dec!(0), dec!(50), dec!(0.59)), None);

        let b = book(&[(dec!(0.49), dec!(1000))], &[(dec!(0.51), dec!(1000))]);
        let z = Zone::estimate(&b, &[], &[], &terms(dec!(0.5), dec!(0)), tick).unwrap();
        assert_eq!(z.exit_floor, dec!(0.495));
        assert_eq!(z.fallback(&b, &[], dec!(0), dec!(10), dec!(0.48)), None);
    }

    /// Whether the book is crossed is read from its top of book (the prices
    /// the quoter works from), before our own orders are left out: leaving
    /// ours out can't make a locked book usable. A level beyond the top is
    /// one the feed left behind and counts for nothing.
    #[test]
    fn a_crossed_book_is_read_from_the_top_of_book_before_ours_are_left_out() {
        let (t, tick) = (terms(dec!(3), dec!(0)), dec!(0.01));
        // Locked at 0.50: the bid there all ours, or the ask there all ours.
        let b = book(
            &[(dec!(0.50), dec!(100)), (dec!(0.48), dec!(100))],
            &[(dec!(0.50), dec!(100)), (dec!(0.52), dec!(100))],
        );
        assert_eq!(Zone::estimate(&b, &[(dec!(0.50), dec!(50))], &[], &t, tick), None);
        assert_eq!(Zone::estimate(&b, &[], &[(dec!(0.50), dec!(50))], &t, tick), None);
        // Crossed by its top of book, whatever its levels say; or no top at all.
        let mut b = book(&[(dec!(0.48), dec!(100))], &[(dec!(0.52), dec!(100))]);
        b.best_ask = Some(dec!(0.47));
        assert_eq!(Zone::estimate(&b, &[], &[], &t, tick), None);
        b.best_ask = None;
        assert_eq!(Zone::estimate(&b, &[], &[], &t, tick), None);
        // Levels beyond a top of 0.49 / 0.51 are stale: mid 0.50.
        let mut b = book(
            &[(dec!(0.55), dec!(100)), (dec!(0.49), dec!(100))],
            &[(dec!(0.45), dec!(100)), (dec!(0.51), dec!(100))],
        );
        (b.best_bid, b.best_ask) = (Some(dec!(0.49)), Some(dec!(0.51)));
        assert_eq!(Zone::estimate(&b, &[], &[], &t, tick).unwrap().exit_floor, dec!(0.47));
    }

    /// Small deterministic generator, so the random books are the same every run.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        fn dec(&mut self, n: u64, scale: u32) -> Decimal {
            Decimal::new(i64::try_from(self.below(n)).unwrap(), scale)
        }
    }

    /// Reference: try every tick below the target, straight from the definition.
    fn naive(
        b: &TokenBook,
        own: &[(Decimal, Decimal)],
        min_depth: Decimal,
        usd: Decimal,
        tick: Decimal,
        target: Decimal,
        t: &ZoneTerms,
    ) -> Option<Decimal> {
        let z = Zone::from_book(b, own, t, tick)?;
        let best_bid = b.best_bid?;
        let mut found = None;
        let mut p = tick;
        while p < target {
            if p >= z.entry_floor
                && p <= z.entry_ceiling
                && Executor::shares_from_usd(usd, p).unwrap() >= t.min_size_shares
            {
                let depth: Decimal = b
                    .bids
                    .iter()
                    .filter(|(&q, _)| q > p && q <= best_bid)
                    .map(|(&q, &s)| {
                        (q * s - own.iter().filter(|o| o.0 == q).map(|o| o.1).sum::<Decimal>()).max(dec!(0))
                    })
                    .sum();
                if depth >= min_depth {
                    found = Some(p);
                }
            }
            p += tick;
        }
        found
    }

    #[test]
    fn the_fallback_matches_a_scan_of_every_tick_on_random_books() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut found = 0;
        for (tick, scale) in [(dec!(0.01), 2), (dec!(0.001), 3), (dec!(0.0001), 4)] {
            let grid = 10_u64.pow(scale);
            for _ in 0..400 {
                // Levels within 5c of a random mid, where reward bands are.
                let mid = 2 + rng.below(grid - 3);
                let window = grid / 20;
                let reach = 1 + rng.below(window);
                let level = |rng: &mut Rng, lo: u64, hi: u64| {
                    Decimal::new(i64::try_from(lo + rng.below(hi - lo + 1)).unwrap(), scale)
                };
                let bids: Vec<_> = (0..rng.below(8))
                    .map(|_| (level(&mut rng, mid.saturating_sub(window).max(1), mid - 1), rng.dec(500, 0)))
                    .collect();
                let asks: Vec<_> = (0..1 + rng.below(4))
                    .map(|_| (level(&mut rng, mid, (mid + window).min(grid - 1)), rng.dec(500, 0)))
                    .collect();
                let b = book(&bids, &asks);
                let own: Vec<_> = (0..rng.below(4))
                    .filter_map(|_| bids.get(usize::try_from(rng.below(8)).unwrap()).map(|l| (l.0, rng.dec(10000, 2))))
                    .collect();
                let target = b
                    .best_bid
                    .map_or(tick, |bb| (bb - Decimal::new(i64::try_from(rng.below(reach)).unwrap(), scale)).max(tick));
                let t = terms(rng.dec(100, 1).max(dec!(0.1)), rng.dec(150, 0));
                let (min_depth, usd) = (rng.dec(150, 0), rng.dec(10000, 2).max(dec!(1)));
                let fast = fallback_price(&b, &own, min_depth, usd, tick, target, &t);
                assert_eq!(
                    fast,
                    naive(&b, &own, min_depth, usd, tick, target, &t),
                    "{b:?} own {own:?} target {target} {t:?} depth {min_depth} usd {usd}"
                );
                if let Some(p) = fast {
                    assert!(p >= tick && p < target);
                    found += 1;
                }
            }
        }
        assert!(found > 100, "too few books had a fallback to compare: {found}");
    }
}
