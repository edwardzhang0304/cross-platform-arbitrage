use super::*;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;

#[derive(Debug, Clone, serde::Serialize)]
pub struct SamplingProgress {
    pub continuity_active: bool,
    pub covered_ms: u64,
    pub required_ms: u64,
    pub ready: bool,
}

/// Statistical coverage only: a real observation represents at most two sample
/// periods. This never changes book/account freshness or synthesizes quotes.
pub fn sampling_progress(s: &Snapshot, now: u64) -> SamplingProgress {
    let start = now.saturating_sub(s.config.mean_window_ms);
    let mut covered_ms = 0;
    let mut previous: Option<u64> = None;
    for &(t, _) in &s.samples {
        if t > now {
            continue;
        }
        if let Some(p) = previous {
            let end = t.min(p + s.config.sample_ms * 2);
            covered_ms += end.saturating_sub(p.max(start));
        }
        previous = Some(t);
    }
    if let Some(p) = previous {
        covered_ms += now
            .min(p + s.config.sample_ms * 2)
            .saturating_sub(p.max(start));
    }
    // Once initialized, retain the established mean across maintenance gaps
    // while at least half the window of genuine recent observations remains.
    // Initial startup requires 95% of the configured window; quote freshness is separate.
    let required_ms = s.config.mean_window_ms * if s.mean_initialized { 50 } else { 95 } / 100;
    let continuity_active = covered_ms < required_ms
        && s.mean_initialized
        && s.continuity_mean
            .is_some_and(|(t, _)| now >= t && now - t <= s.config.mean_window_ms);
    SamplingProgress {
        continuity_active,
        covered_ms,
        required_ms,
        ready: covered_ms >= required_ms || continuity_active,
    }
}

pub fn reference_mean(s: &Snapshot, now: u64) -> Option<Decimal> {
    reference_mean_for(s, now, Direction::LighterLong)
}

pub fn reference_mean_for(s: &Snapshot, now: u64, direction: Direction) -> Option<Decimal> {
    let values: Vec<_> = s
        .samples
        .iter()
        .filter(|(t, _)| *t <= now && *t >= now.saturating_sub(s.config.mean_window_ms))
        .map(|(_, x)| *x * Decimal::from(direction.sign()))
        .collect();
    let rolling = (!values.is_empty())
        .then(|| values.iter().copied().sum::<Decimal>() / Decimal::from(values.len()));
    if sampling_progress(s, now).continuity_active {
        // A maintenance gap must not lower the entry threshold. Retain the
        // established mean or the current rolling estimate, whichever is higher.
        let baseline = s.continuity_mean.unwrap().1 * Decimal::from(direction.sign());
        Some(rolling.map_or(baseline, |m| m.max(baseline)))
    } else {
        rolling
    }
}

/// Opening rules and the monitor use exactly the same raw Bid−Ask history.
/// Historical non-accumulation policies retain their original midpoint rules.
pub fn entry_reference_mean_for(s: &Snapshot, now: u64, direction: Direction) -> Option<Decimal> {
    if s.config.moving_spread { return None; }
    if s.config.accumulation.is_some() {
        s.entry_mean.mean(now, s.config.mean_window_ms, direction)
    } else {
        reference_mean_for(s, now, direction)
    }
}

pub fn entry_sampling_progress(s: &Snapshot, now: u64) -> SamplingProgress {
    if s.config.moving_spread { return moving::progress(s, now); }
    if s.config.accumulation.is_some() {
        s.entry_mean.progress(now, s.config.mean_window_ms)
    } else {
        sampling_progress(s, now)
    }
}

pub fn observe_entry_mean(s: &mut Snapshot, books: &[Book; 2], now: u64) -> bool {
    let sampled = s.entry_mean.observe(books, now, s.config.book_max_age_ms, s.config.mean_window_ms);
    if sampled && s.config.moving_spread { moving::observe(s, books, now); }
    sampled
}

fn sample_due(s: &Snapshot, now: u64) -> bool {
    s.last_sample_ms == 0
        || (now / s.config.sample_ms > s.last_sample_ms / s.config.sample_ms
            && now.saturating_sub(s.last_sample_ms) >= s.config.sample_ms / 2)
}

/// An invalid observation must reset both independent entry clocks.
pub(super) fn clear_entry_confirmation(s: &mut Snapshot) {
    s.entry_confirmations = [None; 2];
    s.time_entry_confirmations = [None; 2];
}

/// Clear confirmation history without changing inventory, mean samples or risk latches.
pub fn clear_decision_confirmation(s: &mut Snapshot) {
    clear_entry_confirmation(s);
    if s.pending.is_none() {
        s.confirmed_grid_reuse = None;
        s.pullback_peak = None;
    }
    s.decision_observation = None;
    s.previous_signal = None;
    s.previous_reverse_signal = None;
    s.previous_exit = None;
    s.previous_group_exit.clear();
}

fn observe_mean(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    for b in books {
        b.validate(now, s.config.book_max_age_ms)?;
    }
    if !sample_due(s, now) {
        return Ok(false);
    }
    while s
        .samples
        .front()
        .is_some_and(|x| x.0 < now.saturating_sub(s.config.mean_window_ms))
    {
        s.samples.pop_front();
    }
    s.samples
        .push_back((now, books[1].mid().unwrap() - books[0].mid().unwrap()));
    s.last_sample_ms = now;
    let progress = sampling_progress(s, now);
    if progress.covered_ms >= progress.required_ms {
        s.mean_initialized = true;
        if let Some(m) = reference_mean(s, now) {
            s.continuity_mean = Some((now, m));
        }
    }
    Ok(true)
}

/// Keep real market history during account/execution halts, without generating signals.
pub fn observe_while_halted(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    let entry_sampled = observe_entry_mean(s, books, now);
    if s.config.decision_ms.is_some() { clear_decision_confirmation(s); }
    let sampled = observe_mean(s, books, now)?;
    if sampled { clear_decision_confirmation(s); }
    Ok(sampled || entry_sampled)
}

// These halts have no unresolved fills or unowned inventory. Fresh account risk
// checks still precede every reducing proposal. Other attention causes stay locked.
fn recoverable_attention(s: &Snapshot) -> bool {
    s.pending.is_none()
        && (s.recovery_after_ms.is_some()
            || s.reason.starts_with("execution recovered;")
            || s.reason.starts_with("rollback completed;"))
}

