//! OPENAI parallel entry. Keep both original order identities, one optional
//! completion, then a one-way transition to reducing excess. Each external
//! effect has a durable write-ahead intent and an independent receipt.
use super::*;
use Venue::{Entropy as E, Lighter as L};
use std::sync::RwLock;

use venue::timing::{Elapsed, measure};

pub(crate) const ORIGINAL_WINDOW_MS: u64 = 5_000;
pub(crate) const COMPLETION_WINDOW_MS: u64 = 3_000;
pub(crate) const TOTAL_WINDOW_MS: u64 = 10_000;

// Original and completion sends have separate limits. Expiry never implies
// an order went unfilled: unresolved requests remain lookup-only indefinitely.
fn deadline(pe: &ParallelEntry, ready: u64) -> u64 {
    let local = ready.saturating_add(COMPLETION_WINDOW_MS);
    local.min(
        pe.completion_cutoff_ms
            .unwrap_or_else(|| pe.started_ms.saturating_add(ORIGINAL_WINDOW_MS)),
    )
}

pub(crate) fn valid_completion_time(pe: &ParallelEntry, r: &OrderRequest) -> bool {
    if r.created_ms < pe.started_ms || r.expires_ms <= r.created_ms {
        return false;
    }
    match pe.completion_cutoff_ms {
        // Previously journaled requests could use all five seconds. They
        // can still be looked up, never sent again or granted a new window.
        None => r.expires_ms <= pe.started_ms.saturating_add(ORIGINAL_WINDOW_MS),
        Some(cap) => {
            pe.started_ms.checked_add(TOTAL_WINDOW_MS) == Some(cap)
                && r.expires_ms <= deadline(pe, r.created_ms)
        }
    }
}
const CHECK_AGAIN_MS: u64 = 1_000;

pub(crate) fn active(s: &Snapshot) -> bool {
    s.pending
        .as_ref()
        .is_some_and(|p| p.parallel_entry.is_some())
}

fn save(s: &mut Snapshot, db: &mut Store, next: Snapshot, at: u64, event: &str) -> Result<()> {
    db.commit(&next, at, event)?;
    *s = next;
    Ok(())
}

fn target(s: &Snapshot, p: &Operation) -> i64 {
    let step = s.config.common_step();
    p.first_filled.min(p.hedge_filled) / step * step
}

fn excess(s: &Snapshot, p: &Operation) -> [i64; 2] {
    let paired = target(s, p);
    [
        p.hedge_filled - p.unwind_hedge_filled - paired,
        p.first_filled - p.repair_filled - paired,
    ]
}

fn outstanding(p: &Operation) -> bool {
    !p.first_terminal
        || !p.hedge_terminal
        || p.parallel_entry
            .as_ref()
            .is_some_and(|e| e.completion.is_some() && !e.completion_terminal)
        || (p.repair.is_some() && !p.repair_terminal)
        || (p.unwind_hedge.is_some() && !p.unwind_hedge_terminal)
}

fn request_ok(
    s: &Snapshot,
    p: &Operation,
    r: &OrderRequest,
    v: Venue,
    suffix: &str,
    reduce: bool,
) -> bool {
    r.id == format!("{}-v2-{suffix}", p.id)
        && r.venue == v
        && r.reduce_only == reduce
        && r.side
            == s.direction
                .side(v, if reduce { Action::Close } else { Action::Open })
        && r.units > 0
        && r.units <= p.requested_units
        && r.units % s.config.market.venue_step(v) == 0
        && r.limit > Decimal::ZERO
        && r.expires_ms > r.created_ms
}

