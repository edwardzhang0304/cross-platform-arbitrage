//! Lighter market IOCs protect the quantity-weighted execution price for one
//! order. Preserve the original executions for position and cost accounting.
use super::{Fill, OrderRequest, Side, Snapshot, Venue};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

/// The caller also checks terminal history completeness and exchange time.
/// A lookup may overlap saved fills or contain just the next increment.
pub(super) fn verify(s: &Snapshot, r: &OrderRequest, fills: &[Fill]) -> Result<()> {
    ensure!(r.venue == Venue::Lighter && !r.id.is_empty() && r.units > 0
        && r.limit > Decimal::ZERO && r.limit <= Decimal::from(i32::MAX),
        "invalid Lighter market request");
    let wire = s.config.market.protected_price(Venue::Lighter, r.limit, r.side == Side::Buy)?;
    let mut unique = BTreeMap::new();
    let mut units = 0i64;
    let mut value = Decimal::ZERO;
    let known = s.fills.values().filter(|f| f.order_id == r.id);
    for f in known.chain(fills) {
        ensure!(f.venue == Venue::Lighter && f.order_id == r.id && f.side == r.side
            && !f.id.is_empty() && f.units > 0 && f.price > Decimal::ZERO
            && f.units % s.config.market.venue_step(f.venue) == 0,
            "invalid Lighter market execution");
        if let Some(old) = unique.insert(f.id.as_str(), f) {
            ensure!(f == old, "conflicting Lighter market execution");
            continue;
        }
        ensure!(f.units <= r.units - units, "Lighter market order overfilled");
        units += f.units;
        value = f.price.checked_mul(Decimal::from(f.units))
            .and_then(|cost| value.checked_add(cost)).context("Lighter execution value overflow")?;
    }
    // No division or display rounding. Unfilled IOC quantity carries no value
    // and a separate repair cannot subsidize this order's execution price.
    let bound = wire.checked_mul(Decimal::from(units)).context("Lighter price bound overflow")?;
    ensure!(if r.side == Side::Buy { value <= bound } else { value >= bound },
        "Lighter order VWAP exceeds execution protection");
    Ok(())
}