/// Latch before sampling/account I/O and persist before dispatch. Never clears
/// automatically, including after a price rebound or a process restart.
pub fn enforce_loss_limit(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    let mut changed = false;
    if s.loss_stop.is_none() {
        let pnl = s.risk_valuation(books, now)?.estimated_total_pnl;
        if pnl > -s.config.max_loss_usdc {
            return Ok(false);
        }
        s.loss_stop = Some(LossStop {
            at_ms: now,
            net_pnl: pnl,
        });
        changed = true;
    }
    // A reserved entry with no durable attempt has never reached the venue.
    // Submitted/unknown first legs must still be reconciled and hedged/repaired.
    if s.pending
        .as_ref()
        .is_some_and(|op| op.action == Action::Open && op.first.is_none())
    {
        s.pending = None;
        changed = true;
    }
    let flat = s.pending.is_none() && s.positions.iter().all(|p| p.units == 0);
    let status = if s.status == Status::NeedsAttention && !recoverable_attention(s) {
        Status::NeedsAttention
    } else if flat {
        Status::Stopped
    } else if s.pending.is_none() && s.status != Status::Recovering {
        Status::Closing
    } else {
        s.status
    };
    changed |= !s.paused
        || !s.stop_after_close
        || s.close_requested == flat
        || s.stop_requested != flat
        || s.status != status;
    s.paused = true;
    s.stop_after_close = true;
    s.close_requested = !flat;
    s.stop_requested = flat;
    s.status = status;
    if changed && s.status != Status::NeedsAttention {
        s.reason = format!(
            "total loss limit {} USDC latched; protected close and stop",
            s.config.max_loss_usdc
        );
    }
    Ok(changed)
}

pub fn risk_check(
    s: &Snapshot,
    books: &[Book; 2],
    accounts: &[AccountEvidence; 2],
    now: u64,
    qty: i64,
    action: Action,
) -> Result<()> {
    let guard = if action == Action::Open && execution::dynamic_entry(&s.config) {
        execution::entry_quote(s, books, s.direction, qty, now, true)
            .map_err(|e| entry_availability::classify(e, entry_availability::Obstacle::Depth))?.tier
    } else { None };
    risk_check_at(s, books, accounts, now, qty, action, guard)
}

pub(super) fn risk_check_at(
    s: &Snapshot, books: &[Book; 2], accounts: &[AccountEvidence; 2],
    now: u64, qty: i64, action: Action, tier: Option<u32>,
) -> Result<()> {
    risk_for_direction(s, books, accounts, now, qty, action, tier, s.direction)
}

pub(super) fn risk_for_direction(
    s: &Snapshot, books: &[Book; 2], accounts: &[AccountEvidence; 2],
    now: u64, qty: i64, action: Action, tier: Option<u32>, direction: Direction,
) -> Result<()> {
    ensure!(qty > 0 && qty % s.config.common_step() == 0, "invalid common quantity");
    if action == Action::Open {
        ensure!(!group_stop::active(s), "单组止损待完成，暂停加仓");
        ensure!(s.entry_margin_block.is_none(), "{}", entry_margin::BLOCK_MESSAGE);
        ensure!(
            s.loss_stop.is_none(),
            "loss limit latched; new entries disabled"
        );
        ensure!(
            s.risk_valuation(books, now)?.estimated_total_pnl > -s.config.max_loss_usdc,
            "total loss limit breached"
        );
    }
    for i in 0..2 {
        books[i].validate(now, s.config.book_max_age_ms)?;
        let a = &accounts[i];
        ensure!(a.venue.index() == i, "account venue mismatch");
        ensure!(
            &a.account
                == if i == 0 {
                    &s.config.lighter_account
                } else {
                    &s.config.entropy_account
                },
            "account binding mismatch"
        );
        ensure!(
            a.authenticated
                && a.observed_ms <= now
                && now - a.observed_ms <= s.config.account_max_age_ms,
            "account evidence stale or unauthenticated"
        );
        ensure!(a.open_orders == 0, "unresolved venue orders");
        if action == Action::Open {
            ensure!(qty>=s.config.market.minimum_units(a.venue),"below venue minimum base quantity");
            ensure!(
                a.leverage == s.config.leverage && (i == 0 || a.isolated),
                "leverage/margin mode mismatch"
            );
        }
        ensure!(
            a.position_units == s.positions[i].units,
            "unowned position change"
        );
        let side = direction.side(a.venue, action);
        ensure!(a.position_units == 0 || (a.position_units.signum() == side.sign()) == (action == Action::Open),
            "order side conflicts with owned position direction");
        let (px, _) = books[i].vwap(side, qty).map_err(|e| entry_availability::classify(e, entry_availability::Obstacle::Depth))?;
        if action == Action::Open {
            ensure!(
                s.config.quantity(qty) * px >= Decimal::from(10),
                "below venue minimum notional"
            );
            let bps = tier.map_or_else(|| s.config.entry_slippage(), Decimal::from);
            let limit = execution::protected_price_bound(s,&books[i],a.venue,side,bps)?;
            entry_margin::check_account(a,&s.config,qty,limit,side).map_err(|e| entry_availability::classify(e, entry_availability::Obstacle::Funding))?;
            let risk_price = limit.max(px);
            let ntl = s.config.quantity(qty) * risk_price;
            let fee = ntl
                * if i == 0 {
                    s.config.fee_lighter
                } else {
                    s.config.fee_entropy
                };
            if a.free_margin - ntl / Decimal::from(s.config.leverage) - fee < s.config.min_free_margin {
                return Err(anyhow::Error::new(entry_availability::Obstacle::Funding).context("insufficient free margin"));
            }
            ensure!(
                s.config.quantity(a.position_units.abs() + qty) * risk_price <= s.config.max_notional_per_venue,
                "inventory notional cap"
            );
        } else {
            ensure!(
                qty <= a.position_units.abs(),
                "reduce-only quantity exceeds actual position"
            );
        }
    }
    if action == Action::Open {
        ensure!(
            s.lots.len() < s.config.max_groups,
            "all grid slots occupied"
        );
    }
    Ok(())
}