// Validate from deduplicated executions, never from the observed account delta.
// The position includes earlier lots; none of those units belong to this entry.
pub(crate) fn verify(s: &Snapshot, p: &Operation) -> Result<()> {
    let pe = p
        .parallel_entry
        .as_ref()
        .context("missing parallel entry")?;
    ensure!(
        s.config.market.is_openai()
            && p.action == Action::Open
            && !p.id.is_empty()
            && p.first_venue == E
            && p.parallel_close.is_none()
            && p.align_close.is_none()
            && p.align_close_filled == 0
            && p.entry_hedge_retry.is_none()
            && p.close_allocations.is_empty()
            && p.requested_units > 0
            && p.requested_units % s.config.common_step() == 0
            && pe.started_ms >= p.created_ms
            && pe.started_ms > 0
            && pe
                .completion_cutoff_ms
                .is_none_or(|cap| pe.started_ms.checked_add(TOTAL_WINDOW_MS) == Some(cap))
            && pe.observed_ms >= pe.started_ms
            && !s.closed_lot_allocations.contains_key(&p.id)
            && !s.lots.iter().any(|lot| lot.id == p.id),
        "invalid parallel entry reservation"
    );
    let first = p
        .first
        .as_ref()
        .context("missing initial Entropy request")?;
    let hedge = p
        .hedge
        .as_ref()
        .context("missing initial Lighter request")?;
    ensure!(
        request_ok(s, p, first, E, "first", false)
            && request_ok(s, p, hedge, L, "hedge", false)
            && [first, hedge].iter().all(|r| r.units == p.requested_units
                && r.created_ms == pe.started_ms
                && r.expires_ms <= pe.started_ms.saturating_add(ORIGINAL_WINDOW_MS)),
        "invalid parallel entry originals"
    );
    let floor = p.min_entry_spread.context("missing entry threshold")?;
    let spread = (first.limit - hedge.limit) * Decimal::from(s.direction.sign());
    ensure!(
        floor >= Decimal::from(5) && spread >= floor,
        "initial price protection mismatch"
    );
    if let Some(r) = &pe.completion {
        ensure!(
            p.first_terminal
                && p.hedge_terminal
                && request_ok(s, p, r, r.venue, "entry-complete", false)
                && valid_completion_time(pe, r),
            "invalid completion reservation"
        );
    } else {
        ensure!(!pe.completion_terminal, "missing completion request");
    }
    ensure!(
        !pe.rollback
            || (p.first_terminal
                && p.hedge_terminal
                && (pe.completion.is_none() || pe.completion_terminal)),
        "rollback with unresolved orders"
    );
    ensure!(
        pe.rollback
            || (p.minimum_recovery.is_none()
                && p.repair.is_none()
                && p.unwind_hedge.is_none()
                && p.repair_attempt == 0
                && p.unwind_hedge_filled == 0
                && p.repair_filled == 0),
        "unreserved entry reduction"
    );
    let mut opened = [0i64; 2];
    let mut values = [Decimal::ZERO; 2];
    let mut reduced = minimum_recovery::entry_totals(s)?;
    let mut completed = 0i64;
    let prefix = format!("{}-v2-", p.id);
    let numbered = |suffix: &str, base: &str| {
        suffix
            .strip_prefix(base)
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| n > 0 && n <= p.repair_attempt && suffix == format!("{base}{n}"))
    };
    for (key, f) in &s.fills {
        ensure!(f.order_id != p.id, "unversioned entry execution");
        let Some(suffix) = f.order_id.strip_prefix(&prefix) else {
            continue;
        };
        let (v, reduce) = match suffix {
            "first" => (E, false),
            "hedge" => (L, false),
            "entry-complete" => {
                let r = pe.completion.as_ref().context("unreserved completion")?;
                completed = completed
                    .checked_add(f.units)
                    .context("completion overflow")?;
                ensure!(completed <= r.units, "completion overfilled");
                (r.venue, false)
            }
            x if numbered(x, "repair-") => (E, true),
            x if numbered(x, "unwind-hedge-") => (L, true),
            x if x.starts_with("entry-l-v2-min-") || x.starts_with("entry-e-v2-min-") => continue,
            _ => anyhow::bail!("unrecognized entry execution"),
        };
        ensure!(
            f.venue == v
                && f.side
                    == s.direction
                        .side(v, if reduce { Action::Close } else { Action::Open })
                && !f.id.is_empty()
                && *key == format!("{v:?}:{}", f.id)
                && s.fill_opening.get(key) == Some(&!reduce)
                && f.units > 0
                && f.units % s.config.market.venue_step(v) == 0
                && f.price > Decimal::ZERO,
            "invalid parallel entry execution"
        );
        let i = v.index();
        if reduce {
            reduced[i] = reduced[i]
                .checked_add(f.units)
                .context("reduction overflow")?;
        } else {
            ensure!(f.units <= p.requested_units - opened[i], "entry overfilled");
            opened[i] += f.units;
            values[i] = f
                .price
                .checked_mul(Decimal::from(f.units))
                .and_then(|v| values[i].checked_add(v))
                .context("parallel entry receipt overflow")?;
        }
    }
    ensure!(
        opened == [p.hedge_filled, p.first_filled]
            && values == [p.hedge_value, p.first_value]
            && reduced == [p.unwind_hedge_filled, p.repair_filled],
        "parallel entry receipts disagree"
    );
    if let Some(r) = &pe.completion {
        let i = r.venue.index();
        let missing = opened[1 - i] - (opened[i] - completed);
        ensure!(
            r.units <= missing
                && opened[1 - i] > 0
                && r.units >= s.config.market.minimum_units(r.venue),
            "completion exceeds original deficit"
        );
        let opposite_avg = values[1 - i] / Decimal::from(opened[1 - i]);
        let wire = s
            .config
            .market
            .protected_price(r.venue, r.limit, r.side == Side::Buy)?;
        let protected = (opposite_avg - wire) * Decimal::from(r.side.sign());
        ensure!(
            protected >= completion_floor(s, p)?
                && wire * s.config.quantity(r.units) >= Decimal::TEN,
            "invalid completion price protection"
        );
    }
    let extra = excess(s, p);
    for (i, v) in [L, E].into_iter().enumerate() {
        ensure!(extra[i] >= 0, "entry rollback consumed paired units");
        let m = p.minimum_recovery.as_ref().filter(|m| m.venue() == v);
        let current = s
            .paired_units()
            .checked_add(opened[i] - reduced[i])
            .and_then(|q| q.checked_add(m.map_or(0, |m| m.added_units)))
            .and_then(|q| q.checked_sub(m.map_or(0, |m| m.exited_units)))
            .context("entry inventory overflow")?;
        ensure!(
            current >= 0 && s.positions[i].units == s.direction.open_side(v).sign() * current,
            "parallel entry inventory mismatch"
        );
    }
    for (r, terminal, v, name) in [
        (&p.repair, p.repair_terminal, E, "repair"),
        (&p.unwind_hedge, p.unwind_hedge_terminal, L, "unwind-hedge"),
    ] {
        if let Some(r) = r.as_ref().filter(|_| terminal) {
            let suffix = r.id.strip_prefix(&prefix).context("wrong rollback owner")?;
            ensure!(
                numbered(suffix, &format!("{name}-")) && request_ok(s, p, r, v, suffix, true),
                "invalid rollback identity"
            );
        }
        if let Some(r) = r.as_ref().filter(|_| !terminal) {
            let filled: i64 = s
                .fills
                .values()
                .filter(|f| f.order_id == r.id)
                .map(|f| f.units)
                .sum();
            ensure!(
                p.repair_attempt > 0
                    && request_ok(s, p, r, v, &format!("{name}-{}", p.repair_attempt), true)
                    && r.units >= filled
                    && r.units - filled <= extra[v.index()]
                    && p.minimum_recovery.is_none(),
                "invalid rollback request"
            );
        }
    }
    Ok(())
}

