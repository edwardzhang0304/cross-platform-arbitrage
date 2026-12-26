//! Account-worker read optimizations for OPENAI parallel entries. Neither a
//! speculative fill page nor a missing order can authorize a submission.
use super::*;
use std::future::Future;
use venue::{EntryStep, timed_entry_step};

/// Consume only a mandatory server-dated reconciliation that was explicitly
/// handed off by this dispatch. Other reads and every submission clear it.
/// The caller still checks the expected quantity, available cash, price,
/// leverage, risk and clock before signing and again checks risk at dispatch.
pub(super) fn take_lighter_preflight(
    cache: &mut Option<AccountEvidence>,
    config: &InventoryConfig,
    request: &OrderRequest,
    handoff: Option<u64>,
    clock: Option<(u64, u64, u64)>,
    now: u64,
) -> Option<AccountEvidence> {
    let account = cache.take()?;
    let (sent, _, received) = clock?;
    if !config.market.is_openai()
        || request.venue != Venue::Lighter
        || request.reduce_only
        || account.venue != Venue::Lighter
        || account.account != config.lighter_account
        || !account.authenticated
        || handoff != Some(sent)
        || account.observed_ms != sent
        || received > request.created_ms
        || request.created_ms > now
        || now.saturating_sub(sent) > config.account_max_age_ms
        || verify_submission_clock(clock, now).is_err()
    {
        return None;
    }
    Some(account)
}

/// A short first-page read is useful only for a just-sent entry. Old requests
/// always follow the exhaustive history and signed-expiry reconciliation path.
pub(super) fn fast_lookup(
    config: &InventoryConfig,
    request: &OrderRequest,
    expected: Option<i64>,
    now: u64,
) -> bool {
    config.market.is_openai()
        && venue::checked_entry(request, expected)
        && now
            .checked_sub(request.created_ms)
            .is_some_and(|age| age < execution::parallel_entry::TOTAL_WINDOW_MS)
}

/// Poll both authenticated reads together. No detached task can consume a
/// later attempt's budget. Drop the speculative fill request if an order is
/// missing, or if the venue has independently established zero execution.
pub(super) async fn read_pair<O, F>(
    orders: impl Future<Output = Result<O>>,
    fills: impl Future<Output = Result<F>>,
    needs_fills: impl FnOnce(&O) -> bool,
) -> Result<(O, Option<F>)> {
    let orders = timed_entry_step(EntryStep::Orders, orders);
    let fills = timed_entry_step(EntryStep::Fills, fills);
    tokio::pin!(orders, fills);
    let (order, early) = tokio::select! {
        biased;
        order = &mut orders => (order?, None),
        page = &mut fills => (orders.await?, Some(page)),
    };
    if !needs_fills(&order) {
        return Ok((order, None));
    }
    let rows = match early {
        Some(rows) => rows?,
        None => fills.await?,
    };
    Ok((order, Some(rows)))
}

/// Overlapping reads can observe the same IOC crossing from active to
/// inactive. Keep the active observation in that case, then recheck by ID.
pub(super) fn latest_lighter_order(
    active: &Value,
    inactive: &Value,
    config: &InventoryConfig,
    account: i64,
    request: &OrderRequest,
) -> Result<Option<BoundLighterOrder>> {
    let current = bound_lighter_order(active, config, account, request)?;
    let past = bound_lighter_order(inactive, config, account, request)?;
    if let (Some(a), Some(b)) = (&current, &past) {
        ensure!(
            a.order_index == b.order_index,
            "conflicting Lighter order identities"
        );
    }
    Ok(current.or(past))
}

#[cfg(test)]
#[path = "live_entry_reads_tests.rs"]
mod tests;