/// A timed entry must remain executable at every accepted one-second observation.
fn timed_entry_candidates(s: &mut Snapshot, books: &[Book; 2], accounts: &[AccountEvidence; 2],
    now: u64, direction: Direction, mean: Decimal) -> Result<[Option<(usize, i64)>; 2]> {
    let entry = direction.top_entry(books);
    if s.config.moving_spread {
        if entry < s.config.entry_threshold(Decimal::ZERO) { return Ok([None; 2]); }
        let qty = s.config.common_units(s.config.group_notional,
            (books[0].mid().unwrap() + books[1].mid().unwrap()) / Decimal::TWO)?;
        let quote = execution::entry_quote(s, books, direction, qty, now, true)?;
        let spread = direction.entry(books, qty)?;
        let Some(level) = moving::candidate(s, now, direction, spread, quote.spread)
            else { return Ok([None; 2]); };
        risk_for_direction(s, books, accounts, now, qty, Action::Open, quote.tier, direction)?;
        // Confirm a single winner. A change of priority also restarts the timer.
        return Ok([Some((level,qty)), None]);
    }
    let threshold = s.config.entry_threshold(mean);
    let armed = if direction == Direction::LighterLong { &mut s.first_armed } else { &mut s.reverse_first_armed };
    if entry < threshold { *armed = true; }
    let grid_level = if let Some(anchor) = s.anchor {
        for k in 0..s.armed.len() {
            if s.config.grid_spacing == GridSpacing::Fixed && entry < anchor + s.config.grid_offset(k) { s.armed[k] = true; }
        }
        s.next_grid_level()
    } else if *armed { Some(0) } else { None };
    if s.lots.len() >= s.config.max_groups { return Ok([None; 2]); }
    // A flat account may enter in either direction. A thin, ineligible side
    // must not reset the opposite direction's otherwise valid confirmation.
    if s.anchor.is_none() && entry < threshold && execution::dynamic_entry(&s.config) {
        return Ok([None; 2]);
    }
    let qty = s.config.common_units(s.config.group_notional, (books[0].mid().unwrap() + books[1].mid().unwrap()) / Decimal::TWO)?;
    let quote = execution::entry_quote(s, books, direction, qty, now, true)?;
    let entry = entry.min(direction.entry(books, qty)?).min(quote.spread);
    let grid = grid_level.filter(|level| entry >= s.required_entry_spread(mean, *level));
    let time = (s.time_add_ready(now) && entry >= s.required_entry_spread(mean, s.config.max_groups))
        .then(|| s.next_time_level());
    if grid.is_none() && time.is_none() { return Ok([None; 2]); }
    let original = s.direction;
    s.direction = direction;
    let risk = risk_check_at(s, books, accounts, now, qty, Action::Open, quote.tier);
    s.direction = original;
    risk?;
    Ok([grid.map(|level| (level, qty)), time.map(|level| (level, qty))])
}

fn confirmed_entry(candidate: Option<(usize, i64)>, clock: &mut Option<(u64, usize)>,
    now: u64, wait_ms: u64, lifetime_ms: u64) -> Option<(usize, i64)> {
    let Some((level, qty)) = candidate else { *clock = None; return None; };
    if let Some((at, _)) = clock.filter(|(at, old_level)|
        *old_level == level && now >= *at && now - *at <= lifetime_ms) {
        if now - at >= wait_ms { return Some((level, qty)); }
    } else { *clock = Some((now, level)); }
    None
}

pub(super) fn funding_is_current(s: &Snapshot, now: u64) -> bool {
    s.funding_synced_ms > 0 && s.funding_synced_ms <= now && now - s.funding_synced_ms <= 90_000
}

/// Return a durable proposal, never a venue call. Sample by time, not message count.
pub fn evaluate(
    s: &mut Snapshot,
    books: &[Book; 2],
    accounts: &[AccountEvidence; 2],
    now: u64,
) -> Result<Option<Operation>> {
    observe_entry_mean(s, books, now);
    let result = evaluate_inner(s, books, accounts, now);
    // Errors can occur before candidate selection (for example while valuing
    // held positions against thin books). No entry clock may bridge that gap.
    if result.is_err() {
        manual_entry::cancel(s, now, "行情或账户核对失败，手动请求已取消");
        clear_entry_confirmation(s);
        entry_availability::invalidate(s);
    }
    result
}

