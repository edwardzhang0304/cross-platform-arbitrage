//! Optional, read-only collateral verification. One state per bound Lighter
//! worker. It never feeds the submission clock, nonce or forced REST path.
use super::*;
use futures_util::FutureExt;
use std::{future::Future, time::Duration};
use tokio::{task::JoinHandle, time::Instant};

const INTERVAL: Duration = Duration::from_secs(2);
// Place the read between account polls, leaving enough TTL for a second
// poll even when the service's 250 ms tick delays both polls slightly.
const POLL_OFFSET: Duration = Duration::from_millis(650);
const TIMEOUT: Duration = Duration::from_millis(950);

// A valuation mismatch is recoverable. Missing order/risk evidence and
// unsupported cross exposure must not be reinterpreted as a valuation gap.
pub(super) fn eligible_positions(account: &Value) -> bool {
    account["positions"].as_array().is_some_and(|rows| {
        rows.iter().all(|row| {
            let Ok(q) = decimal(&row["position"]) else {
                return false;
            };
            let Ok(m) = decimal(&row["allocated_margin"]) else {
                return false;
            };
            q >= Decimal::ZERO
                && m >= Decimal::ZERO
                && (integer(&row["margin_mode"]) == Some(1)
                    || (integer(&row["margin_mode"]) == Some(0) && q.is_zero() && m.is_zero()))
                && decimal(&row["unrealized_pnl"]).is_ok()
                && [
                    "open_order_count",
                    "pending_order_count",
                    "position_tied_order_count",
                ]
                .iter()
                .all(|&k| row.get(k).is_none_or(|v| integer(v) == Some(0)))
        })
    })
}

#[derive(Default)]
pub(super) struct MarginRecheck {
    next: Option<Instant>,
    task: Option<JoinHandle<Option<(u64, Value)>>>,
    verified: Option<AccountEvidence>,
}

impl Drop for MarginRecheck {
    fn drop(&mut self) {
        self.clear();
    }
}

impl MarginRecheck {
    pub(super) fn clear(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.verified = None;
        // Keep the rate limit even if a good frame briefly interrupted a gap.
    }

    pub(super) fn observe<F>(
        &mut self,
        config: &InventoryConfig,
        stream: AccountEvidence,
        request: impl FnOnce() -> F,
    ) -> AccountEvidence
    where
        F: Future<Output = Result<(u64, Value)>> + Send + 'static,
    {
        // Never override a known balance (including zero), a cross position
        // or an order in flight. Keep the stream for exits on any failure.
        let Some(m) = &stream.entry_margin else {
            self.clear();
            return stream;
        };
        if !m.isolated_only
            || m.reported_available.is_none()
            || !stream.isolated
            || !stream.authenticated
            || stream.leverage != config.leverage
            || stream.open_orders != 0
            || stream.equity <= Decimal::ZERO
            || m.collateral.is_some_and(|c| c <= Decimal::ZERO)
            || m.allocated_margin.is_none_or(|a| a < Decimal::ZERO)
            || m.unrealized_pnl.is_none()
            || m.position_value.is_none()
            || (stream.position_units != 0 && m.mark_price.is_none())
        {
            self.clear();
            return stream;
        }

        if let Some(task) = self.task.as_mut()
            && let Some(done) = task.now_or_never()
        {
            self.task = None;
            self.verified = done
                .ok()
                .flatten()
                .and_then(|(sent, body)| verified_rest(config, sent, &body).ok());
            if self.verified.is_none() {
                self.next = Some(Instant::now() + Duration::from_secs(5));
            }
        }

        // Start about halfway between one-second account polls. Never wait for
        // the network on the order worker, including during an exchange outage.
        let now = Instant::now();
        let start = (now + POLL_OFFSET).max(self.next.unwrap_or(now));
        if m.collateral.is_none()
            && self.task.is_none()
            && start <= now + Duration::from_millis(750)
        {
            self.next = Some(start + INTERVAL);
            let fetch = request();
            self.task = Some(tokio::spawn(async move {
                tokio::time::sleep_until(start).await;
                let sent = crate::domain::now_ms();
                let (server, body) = tokio::time::timeout(TIMEOUT, fetch).await.ok()?.ok()?;
                let received = crate::domain::now_ms();
                verify_submission_clock(Some((sent, server, received)), received).ok()?;
                Some((sent, body))
            }));
        }

        let Some(rest) = &self.verified else {
            return stream;
        };
        // Keep the original request timestamp and at least one poll of TTL.
        // The target's allocation must still match the snapshot. Never replace
        // current position, liquidation, mark or PnL data with an older read.
        let age = stream.observed_ms.checked_sub(rest.observed_ms);
        if age.is_none_or(|age| age.saturating_add(1000) > config.account_max_age_ms)
            || stream.position_units != rest.position_units
            || stream.account != rest.account
            || stream.leverage != rest.leverage
            || rest.entry_margin.as_ref().is_none_or(|r| {
                m.allocated_margin != r.allocated_margin
                    || m.initial_margin_fraction != r.initial_margin_fraction
                    || m.spendable()
                        .zip(r.spendable())
                        .is_some_and(|(live, prior)| live < prior)
            })
        {
            self.verified = None;
            return stream;
        }
        if m.collateral.is_some() {
            return stream;
        }
        // Only supply the missing cash evidence. Respect both venue caps
        // and use the older timestamp so a cache hit never renews its TTL.
        let mut checked = stream;
        checked.observed_ms = rest.observed_ms;
        checked.free_margin = checked.free_margin.min(rest.free_margin);
        if let (Some(dst), Some(src)) = (&mut checked.entry_margin, &rest.entry_margin) {
            dst.collateral = src.collateral;
            dst.reported_available = Some(checked.free_margin);
        }
        checked
    }
}