// The caller has revalidated the signal, protected spread, depth, funding,
// margins, both account identities, open orders and inventory on this frame.
pub(super) async fn start(
    s: &mut Snapshot,
    db: &mut Store,
    workers: &[AccountWorker; 2],
    books: &[Book; 2],
    now: u64,
    lighter_preflight: u64,
) -> Result<()> {
    let p = s.pending.as_ref().context("missing parallel reservation")?;
    ensure!(
        reserved_entry(s)
            && !p.hedge_terminal
            && !p.failed
            && workers.iter().all(AccountWorker::is_alive)
            && !s.paused
            && !s.stop_requested
            && !s.close_requested
            && !s.stop_after_close
            && !emergency_exit::active(s)
            && s.liquidation_protection.is_none()
            && s.live_orphan.is_none(),
        "invalid parallel dispatch"
    );
    let mut entropy = request(
        s,
        books,
        E,
        s.direction.open_side(E),
        p.requested_units,
        false,
        "first",
        now,
    )?;
    // Do not use the legacy post-fill "hedge" builder. The original limits
    // form a single conservative spread and are checked together by verify.
    let mut lighter = request(
        s,
        books,
        L,
        s.direction.open_side(L),
        p.requested_units,
        false,
        "entry-pair",
        now,
    )?;
    for r in [&mut lighter, &mut entropy] {
        r.expires_ms = r.expires_ms.min(now.saturating_add(ORIGINAL_WINDOW_MS));
    }
    lighter.id = format!("{}-v2-hedge", p.id);
    let mut next = s.clone();
    let op = next.pending.as_mut().unwrap();
    op.entry_hedge_retry = None;
    op.parallel_entry = Some(ParallelEntry {
        completion_cutoff_ms: Some(
            now.checked_add(TOTAL_WINDOW_MS)
                .context("entry deadline overflow")?,
        ),
        timing: Some(EntryTiming {
            started_ms: now,
            reserved_ms: now.saturating_sub(op.created_ms),
            ..Default::default()
        }),
        started_ms: now,
        observed_ms: now,
        completion: None,
        completion_terminal: false,
        rollback: false,
        reason: String::new(),
        rejected_minimum: None,
    });
    op.first = Some(entropy.clone());
    op.hedge = Some(lighter.clone());
    next.entry_funding_wait = None;
    verify(&next, next.pending.as_ref().unwrap())?;
    save(s, db, next, now, "parallel_entry_started")?;
    let (l, e) = tokio::join!(
        measure(
            Some(lighter_preflight),
            workers[0].submit_checked(lighter.clone(), Some(s.positions[0].units))
        ),
        measure(
            None,
            workers[1].submit_checked(entropy.clone(), Some(s.positions[1].units))
        )
    );
    observe(
        s,
        db,
        [(0, entropy, e), (1, lighter, l)],
        workers[0].now_ms().max(now),
        false,
    )
}