fn evaluate_inner(
    s: &mut Snapshot,
    books: &[Book; 2],
    accounts: &[AccountEvidence; 2],
    now: u64,
) -> Result<Option<Operation>> {
    for b in books {
        if let Err(error) = b.validate(now, s.config.book_max_age_ms) {
            // Timed entry experiments cannot bridge a gap with unverifiable prices.
            if s.config.entry_confirmation_ms.is_some() { clear_entry_confirmation(s); }
            // An aged cached book cannot trigger an order, but its earlier fresh
            // observation remains valid evidence until the original timeout.
            // A disconnect or backwards/future timestamp breaks continuity.
            if s.config.decision_ms.is_some() && (!b.connected || b.received_ms > now) {
                clear_decision_confirmation(s);
            }
            return Err(error);
        }
    }
    enforce_loss_limit(s, books, now)?;
    if let Ok(pnl) = s.total_pnl(books) {
        s.peak_pnl = s.peak_pnl.max(pnl);
        s.max_drawdown = s.max_drawdown.max(s.peak_pnl - pnl);
    }
    let margin_emergency = s.paired_units() > 0
        && accounts.iter().enumerate().any(|(i, a)| {
            a.authenticated
                && now.saturating_sub(a.observed_ms) <= s.config.account_max_age_ms
                && (a.equity <= Decimal::ZERO
                    || a.liquidation_price.is_some_and(|p| {
                        p > Decimal::ZERO
                            && books[i].mid().is_some_and(|mid| {
                                let distance = (mid - p) * Decimal::from(a.position_units.signum());
                                distance <= mid * Decimal::new(5, 2)
                            })
                    }))
        });
    if s.pending.is_some()
        || matches!(s.status, Status::Recovering | Status::RecoveringExposure)
        || (s.status == Status::NeedsAttention && !(margin_emergency && recoverable_attention(s)))
        || (s.status == Status::Stopped && !margin_emergency)
    {
        return Ok(None);
    }
    if margin_emergency {
        s.status = Status::Closing;
        s.close_requested = true;
        s.paused = true;
        s.stop_after_close = true;
        s.reason = "liquidation distance reserve breached; protected exit requested".into();
    }
    entry_availability::update(s, books, accounts, now);
    if !margin_emergency && !s.close_requested {
        let due = s.config.decision_ms.map_or_else(|| sample_due(s, now), |interval| {
            s.decision_observation.is_none_or(|(at, _)| now >= at && now - at >= interval)
        });
        // Statistical observations retain their original cadence even when a
        // decision is not due, or only one of the two venue books has advanced.
        let new_books = s.config.decision_ms.is_none() || s.decision_observation.is_none_or(|(_, previous)| {
            books.iter().zip(previous).all(|(b, at)| b.received_ms > at)
        });
        if !due || !new_books {
            if s.config.decision_ms.is_some() { observe_mean(s, books, now)?; }
            return Ok(None);
        }
    }
    while s
        .samples
        .front()
        .is_some_and(|x| x.0 < now.saturating_sub(s.config.mean_window_ms))
    {
        s.samples.pop_front();
    }
    let progress = sampling_progress(s, now);
    let warm = progress.ready;
    if progress.covered_ms >= progress.required_ms {
        if let Some(m) = reference_mean(s, now) {
            s.continuity_mean = Some((now, m));
        }
    }
    if warm {
        s.mean_initialized = true;
    }
    let mean = if warm { reference_mean(s, now) } else { None };
    let mid = books[1].mid().unwrap() - books[0].mid().unwrap();
    let entry = books[1].bids[0].price - books[0].asks[0].price;
    // Both backends supply funding evidence; simulation cannot bypass this gate.
    let funding_ready = funding_is_current(s, now);
    let previous = [s.previous_signal, s.previous_reverse_signal];
    let exit_means = [mean, warm.then(|| reference_mean_for(s, now, Direction::LighterShort)).flatten()];
    let entry_progress = entry_sampling_progress(s, now);
    let means = [Direction::LighterLong, Direction::LighterShort].map(|d|
        entry_progress.ready.then(|| if s.config.moving_spread { Some(Decimal::ZERO) }
            else { entry_reference_mean_for(s, now, d) }).flatten());
    let sampled = sample_due(s, now);
    if sampled {
        s.samples.push_back((now, mid));
        s.last_sample_ms = now;
    }
    if sampled || s.config.decision_ms.is_some() {
        s.previous_signal = means[0].map(|m| (now, entry, m));
        s.previous_reverse_signal = means[1].map(|m| (now, Direction::LighterShort.top_entry(books), m));
    }
    if s.config.decision_ms.is_some() {
        if s.config.moving_spread && s.decision_observation.is_some_and(|(t,_)|now.saturating_sub(t)>2_000) {
            clear_entry_confirmation(s);
        }
        s.decision_observation = Some((now, books.each_ref().map(|b| b.received_ms)));
    }
    // A new opening MA warming up must not prevent profit-taking on existing lots.
    let per_group_accumulation = s.config.accumulation.is_some() && s.config.exit_policy == ExitPolicy::PerGroup;
    if ((!warm && !per_group_accumulation) || (!entry_progress.ready && s.paired_units() == 0 && !s.manual.confirming())) && !s.close_requested {
        clear_entry_confirmation(s);
        s.status = if s.paused || entry_availability::active(s) {
            Status::PausedEntries
        } else {
            Status::Warming
        };
        let progress = if s.config.accumulation.is_some() { entry_progress } else { progress };
        let reference = if s.config.moving_spread { "eight-hour opening range" } else { "trailing mean" };
        s.reason = format!("warming {reference}: coverage {} / {} ms", progress.covered_ms, progress.required_ms);
        return Ok(None);
    }
    let mean = exit_means[s.direction.long()].unwrap_or(mid * Decimal::from(s.direction.sign()));
    if s.status == Status::Warming {
        s.status = Status::Running;
    }
    let held = s.paired_units();
    let mut action = None;
    let mut close_lot_id = None;
    let mut close_allocations = Vec::new();
    let mut profit_slippage_bps = None;
    if held > 0 {
        if s.config.exit_policy == ExitPolicy::PerGroup && !s.close_requested {
            let previous = std::mem::take(&mut s.previous_group_exit);
            if s.config.moving_spread {
                trailing_exit::observe(s, books, now)?;
            }
            let funding = funding_ready.then(|| accounting::ProfitFunding::new(s));
            if let Some(funding) = &funding {
                group_stop::observe(s, books, now, funding);
            }
            if let Some((allocation, guard)) = group_stop::plan(s, books, now)? {
                s.reason = "单组预计净亏损达到 10 U，正在双边止损".into();
                close_allocations.push(allocation);
                profit_slippage_bps = guard;
            } else if let Some(funding) = &funding {
                // All price trials share one observation. A wider guard cannot
                // count as the second confirmation of a tighter one.
                let mut current = std::collections::BTreeMap::new();
                (close_allocations, profit_slippage_bps) = plan_profit_exit(
                    s, books, now, dynamic_profit(s), funding, |bps, funding| {
                        let mut confirmed = Vec::new();
                        for lot in &s.lots {
                            if s.group_stops.get(&lot.id) == Some(&true) { continue; }
                            let qty = profit_slice_units(s, books, lot.units, now, bps)?;
                            if qty == 0 { continue; }
                            let eligible = if s.config.shared_exit_conditions {
                                shared_profit_exit_with_funding(s, Some(lot), books, qty, mean, now, funding, bps)
                            } else {
                                group_exit_with_funding(s, lot, books, qty, now, funding, bps)
                            };
                            if !eligible.unwrap_or(false) { continue; }
                            current.insert(lot.id.clone(), now);
                            if previous.get(&lot.id).is_some_and(|t| now > *t && now - *t <= s.config.confirmation_window_ms()) {
                                confirmed.push(CloseAllocation { lot_id: lot.id.clone(), units: qty });
                            }
                        }
                        Ok(confirmed)
                    },
                )?;
                // If a reservation is discarded or only partially filled, the
                // next trailing exit needs a new pair of observations.
                if s.config.moving_spread {
                    for allocation in &close_allocations {
                        current.remove(&allocation.lot_id);
                    }
                }
                s.previous_group_exit = current;
            }
            if let Some(first) = close_allocations.first() {
                let level = s.lots.iter().find(|l| l.id == first.lot_id).unwrap().level;
                let qty = close_allocations.iter().map(|a| a.units).sum();
                action = Some((Action::Close, level, qty));
                if close_allocations.len() == 1 { close_lot_id = Some(first.lot_id.clone()); }
            }
        } else {
        let close_price = s.direction.exit(books, held).ok();
        let profitable = s
            .remaining_net(books)
            .is_ok_and(|net| net > s.config.exit_profit_reserve);
        // First trigger freezes the batch. Each subsequent slice is independently repriced.
        let eligible = funding_ready && if s.config.shared_exit_conditions {
            shared_profit_exit_eligible(s, None, books, held, mean, now).unwrap_or(false)
        } else { close_price.is_some_and(|p| p <= mean) && profitable };
        let normal_exit = eligible
            && s.previous_exit
                .is_some_and(|(t, ok)| ok && now.saturating_sub(t) <= s.config.confirmation_window_ms());
        s.previous_exit = Some((now, eligible));
        if normal_exit {
            s.exit_batch_active = true;
        }
        let normal_exit = s.exit_batch_active && eligible;
        if s.close_requested || normal_exit {
            let qty = if s.close_requested {
                // Stop-loss/margin exits need only the depth of this slice,
                // never executable depth for the entire held inventory.
                let mid = books[0].mid().unwrap();
                let mut qty = s.config.common_units(s.config.close_slice_notional, mid)?.min(held);
                if held > qty && s.config.quantity(held - qty) * mid < Decimal::from(10) {
                    qty = held;
                }
                let qty = execution::protected_close_units(s, books, qty, now)?;
                if qty == 0 {
                    s.reason = "protected close waiting for executable slice depth; close request retained".into();
                    return Ok(None);
                }
                qty
            } else {
                let qty = profit_slice_units(s, books, held, now, s.config.execution_slippage_bps)?;
                if legal_profit_size(s, books, qty, now, s.config.execution_slippage_bps)? { qty } else { 0 }
            };
            if qty > 0 {
                action = Some((Action::Close, 0, qty));
            }
        }
        }
    }
    if action.is_none() && group_stop::active(s) {
        manual_entry::cancel(s, now, "单组止损待完成，手动请求已取消");
        clear_entry_confirmation(s);
        s.reason = "单组止损等待双边可成交深度或最低下单量，暂停加仓".into();
        return Ok(None);
    }
    let waiting = s.entry_funding_wait.as_ref().is_some_and(|w| now < w.retry_after_ms);
    // Closing and protective actions always win. A manual request and an
    // automatic signal can never reserve two groups on the same observation.
    let manual = if action.is_some() {
        manual_entry::cancel(s, now, "优先执行平仓，手动请求已取消");
        None
    } else if s.manual.confirming() {
        let Some(quote) = manual_entry::observe(s, books, accounts, now) else { return Ok(None); };
        s.direction = quote.direction;
        action = Some((Action::Open, manual_entry::LEVEL, quote.units));
        Some(quote)
    } else { None };
    if action.is_none() && !waiting && s.automatic_entry_pause.is_none()
        && funding_ready && !s.paused && s.entry_margin_block.is_none() && !s.close_requested && !s.exit_batch_active
        && s.entry_attempts_remaining != Some(0)
    {
        for (idx, direction) in [Direction::LighterLong, Direction::LighterShort].into_iter().enumerate() {
            if (direction == Direction::LighterShort && s.config.direction_policy != DirectionPolicy::Both)
                || (held > 0 && direction != s.direction) {
                s.entry_confirmations[idx] = None;
                s.time_entry_confirmations[idx] = None;
                continue;
            }
            if let Some(wait_ms) = s.config.entry_confirmation_ms {
                let candidates = means[idx].map(|mean| timed_entry_candidates(s, books, accounts, now, direction, mean)).transpose();
                let candidates = match candidates {
                    Ok(candidates) => candidates.unwrap_or([None; 2]),
                    Err(error) => { clear_entry_confirmation(s); return Err(error); }
                };
                let lifetime = s.config.confirmation_window_ms();
                let grid = confirmed_entry(candidates[0], &mut s.entry_confirmations[idx], now, wait_ms, lifetime);
                let time = confirmed_entry(candidates[1], &mut s.time_entry_confirmations[idx], now, wait_ms, lifetime);
                // Prefer a confirmed grid entry, but an unconfirmed grid must not
                // discard a ready time addition. Reserve exactly one operation.
                if let Some((level, qty)) = grid.or(time) {
                    s.direction = direction;
                    action = Some((Action::Open, level, qty));
                    break;
                }
                continue;
            }
            let Some((t, prev_entry, prev_mean)) = previous[idx] else { continue; };
            if now < t || now - t > s.config.confirmation_window_ms() { continue; }
            let Some(mean) = means[idx] else { continue; };
            let threshold = s.config.entry_threshold(mean);
            let entry = direction.top_entry(books);
            let armed = if direction == Direction::LighterLong { &mut s.first_armed } else { &mut s.reverse_first_armed };
            if entry < threshold { *armed = true; }
            let level = if let Some(anchor) = s.anchor {
                for k in 0..s.armed.len() {
                    if s.config.grid_spacing == GridSpacing::Fixed && entry < anchor + s.config.grid_offset(k) { s.armed[k] = true; }
                }
                s.next_grid_level()
            } else if *armed { Some(0) } else { None };
            let Some(level) = level else { continue; };
            let grid_threshold = s.anchor.map(|a| a + s.config.grid_offset(level)).unwrap_or(threshold)
                .max(s.held_entry_floor().unwrap_or(Decimal::ZERO));
            let required = threshold.max(grid_threshold).max(Decimal::ZERO);
            if entry < required || prev_entry < s.config.entry_threshold(prev_mean).max(grid_threshold) { continue; }
            let qty = s.config.common_units(s.config.group_notional, (books[0].mid().unwrap() + books[1].mid().unwrap()) / Decimal::TWO)?;
            if direction.entry(books, qty)? >= required {
                s.direction = direction;
                action = Some((Action::Open, level, qty));
                break;
            }
        }
    } else { clear_entry_confirmation(s); }
    let Some((action, level, qty)) = action else {
        s.reason = if s.entry_margin_block.is_some() { entry_margin::BLOCK_MESSAGE } else if let Some(p) = s.automatic_entry_pause.as_ref().filter(|_| !s.paused) { &p.reason } else if waiting {
            &s.entry_funding_wait.as_ref().unwrap().reason
        } else if funding_ready && s.config.moving_spread && held > 0 && s.moving.trend(now,s.direction).is_none() {
            "collecting eight-hour trend for additions"
        } else if funding_ready {
            "waiting for executable spread"
        } else {
            "funding reconciliation required; automatic entry/profit exit paused"
        }
        .into();
        return Ok(None);
    };
    let mean = means[s.direction.long()].unwrap_or(mid * Decimal::from(s.direction.sign()));
    let mut entry_slippage_bps = None;
    let mut min_entry_spread = None;
    if action == Action::Open {
        let protected = execution::entry_quote(s, books, s.direction, qty, now, true);
        let required = if let Some(q) = &manual { q.minimum_spread }
        else if s.config.moving_spread {
            moving::required(s,s.direction,now,level).ok_or_else(||anyhow::anyhow!("expired entry reference"))?
        } else { s.required_entry_spread(mean, level) };
        min_entry_spread = Some(required);
        match protected {
            Ok(quote) if quote.spread >= required => { entry_slippage_bps = quote.tier; }
            Ok(_) => {
                s.reason="waiting: protected entry limits do not cover spread threshold; test budget retained".into();
                return Ok(None);
            }
            Err(error) => {
                s.reason = format!("waiting: {error}; test budget retained");
                return Ok(None);
            }
        }
    }
    risk_check_at(s, books, accounts, now, qty, action, entry_slippage_bps)?;
    if action == Action::Open && s.lots.is_empty() {
        s.round_start_pnl = s.total_pnl(books)?;
    }
    if action == Action::Open {
        if let Some(remaining) = &mut s.entry_attempts_remaining {
            ensure!(*remaining > 0, "entry test budget exhausted");
            *remaining -= 1;
        }
    }
    s.sequence += 1;
    clear_entry_confirmation(s);
    let id = format!("openai-{}-{}", s.instance_id, s.sequence);
    s.confirmed_grid_reuse = (action == Action::Open && s.is_grid_reuse(level)).then(|| id.clone());
    if action == Action::Open && s.config.moving_spread {
        s.group_stops.retain(|key,_| s.lots.iter().any(|l| &l.id == key));
        s.group_stops.insert(id.clone(), false);
    }
    if let Some(quote) = &manual { s.manual.reserved(&id, now, quote); }
    Ok(Some(Operation {
        pullback_peak: if action == Action::Open && level == moving::pullback::LEVEL {
            Some(s.pullback_peak.ok_or_else(||anyhow::anyhow!("missing confirmed pullback peak"))?)
        } else { None },
        parallel_entry: None,
        parallel_close: None,
        entry_hedge_retry: (action == Action::Open).then(Default::default),
        close_allocations,
        profit_slippage_bps,
        entry_slippage_bps,
        close_lot_id,
        align_close: None,
        align_close_terminal: false,
        align_close_filled: 0,
        first_venue: if action == Action::Open {
            Venue::Entropy
        } else {
            Venue::Lighter
        },
        min_entry_spread,
        unwind_hedge: None,
        unwind_hedge_terminal: false,
        quote_wait_started_ms: None,
        unwind_hedge_filled: 0,
        id,
        action,
        level,
        requested_units: qty,
        created_ms: now,
        first: None,
        hedge: None,
        repair: None,
        minimum_recovery: None,
        repair_attempt: 0,
        recovery_slippage_bps: 0,
        recovery_wait_reason: String::new(),
        repair_retry_after_ms: None,
        first_terminal: false,
        hedge_terminal: false,
        repair_terminal: false,
        first_filled: 0,
        hedge_filled: 0,
        repair_filled: 0,
        first_value: Decimal::ZERO,
        hedge_value: Decimal::ZERO,
        failed: false,
    }))
}

