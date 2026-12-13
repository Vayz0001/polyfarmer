use crate::types::{Alert, AlertKind, AlertLevel};

use super::{MarketToggles, NotifySettings};

/// Whether the owner asked for `alert` on Discord. Per-market kinds need an
/// entry for the alert's market with that type on; whole-bot kinds follow the
/// global toggles. The hourly summary and other info or warnings never go out.
pub fn wants(settings: &NotifySettings, alert: &Alert) -> bool {
    let market = |on: fn(&MarketToggles) -> bool| {
        alert.market.as_deref().and_then(|id| settings.markets.get(id)).is_some_and(on)
    };
    match alert.kind {
        AlertKind::Fill => market(|t| t.fills),
        AlertKind::Paused | AlertKind::Expired => market(|t| t.pauses),
        AlertKind::OrderPlaced | AlertKind::OrderCancelled => market(|t| t.orders),
        AlertKind::Rejected => market(|t| t.errors),
        // Includes the market-scoped "Can't place" outage alert.
        AlertKind::Connection => settings.global.connection,
        AlertKind::Engine => settings.global.engine,
        AlertKind::Summary => false,
        AlertKind::Other => {
            settings.global.engine && alert.market.is_none() && matches!(alert.level, AlertLevel::Error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::GlobalToggles;

    const FARMED: &str = "0xabc";
    const KINDS: [AlertKind; 10] = [
        AlertKind::Fill,
        AlertKind::OrderPlaced,
        AlertKind::OrderCancelled,
        AlertKind::Paused,
        AlertKind::Expired,
        AlertKind::Rejected,
        AlertKind::Connection,
        AlertKind::Engine,
        AlertKind::Summary,
        AlertKind::Other,
    ];
    const LEVELS: [AlertLevel; 3] = [AlertLevel::Info, AlertLevel::Warn, AlertLevel::Error];

    /// The toggle that routes `kind`, as the Settings page names it. A match
    /// with no `_` arm, so a new kind can't be left out of this table.
    fn toggle(kind: AlertKind) -> &'static str {
        match kind {
            AlertKind::Fill => "fills",
            AlertKind::Paused | AlertKind::Expired => "pauses",
            AlertKind::OrderPlaced | AlertKind::OrderCancelled => "orders",
            AlertKind::Rejected => "errors",
            AlertKind::Connection => "connection",
            AlertKind::Engine | AlertKind::Other => "engine",
            AlertKind::Summary => "never",
        }
    }

    /// Settings with only `on` turned on, for market `FARMED` (per-market
    /// toggles) or globally.
    fn only(on: &str) -> NotifySettings {
        let mut s = NotifySettings {
            global: GlobalToggles {
                connection: on == "connection",
                engine: on == "engine",
                daily_summary: on == "daily_summary",
            },
            ..NotifySettings::default()
        };
        s.set_market(
            FARMED,
            MarketToggles {
                fills: on == "fills",
                pauses: on == "pauses",
                orders: on == "orders",
                errors: on == "errors",
            },
        );
        s
    }

    fn alert(level: AlertLevel, kind: AlertKind, market: Option<&str>) -> Alert {
        Alert::new(level, kind, market, "text")
    }

    #[test]
    fn each_kind_goes_out_only_under_its_own_toggle() {
        let toggles = ["fills", "pauses", "orders", "errors", "connection", "engine", "daily_summary"];
        for kind in KINDS {
            for on in toggles {
                for level in LEVELS {
                    for market in [Some(FARMED), None] {
                        let a = alert(level, kind, market);
                        let per_market = matches!(on, "fills" | "pauses" | "orders" | "errors");
                        let expected = toggle(kind) == on
                            && match kind {
                                AlertKind::Other => market.is_none() && matches!(level, AlertLevel::Error),
                                _ => !per_market || market.is_some(),
                            };
                        assert_eq!(wants(&only(on), &a), expected, "{kind:?} {level:?} {market:?} with {on} on");
                    }
                }
            }
        }
    }

    #[test]
    fn everything_is_off_by_default_and_for_an_unlisted_market() {
        let mut all_on = NotifySettings {
            global: GlobalToggles { connection: true, engine: true, daily_summary: true },
            ..NotifySettings::default()
        };
        all_on.set_market(FARMED, MarketToggles { fills: true, pauses: true, orders: true, errors: true });
        for kind in KINDS {
            for level in LEVELS {
                for market in [Some(FARMED), Some("0xother"), None] {
                    let a = alert(level, kind, market);
                    assert!(!wants(&NotifySettings::default(), &a), "default: {kind:?} {level:?} {market:?}");
                    if market == Some("0xother") && toggle(kind) != "connection" && toggle(kind) != "engine" {
                        assert!(!wants(&all_on, &a), "unlisted market: {kind:?} {level:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_summary_and_other_info_or_warnings_never_go_out() {
        let mut all_on = NotifySettings {
            global: GlobalToggles { connection: true, engine: true, daily_summary: true },
            ..NotifySettings::default()
        };
        all_on.set_market(FARMED, MarketToggles { fills: true, pauses: true, orders: true, errors: true });
        for market in [Some(FARMED), None] {
            for level in LEVELS {
                assert!(!wants(&all_on, &alert(level, AlertKind::Summary, market)));
            }
            for level in [AlertLevel::Info, AlertLevel::Warn] {
                assert!(!wants(&all_on, &alert(level, AlertKind::Other, market)));
            }
        }
        assert!(!wants(&all_on, &alert(AlertLevel::Error, AlertKind::Other, Some(FARMED))));
        assert!(wants(&all_on, &alert(AlertLevel::Error, AlertKind::Other, None)));
    }

    #[test]
    fn the_market_scoped_outage_alert_follows_the_connection_toggle() {
        let a = alert(AlertLevel::Warn, AlertKind::Connection, Some("0xnot-listed"));
        assert!(wants(&only("connection"), &a));
        assert!(!wants(&only("errors"), &a));
    }

    /// "Cancel confirmed" resolves a problem but is still an order event: it
    /// goes out under the Orders toggle and no other.
    #[test]
    fn a_resolving_cancel_follows_the_orders_toggle() {
        let mut a = alert(AlertLevel::Info, AlertKind::OrderCancelled, Some(FARMED));
        a.resolves = true;
        for on in ["fills", "pauses", "orders", "errors", "connection", "engine", "daily_summary"] {
            assert_eq!(wants(&only(on), &a), on == "orders", "with {on} on");
        }
    }

    #[test]
    fn a_market_id_in_any_case_matches_its_entry() {
        let a = alert(AlertLevel::Warn, AlertKind::Fill, Some("0xABC"));
        assert!(wants(&only("fills"), &a));
    }
}