fn receipt(s: &mut Snapshot, slot: usize, r: &OrderRequest, reply: OrderResult) -> Result<()> {
    if reply.terminal {
        ensure!(
            s.fills
                .values()
                .filter(|f| f.order_id == r.id)
                .all(|f| reply.fills.contains(f)),
            "terminal entry history omits prior executions"
        );
    }
    if r.venue == L {
        lighter_vwap::verify(s, r, &reply.fills)?;
    } else {
        ensure!(
            reply.fills.iter().all(|f| f.price > Decimal::ZERO
                && f.units > 0
                && f.units <= r.units
                && f.units % s.config.market.venue_step(E) == 0
                && if r.side == Side::Buy {
                    f.price <= r.limit
                } else {
                    f.price >= r.limit
                }),
            "invalid Entropy execution"
        );
    }
    let rejected = reply.terminal
        && reply.fills.is_empty()
        && r.reduce_only
        && minimum_order_failure(&reply.reason);
    apply(s, slot, r, reply)?;
    if rejected {
        let wire = s
            .config
            .market
            .protected_price(r.venue, r.limit, r.side == Side::Buy)?;
        s.pending
            .as_mut()
            .unwrap()
            .parallel_entry
            .as_mut()
            .unwrap()
            .rejected_minimum = Some((r.venue, wire * s.config.quantity(r.units)));
    }
    verify(s, s.pending.as_ref().unwrap())
}