#[path = "group_stop.rs"]
pub(super) mod group_stop;

#[path = "trailing_exit.rs"]
pub(super) mod trailing_exit;

pub const PROFIT_DECAY_MS: u64 = 24 * 60 * 60 * 1000;

/// For a moving exit the first threshold arms tracking. Legacy positions
/// without this policy retain the age-dependent contraction target.
pub fn group_profit_target(config: &InventoryConfig, lot: &Lot, now: u64) -> Decimal {
    if config.moving_spread { return trailing_exit::unarmed_target(lot, now); }
    if config.accumulation.is_none() { return config.group_take_profit; }
    let floor = Decimal::from(5);
    let initial = (lot.entry_spread / Decimal::TWO).max(floor);
    let remaining = PROFIT_DECAY_MS - now.saturating_sub(lot.opened_ms).min(PROFIT_DECAY_MS);
    floor + (initial - floor) * Decimal::from(remaining) / Decimal::from(PROFIT_DECAY_MS)
}

/// Actual opening cash flows, protected exit prices, and attributed settlement costs.
pub fn group_exit_eligible(s: &Snapshot, lot: &Lot, books: &[Book; 2], qty: i64, now: u64) -> Result<bool> {
    group_exit_with_funding(s, lot, books, qty, now, &accounting::ProfitFunding::new(s), s.config.execution_slippage_bps)
}