fn verified_rest(config: &InventoryConfig, sent: u64, body: &Value) -> Result<AccountEvidence> {
    let index = config
        .lighter_account_index
        .context("unbound Lighter account")?;
    let accounts = body["accounts"].as_array().context("missing accounts")?;
    ensure!(
        integer(&body["code"]) == Some(200)
            && accounts.len() == 1
            && integer(&accounts[0]["index"]) == Some(index)
            && rh_identity(&accounts[0], &["index", "account_index"])? == index,
        "ambiguous Lighter account"
    );
    let a = &accounts[0];
    ensure!(
        eligible_positions(a)
            && [
                "pending_order_count",
                "total_order_count",
                "total_isolated_order_count",
                "open_order_count"
            ]
            .iter()
            .all(|&k| a.get(k).is_none_or(|v| integer(v) == Some(0))),
        "unverified Lighter exposure"
    );
    let positions = a["positions"].as_array().context("missing positions")?;
    let market = config.market.lighter_market_id() as i64;
    let mut found = false;
    for p in positions {
        let id = integer(&p["market_id"]).context("missing Lighter market")?;
        let quantity = decimal(&p["position"])?;
        ensure!(
            (id == market) == (p["symbol"] == config.market.lighter_symbol()),
            "conflicting Lighter market"
        );
        if id == market {
            ensure!(
                !found
                    && integer(&p["open_order_count"]) == Some(0)
                    && integer(&p["pending_order_count"]) == Some(0)
                    && (quantity.is_zero() || matches!(integer(&p["sign"]), Some(-1 | 1))),
                "unverified Lighter market or orders"
            );
            found = true;
        }
    }
    ensure!(found, "missing Lighter market");
    let rest = lighter_account_evidence(config, false, sent, a)?;
    require_isolated_setting(&rest, config.leverage)?;
    let m = rest
        .entry_margin
        .as_ref()
        .context("missing Lighter margin")?;
    ensure!(
        rest.equity > Decimal::ZERO
            && m.spendable().is_some()
            && m.allocated_margin.is_some_and(|v| v >= Decimal::ZERO)
            && m.unrealized_pnl.is_some()
            && m.position_value.is_some()
            && (rest.position_units == 0 || m.mark_price.is_some()),
        "incomplete Lighter margin"
    );
    Ok(rest)
}

#[cfg(test)]
#[path = "lighter_margin_recheck_tests.rs"]
mod tests;