fn observe(
    s: &mut Snapshot,
    db: &mut Store,
    replies: impl IntoIterator<Item = (usize, OrderRequest, (Result<OrderResult>, Elapsed))>,
    now: u64,
    lookup: bool,
) -> Result<()> {
    let mut next = s.clone();
    let mut notes = Vec::new();
    let mut retreat = false;
    for (slot, r, (result, elapsed)) in replies {
        if let Some(t) = next
            .pending
            .as_mut()
            .and_then(|p| p.parallel_entry.as_mut())
            .and_then(|pe| pe.timing.as_mut())
        {
            t.record(&r, lookup, elapsed);
        }
        retreat |= r.reduce_only;
        let mut checked = next.clone();
        match result.and_then(|o| receipt(&mut checked, slot, &r, o)) {
            Ok(()) => {
                notes.push(format!("{:?} {}", r.venue, checked.reason));
                next = checked;
            }
            Err(e) => notes.push(format!("{:?} {e}", r.venue)),
        }
    }
    let p = next.pending.as_mut().unwrap();
    let waiting = outstanding(p);
    let pe = p.parallel_entry.as_mut().unwrap();
    pe.observed_ms = now;
    if p.first_terminal
        && p.hedge_terminal
        && let Some(t) = &mut pe.timing
    {
        t.originals_confirmed_ms
            .get_or_insert(now.saturating_sub(pe.started_ms));
    }
    let note = notes.join(" / ");
    if !pe.rollback {
        pe.reason = note.clone();
    }
    p.repair_retry_after_ms = (lookup && waiting || retreat && !waiting && excess(s, p) != [0, 0])
        .then(|| now.saturating_add(CHECK_AGAIN_MS));
    next.status = if waiting && now > p.created_ms.saturating_add(60_000) {
        Status::NeedsAttention
    } else if waiting || excess(s, p) != [0, 0] {
        Status::RecoveringExposure
    } else {
        Status::Recovering
    };
    next.reason = if waiting {
        format!("开仓回报待核对，仅查原单。{note}")
    } else {
        format!("开仓成交待持仓核对。{note}")
    };
    save(s, db, next, now, "parallel_entry_observed")
}

fn completion_floor(s: &Snapshot, p: &Operation) -> Result<Decimal> {
    Ok(
        (p.min_entry_spread.context("missing original threshold")? - Decimal::ONE)
            .max(s.config.entry_threshold(Decimal::ZERO))
            .max(Decimal::from(5)),
    )
}

fn completion_slot(v: Venue) -> usize {
    if v == E { 5 } else { 6 }
}

async fn lookup(
    s: &mut Snapshot,
    db: &mut Store,
    workers: &[AccountWorker; 2],
    now: u64,
) -> Result<()> {
    let p = s.pending.as_ref().unwrap();
    let pe = p.parallel_entry.as_ref().unwrap();
    let query = |v: Venue| {
        let slot = if v == E { 0 } else { 1 };
        let mut request = if v == E {
            p.first.as_ref().filter(|_| !p.first_terminal)
        } else {
            p.hedge.as_ref().filter(|_| !p.hedge_terminal)
        }
        .map(|r| (slot, r));
        if let Some(r) = pe
            .completion
            .as_ref()
            .filter(|r| r.venue == v && !pe.completion_terminal)
        {
            request = Some((completion_slot(v), r));
        }
        if v == E && !p.repair_terminal {
            if let Some(r) = &p.repair {
                request = Some((2, r));
            }
        }
        if v == L && !p.unwind_hedge_terminal {
            if let Some(r) = &p.unwind_hedge {
                request = Some((3, r));
            }
        }
        let item =
            request.map(|(slot, r)| (slot, r.clone(), venue::LookupEvidence::from_snapshot(s, r)));
        async move {
            let (slot, r, evidence) = item?;
            let result = measure(
                None,
                workers[v.index()].lookup_reconciled(r.clone(), evidence),
            )
            .await;
            Some((slot, r, result))
        }
    };
    let (l, e) = tokio::join!(query(L), query(E));
    observe(
        s,
        db,
        [l, e].into_iter().flatten(),
        workers[0].now_ms().max(now),
        true,
    )
}