fn group_exit_with_funding(s: &Snapshot, lot: &Lot, books: &[Book; 2], qty: i64, now: u64,
    funding: &accounting::ProfitFunding, bps: Decimal) -> Result<bool> {
    ensure!(qty > 0 && qty <= lot.units, "invalid group exit size");
    if s.config.shared_exit_conditions {
        let mean = if s.config.accumulation.is_some() { Decimal::ZERO } else {
            reference_mean_for(s,now,s.direction).ok_or_else(|| anyhow::anyhow!("missing close reference mean"))?
        };
        return shared_profit_exit_with_funding(s,Some(lot),books,qty,mean,now,funding,bps);
    }
    let entry_net = lot.entry_net_spread.ok_or_else(|| anyhow::anyhow!("group opening costs unavailable"))?;
    let long = s.direction.long(); let short = s.direction.short();
    let prices = [Venue::Lighter, Venue::Entropy].map(|v|
        execution::protected_limit(s, books, v, s.direction.side(v, Action::Close), qty, now));
    let [l, e] = prices; let prices = [l?, e?];
    let exit_spread = prices[short] - prices[long];
    let exit_fees = s.config.quantity(qty) * (prices[0]*s.config.fee_lighter + prices[1]*s.config.fee_entropy);
    let net = s.config.quantity(qty) * (entry_net - exit_spread) - exit_fees;
    Ok(lot.entry_spread - exit_spread >= s.config.group_take_profit && net > s.config.exit_profit_reserve)
}

/// Check both submitted price bounds even for a small lot whose entire
/// remainder fits the book. Only a venue's actual full position can qualify
/// for a full-close exception. No depth is assumed for a future remainder.
fn legal_profit_size(s: &Snapshot, books: &[Book; 2], units: i64, now: u64, bps: Decimal) -> Result<bool> {
    if units <= 0 || units % s.config.common_step() != 0 { return Ok(false); }
    for venue in [Venue::Lighter, Venue::Entropy] {
        let book = &books[venue.index()];
        book.validate(now, s.config.book_max_age_ms)?;
        let side = s.direction.side(venue, Action::Close);
        let limit = execution::protected_price_bound(s, book, venue, side, bps)?;
        if !execution::legal_reduction(s, venue, side, units, limit)? { return Ok(false); }
    }
    Ok(true)
}