/// A single opportunity, priced against the *actual* opposite fills. A hedge
/// that fails the budget goes directly to reduction; no waiting for a bounce.
pub(crate) fn completion(
    s: &Snapshot,
    books: &[Book; 2],
    accounts: &[AccountEvidence; 2],
    now: u64,
) -> Result<OrderRequest> {
    let p = s.pending.as_ref().unwrap();
    let pe = p.parallel_entry.as_ref().unwrap();
    let deadline = deadline(pe, now);
    ensure!(
        now >= pe.observed_ms && now >= pe.started_ms && now < deadline,
        "补差时间已过"
    );
    ensure!(
        !pe.rollback && pe.completion.is_none() && !outstanding(p),
        "已使用补差机会"
    );
    ensure!(
        !s.stop_requested
            && !s.paused
            && !s.close_requested
            && !s.stop_after_close
            && s.loss_stop.is_none()
            && s.entry_margin_block.is_none()
            && s.entry_funding_wait.is_none()
            && s.automatic_entry_pause.is_none()
            && !s.deferred_rules_recovery
            && strategy::funding_is_current(s, now)
            && s.lots.len() < s.config.max_groups
            && s.risk_valuation(books, now)?.estimated_total_pnl > -s.config.max_loss_usdc,
        "风控不允许新增仓位"
    );
    for (i, a) in accounts.iter().enumerate() {
        books[i].validate(now, s.config.book_max_age_ms)?;
        ensure!(a.equity > Decimal::ZERO, "账户权益不足");
        if let Some(liq) = a
            .liquidation_price
            .filter(|v| *v > Decimal::ZERO && a.position_units != 0)
        {
            let mid = books[i].mid().context("缺少强平距离计价依据")?;
            ensure!(
                (mid - liq) * Decimal::from(a.position_units.signum()) > mid * Decimal::new(5, 2),
                "持仓接近强平保护线"
            );
        }
    }
    let (v, filled, value, other) = if p.first_filled > p.hedge_filled {
        (L, p.first_filled, p.first_value, p.hedge_filled)
    } else {
        (E, p.hedge_filled, p.hedge_value, p.first_filled)
    };
    let step = s.config.market.venue_step(v);
    let qty = (filled - other) / step * step;
    ensure!(qty >= s.config.market.minimum_units(v), "差额不足最小数量");
    let side = s.direction.open_side(v);
    let mut r = request_with_slippage(
        s,
        books,
        v,
        side,
        qty,
        false,
        "entry-complete",
        now,
        Decimal::from(ENTRY_MAX_BPS),
    )?;
    let floor = completion_floor(s, p)?;
    let price = value / Decimal::from(filled);
    r.limit = match side {
        Side::Buy => r.limit.min(price - floor),
        Side::Sell => r.limit.max(price + floor),
    };
    let (px, worst) = books[v.index()].vwap(side, qty)?;
    let wire = s
        .config
        .market
        .protected_price(v, r.limit, side == Side::Buy)?;
    ensure!(
        (price - wire) * Decimal::from(side.sign()) >= floor,
        "价差取整后低于补差底线"
    );
    ensure!(
        if side == Side::Buy {
            worst <= wire
        } else {
            worst >= wire
        },
        "放宽后仍低于价差底线"
    );
    ensure!(
        s.config.quantity(qty) * wire >= Decimal::TEN,
        "差额按保护价不足最低金额"
    );
    let a = &accounts[v.index()];
    ensure!(
        accounts
            .iter()
            .all(|a| a.isolated && a.leverage == s.config.leverage)
            && (a.position_units == 0 || a.position_units.signum() == side.sign()),
        "补差持仓方向或保证金模式异常"
    );
    entry_margin::check_account(a, &s.config, qty, r.limit, side)?;
    let risk = px.max(r.limit);
    let ntl = s.config.quantity(qty) * risk;
    let fee = if v == L {
        s.config.fee_lighter
    } else {
        s.config.fee_entropy
    };
    ensure!(
        s.config.quantity(a.position_units.abs() + qty) * risk <= s.config.max_notional_per_venue
            && a.free_margin - ntl / Decimal::from(s.config.leverage) - ntl * fee
                >= s.config.min_free_margin,
        "补差保证金或持仓额度不足"
    );
    r.expires_ms = r.expires_ms.min(deadline);
    Ok(r)
}