/// Prefer finishing this lot when the configured slice would strand dust.
/// If the book cannot fill it all, take less so the remainder is tradable.
/// The slice itself may still need to join other confirmed profitable lots.
fn profit_slice_units(s: &Snapshot, books: &[Book; 2], held: i64, now: u64, bps: Decimal) -> Result<i64> {
    let mut wanted = s.config.common_units(s.config.close_slice_notional, books[0].mid().unwrap())?.min(held);
    if wanted < held && !legal_profit_size(s, books, held - wanted, now, bps)? {
        wanted = held;
    }
    if wanted == 0 { return Ok(0); }
    let units = execution::protected_close_units_at(s, books, wanted, now, bps)?;
    if units == 0 || units == held || legal_profit_size(s, books, held - units, now, bps)? {
        return Ok(units);
    }
    // Search common quantity steps, keeping the largest slice with a legal tail.
    let step = s.config.common_step();
    let (mut lo, mut hi) = (0, units / step);
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if legal_profit_size(s, books, held - mid * step, now, bps)? { lo = mid; }
        else { hi = mid - 1; }
    }
    Ok(lo * step)
}

const PROFIT_MAX_BPS: u32 = 5;

fn supports_dynamic_profit(config: &InventoryConfig) -> bool {
    config.market == MarketPair::Openai && config.execution_slippage_bps == Decimal::ONE
        && config.exit_policy == ExitPolicy::PerGroup && config.shared_exit_conditions
        && config.accumulation.is_some()
}

pub(super) fn profit_guard_steps(config: &InventoryConfig) -> Vec<Decimal> {
    if supports_dynamic_profit(config) { (1..=PROFIT_MAX_BPS).map(Decimal::from).collect() }
    else { vec![config.execution_slippage_bps] }
}

fn dynamic_profit(s: &Snapshot) -> bool {
    supports_dynamic_profit(&s.config) && !s.close_requested && s.loss_stop.is_none()
        && !emergency_exit::active(s) && s.liquidation_protection.is_none()
}

/// A price guard belongs to the paired reservation, not to the account. Old
/// operations and risk reductions always retain their original fixed guard.
pub(super) fn close_slippage(s: &Snapshot, op: &Operation) -> Decimal {
    if op.action == Action::Close && !op.close_allocations.is_empty() && dynamic_profit(s) {
        if let Some(bps @ 1..=PROFIT_MAX_BPS) = op.profit_slippage_bps {
            return Decimal::from(bps);
        }
    }
    s.config.execution_slippage_bps
}

/// Quote both legs without sending orders. Prefer the planned volume, then the
/// tightest common guard. If no guard covers it, retain the best legal slice.
/// Each batch is independently checked for depth, dust and P&L at that guard.
fn plan_profit_exit(
    s: &Snapshot, books: &[Book; 2], now: u64, dynamic: bool,
    funding: &accounting::ProfitFunding,
    mut candidates: impl FnMut(Decimal, &accounting::ProfitFunding) -> Result<Vec<CloseAllocation>>,
) -> Result<(Vec<CloseAllocation>, Option<u32>)> {
    let mut best = (Vec::new(), None);
    let mut best_units = 0_i64;
    for step in 1..=if dynamic { PROFIT_MAX_BPS } else { 1 } {
        let bps = if dynamic { Decimal::from(step) } else { s.config.execution_slippage_bps };
        let slices = candidates(bps, funding)?;
        if slices.is_empty() { continue; }
        let batch = select_close_batch_at(s, books, &slices, now, funding, bps)?;
        let units = batch.iter().map(|a| a.units).sum::<i64>();
        if units > best_units {
            best = (batch, dynamic.then_some(step));
            best_units = units;
        }
    }
    Ok(best)
}

/// Select whole candidate slices in lot order against shared depth, not the same
/// liquidity once per group. Only individually confirmed lots may be candidates.
pub fn select_close_batch(s: &Snapshot, books: &[Book; 2], candidates: &[CloseAllocation], now: u64)
    -> Result<Vec<CloseAllocation>> {
    select_close_batch_at(s, books, candidates, now, &accounting::ProfitFunding::new(s), s.config.execution_slippage_bps)
}

fn select_close_batch_at(s: &Snapshot, books: &[Book; 2], candidates: &[CloseAllocation], now: u64,
    funding: &accounting::ProfitFunding, bps: Decimal) -> Result<Vec<CloseAllocation>> {
    let mut selected = Vec::new();
    let mut total = 0_i64;
    let mut seen = std::collections::BTreeSet::new();
    for allocation in candidates {
        ensure!(allocation.units > 0 && allocation.units % s.config.common_step() == 0 && seen.insert(&allocation.lot_id),
            "invalid or duplicate batch exit allocation");
        let lot = s.lots.iter().find(|l| l.id == allocation.lot_id)
            .ok_or_else(|| anyhow::anyhow!("selected group missing"))?;
        ensure!(allocation.units <= lot.units, "batch exit exceeds selected group inventory");
        if lot.units > allocation.units && !legal_profit_size(s, books, lot.units - allocation.units, now, bps)? {
            continue;
        }
        if !group_exit_with_funding(s, lot, books, allocation.units, now, funding, bps).unwrap_or(false) { continue; }
        let combined = total.checked_add(allocation.units).ok_or_else(|| anyhow::anyhow!("batch quantity overflow"))?;
        if [Venue::Lighter, Venue::Entropy].into_iter().all(|v|
            execution::protected_limit_with_slippage(s, books, v, s.direction.side(v, Action::Close), combined, now, bps).is_ok()) {
            selected.push(allocation.clone());
            total = combined;
        } else if !legal_profit_size(s, books, total, now, bps)?
            && legal_profit_size(s, books, allocation.units, now, bps)? {
            // A small earlier lot cannot consume the only available depth
            // and prevent a later, independently confirmed legal exit.
            selected.clear();
            selected.push(allocation.clone());
            total = allocation.units;
        }
    }
    if !legal_profit_size(s, books, total, now, bps)? { selected.clear(); }
    Ok(selected)
}