// Price the reduction against the current book, never the original spread.
// A partial slice must leave a tradable tail unless the venue itself partially fills.
fn reduction(
    s: &Snapshot,
    books: &[Book; 2],
    now: u64,
    v: Venue,
    wanted: i64,
) -> Result<OrderRequest> {
    let p = s.pending.as_ref().unwrap();
    let b = &books[v.index()];
    b.validate(now, s.config.book_max_age_ms)?;
    let side = s.direction.open_side(v).opposite();
    let mut guard = recovery_slippage(p);
    let legal = |n, guard| {
        legal_reduction(
            s,
            v,
            side,
            n,
            protected_price_bound(s, b, v, side, Decimal::from(guard))?,
        )
    };
    while guard > 0 && !legal(wanted, guard)? {
        guard -= 1;
    }
    ensure!(legal(wanted, guard)?, MINIMUM_CLOSE_HALT);
    let bps = Decimal::from(guard);
    let mut qty = protected_repair_units(s, b, v, side, wanted, bps)?;
    if qty < wanted && wanted < s.positions[v.index()].units.abs() && !legal(wanted - qty, guard)? {
        let step = s.config.market.venue_step(v);
        let (mut lo, mut hi) = (1, wanted / step);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if legal(mid * step, guard)? {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        qty = wanted - lo * step;
    }
    ensure!(qty <= wanted && legal(qty, guard)?, "回滚可成交数量不足");
    let name = if v == L { "unwind-hedge" } else { "repair" };
    let r = request_with_slippage(s, books, v, side, qty, true, name, now, bps)?;
    if let Some((venue, prior)) = p.parallel_entry.as_ref().unwrap().rejected_minimum {
        let wire = s
            .config
            .market
            .protected_price(v, r.limit, side == Side::Buy)?;
        ensure!(
            venue != v || wire * s.config.quantity(r.units) > prior.max(Decimal::TEN),
            "回滚被平台最低金额限制，等待可合法减仓"
        );
    }
    ensure!(
        r.units == qty && r.reduce_only && legal_reduction(s, v, side, qty, r.limit)?,
        "invalid rollback"
    );
    Ok(r)
}

fn defer(
    s: &mut Snapshot,
    db: &mut Store,
    mut next: Snapshot,
    now: u64,
    reason: String,
) -> Result<()> {
    let p = next.pending.as_mut().unwrap();
    p.repair_retry_after_ms = Some(now.saturating_add(CHECK_AGAIN_MS));
    p.recovery_wait_reason = reason.clone();
    next.status = if now > p.created_ms.saturating_add(60_000) {
        Status::NeedsAttention
    } else {
        Status::RecoveringExposure
    };
    next.reason = format!("开仓差额待核对。{reason}");
    save(s, db, next, now, "parallel_entry_deferred")
}

pub(crate) async fn advance(
    s: &mut Snapshot,
    db: &mut Store,
    workers: &[AccountWorker; 2],
    books: &[Book; 2],
    now: u64,
    shared: Option<&RwLock<[Book; 2]>>,
) -> Result<()> {
    let p = s.pending.as_ref().context("missing entry")?;
    ensure!(
        p.minimum_recovery.is_none()
            && !emergency_exit::active(s)
            && s.live_orphan.is_none()
            && s.liquidation_protection.is_none(),
        "another recovery is active"
    );
    if p.repair_retry_after_ms.is_some_and(|t| now < t) {
        return Ok(());
    }
    verify(s, p)?;
    if outstanding(p) {
        return lookup(s, db, workers, now).await;
    }
    let pe = p.parallel_entry.as_ref().unwrap();
    let ((l, lt), (e, et)) = tokio::join!(
        measure(None, workers[0].reconcile_account()),
        measure(None, workers[1].reconcile_account())
    );
    let checked = workers[0].now_ms().max(now);
    let mut next = s.clone();
    if let Some(t) = &mut next
        .pending
        .as_mut()
        .unwrap()
        .parallel_entry
        .as_mut()
        .unwrap()
        .timing
    {
        t.account(L, lt);
        t.account(E, et);
    }
    let verified = (|| -> Result<_> {
        let a = [l?, e?];
        minimum_close::verified_accounts(s, &a, checked)?;
        ensure!(
            a.iter().all(|a| a.observed_ms >= pe.observed_ms),
            "等待成交后更新的持仓"
        );
        Ok(a)
    })();
    let accounts = match verified {
        Ok(a) => a,
        Err(e) => return defer(s, db, next, checked, e.to_string()),
    };
    let gaps = excess(s, p);
    if let Some(t) = &mut next
        .pending
        .as_mut()
        .unwrap()
        .parallel_entry
        .as_mut()
        .unwrap()
        .timing
    {
        t.accounts_verified_ms
            .get_or_insert(checked.saturating_sub(pe.started_ms));
        if gaps != [0, 0] && !pe.rollback && pe.completion.is_none() {
            t.completion_window_ms = Some(deadline(pe, checked).saturating_sub(checked));
        }
    }
    if gaps == [0, 0] {
        next.reason = if target(s, p) > 0 {
            "两平台开仓成交与持仓已核对"
        } else {
            "本次未形成配对仓位"
        }
        .into();
        let mut timing = next
            .pending
            .as_mut()
            .unwrap()
            .parallel_entry
            .as_mut()
            .unwrap()
            .timing
            .take();
        if let Some(t) = &mut timing {
            t.total_ms = Some(checked.saturating_sub(pe.started_ms));
        }
        next.finish_operation(checked)?;
        next.assert_reconciled(&accounts)?;
        db.commit_timed(&next, checked, "parallel_entry_reconciled", timing.as_ref())?;
        *s = next;
        return Ok(());
    }
    ensure!(s.config.auto_neutralize, "parallel entry recovery disabled");
    let fresh = shared.map(|lock| lock.read().unwrap().clone());
    let books = fresh.as_ref().unwrap_or(books);
    let op = next.pending.as_mut().unwrap();
    op.repair_retry_after_ms = None;
    op.recovery_wait_reason.clear();
    let entry = op.parallel_entry.as_mut().unwrap();
    if !entry.rollback {
        if entry.completion.is_none() {
            match completion(s, books, &accounts, checked) {
                Ok(r) => {
                    let i = r.venue.index();
                    let slot = completion_slot(r.venue);
                    entry.completion = Some(r.clone());
                    next.status = Status::RecoveringExposure;
                    next.reason = "仅补已核对的开仓差额一次".into();
                    verify(&next, next.pending.as_ref().unwrap())?;
                    save(s, db, next, checked, "parallel_entry_completion")?;
                    let result = measure(
                        (i == L.index()).then_some(accounts[i].observed_ms),
                        workers[i].submit_checked(r.clone(), Some(accounts[i].position_units)),
                    )
                    .await;
                    return observe(
                        s,
                        db,
                        [(slot, r, result)],
                        workers[0].now_ms().max(checked),
                        false,
                    );
                }
                Err(e) => entry.reason = e.to_string(),
            }
        }
        entry.rollback = true;
        op.failed = target(s, p) == 0;
    }
    // If the RH fill has an extra decimal, there can be two independent
    // remainders. Reconcile again between each reduction; never net across venues.
    let v = if gaps[0] >= gaps[1] { L } else { E };
    let i = v.index();
    let qty = gaps[i];
    op.recovery_slippage_bps = next_recovery_slippage(p);
    op.repair_attempt = op
        .repair_attempt
        .checked_add(1)
        .context("parallel rollback count overflow")?;
    let r = match reduction(&next, books, checked, v, qty) {
        Ok(r) => r,
        Err(e) => {
            if e.to_string() == MINIMUM_CLOSE_HALT
                && minimum_recovery::adopt_entry(&mut next, books, checked, v, qty)?
            {
                return save(s, db, next, checked, "parallel_entry_minimum");
            }
            return defer(s, db, next, checked, e.to_string());
        }
    };
    let op = next.pending.as_mut().unwrap();
    let pe = op.parallel_entry.as_mut().unwrap();
    pe.rejected_minimum = None;
    let slot = if v == E {
        op.repair = Some(r.clone());
        op.repair_terminal = false;
        2
    } else {
        op.unwind_hedge = Some(r.clone());
        op.unwind_hedge_terminal = false;
        3
    };
    next.status = Status::RecoveringExposure;
    next.reason = format!("只回退本次开仓多出的数量。{}", pe.reason);
    verify(&next, next.pending.as_ref().unwrap())?;
    save(s, db, next, checked, "parallel_entry_rollback")?;
    let result = measure(
        None,
        workers[i].submit_checked(r.clone(), Some(accounts[i].position_units)),
    )
    .await;
    observe(
        s,
        db,
        [(slot, r, result)],
        workers[0].now_ms().max(checked),
        false,
    )
}