/// Reprice only before creating the first request. Once a request exists its
/// quantity/ownership must remain immutable for reconciliation and retry.
pub fn refresh_unsent_close_batch(s: &mut Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    let Some(op) = &s.pending else { return Ok(false); };
    if op.action != Action::Close || op.first.is_some() || op.close_allocations.is_empty() { return Ok(false); }
    // A stop owns exactly one lot. Never merge it with another exit or
    // change its size before dispatch. Stale reservations can be replanned.
    if group_stop::owns(s, op) { return Ok(false); }
    // A fresh book can make a new low between the second confirmation and
    // first dispatch. Capture it before repricing. Never mutate a sent order.
    if s.config.moving_spread {
        for book in books { book.validate(now, s.config.book_max_age_ms)?; }
        trailing_exit::observe(s, books, now)?;
    }
    let op = s.pending.as_ref().unwrap();
    let dynamic = dynamic_profit(s) && op.profit_slippage_bps.is_some();
    let (selected, guard) = plan_profit_exit(s, books, now, dynamic, &accounting::ProfitFunding::new(s), |_, _| Ok(op.close_allocations.clone()))?;
    if selected == op.close_allocations && guard == op.profit_slippage_bps { return Ok(false); }
    let op = s.pending.as_mut().unwrap();
    op.profit_slippage_bps = guard;
    op.requested_units = selected.iter().map(|a| a.units).sum();
    op.close_lot_id = if selected.len() == 1 { Some(selected[0].lot_id.clone()) } else { None };
    op.close_allocations = selected;
    Ok(true)
}

pub fn normal_exit_eligible(s: &Snapshot, books: &[Book; 2], now: u64) -> Result<bool> {
    if let Some(op) = &s.pending && group_stop::owns(s, op) {
        return group_stop::dispatchable(s, op, books, now);
    }
    if s.config.exit_policy == ExitPolicy::PerGroup && s.config.accumulation.is_some() {
        ensure!(funding_is_current(s, now), "funding reconciliation required before profit exit");
    }
    if let Some(op) = &s.pending {
        let bps = close_slippage(s, op);
        if !legal_profit_size(s, books, op.requested_units, now, bps)? { return Ok(false); }
        if !op.close_allocations.is_empty() {
            ensure!(s.config.exit_policy == ExitPolicy::PerGroup, "group exit policy mismatch");
            ensure!(op.close_allocations.iter().map(|a| a.units).sum::<i64>() == op.requested_units,
                "batch exit reservation size mismatch");
            return Ok(select_close_batch_at(s, books, &op.close_allocations, now,
                &accounting::ProfitFunding::new(s), bps)? == op.close_allocations);
        }
        if let Some(id) = &op.close_lot_id {
            ensure!(s.config.exit_policy == ExitPolicy::PerGroup, "group exit policy mismatch");
            let lot=s.lots.iter().find(|l| &l.id==id).ok_or_else(|| anyhow::anyhow!("selected group missing"))?;
            if lot.units > op.requested_units && !legal_profit_size(s, books, lot.units - op.requested_units, now, bps)? {
                return Ok(false);
            }
            return group_exit_eligible(s, lot, books, op.requested_units, now);
        }
        let held = s.paired_units();
        if held > op.requested_units && !legal_profit_size(s, books, held - op.requested_units, now, bps)? {
            return Ok(false);
        }
    }
    let mean=reference_mean_for(s,now,s.direction).ok_or_else(|| anyhow::anyhow!("missing close reference mean"))?;
    if s.config.shared_exit_conditions {
        return Ok(sampling_progress(s,now).ready && shared_profit_exit_eligible(s,None,books,s.paired_units(),mean,now)?);
    }
    Ok(sampling_progress(s,now).ready && s.direction.exit(books,s.paired_units())? <= mean
        && s.remaining_net(books)? > s.config.exit_profit_reserve)
}

/// Identical price, cost and threshold model. Only the inventory being evaluated differs.
/// `None` means all remaining lots; a selected lot uses its own opening cash flow.
fn shared_profit_exit_eligible(s: &Snapshot, lot: Option<&Lot>, books: &[Book;2], qty:i64, mean:Decimal, now:u64) -> Result<bool> {
    shared_profit_exit_with_funding(s,lot,books,qty,mean,now,&accounting::ProfitFunding::new(s),s.config.execution_slippage_bps)
}

fn shared_profit_exit_with_funding(s: &Snapshot, lot: Option<&Lot>, books: &[Book;2], qty:i64,
    mean:Decimal, now:u64, funding:&accounting::ProfitFunding, bps: Decimal) -> Result<bool> {
    ensure!(qty>0,"empty exit inventory");
    let opening = if let Some(lot)=lot {
        ensure!(qty<=lot.units,"invalid group exit size");
        s.config.quantity(qty)*lot.entry_net_spread.ok_or_else(|| anyhow::anyhow!("group opening costs unavailable"))?
    } else {
        ensure!(qty==s.paired_units(),"round exit must evaluate all remaining groups");
        s.lots.iter().map(|lot|Ok(s.config.quantity(lot.units)*lot.entry_net_spread
            .ok_or_else(|| anyhow::anyhow!("group opening costs unavailable"))?)).collect::<Result<Vec<Decimal>>>()?.into_iter().sum()
    };
    let [l,e]=[Venue::Lighter,Venue::Entropy].map(|v|
        execution::protected_limit_with_slippage(s,books,v,s.direction.side(v,Action::Close),qty,now,bps));
    let prices=[l?,e?];
    let exit_spread=prices[s.direction.short()]-prices[s.direction.long()];
    let fees=s.config.quantity(qty)*(prices[0]*s.config.fee_lighter+prices[1]*s.config.fee_entropy);
    let settled = if s.config.accumulation.is_some() {
        lot.map(|l| funding.slice(l,qty)).transpose()?.unwrap_or(Decimal::ZERO)
    } else { Decimal::ZERO };
    let net=opening-s.config.quantity(qty)*exit_spread-fees+settled;
    let target_met = match lot {
        None => true,
        Some(lot) if s.config.moving_spread =>
            trailing_exit::eligible(s, lot, books, qty, exit_spread, now, funding)?,
        Some(lot) => lot.entry_spread-exit_spread >= group_profit_target(&s.config, lot, now),
    };
    // Accumulation replaces the MA exit only for individual lots. A round still
    // uses its original mean/positive-net gate, including every subsequent slice.
    Ok(((lot.is_some() && s.config.accumulation.is_some()) || exit_spread<=mean)
        && net>Decimal::ZERO && target_met)
}

#[cfg(test)]
#[path = "normal_close_minimum_tests.rs"]
mod normal_close_minimum_tests;
