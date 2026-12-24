//! Normal OPENAI profit exits. Both initial requests share a single durable
//! attempt marker. Once it exists there is no transition back to initial send.
use super::*;
use std::sync::RwLock;

pub(crate) fn active(s: &Snapshot) -> bool {
    s.pending.as_ref().is_some_and(|op| op.parallel_close.is_some())
}

pub(crate) fn due(s: &Snapshot, now: u64) -> bool {
    s.pending.as_ref().is_some_and(|op| op.parallel_close.is_some()
        && op.minimum_recovery.is_none() && op.repair_retry_after_ms.is_none_or(|t| now >= t))
}

fn save(s: &mut Snapshot, db: &mut Store, next: Snapshot, at: u64, event: &str) -> Result<()> {
    db.commit(&next, at, event)?;
    *s = next;
    Ok(())
}

fn check_positions(s: &Snapshot, p: &Operation) -> Result<()> {
    accounting::verify_parallel_close_receipts(s, p)?;
    let held = s.paired_units();
    ensure!(p.requested_units <= held && p.entry_hedge_retry.is_none()
        && s.positions[0].units == s.direction.sign() * (held - p.first_filled)
        && s.positions[1].units == -s.direction.sign() * (held - p.hedge_filled - p.repair_filled),
        "parallel close position mismatch");
    Ok(())
}

// Called only after repricing and normal_exit_eligible on these same books.
// A preparation failure on either venue must leave both workers untouched.
pub(super) async fn start(s: &mut Snapshot, db: &mut Store, workers: &[AccountWorker; 2],
    books: &[Book; 2], now: u64) -> Result<()> {
    let p = s.pending.as_ref().context("no profit close")?;
    ensure!(p.first_venue == Venue::Lighter && p.action == Action::Close
        && !p.first_terminal && !p.hedge_terminal && !p.failed && p.parallel_close.is_none()
        && [ &p.first, &p.hedge, &p.repair, &p.align_close, &p.unwind_hedge ].iter().all(|r| r.is_none())
        && p.first_filled == 0 && p.hedge_filled == 0 && p.repair_filled == 0
        && !p.close_allocations.is_empty() && !s.close_requested && s.loss_stop.is_none()
        && workers.iter().all(AccountWorker::is_alive), "invalid parallel profit reservation");
    let build = |venue, name| -> Result<OrderRequest> {
        let side = s.direction.side(venue, Action::Close);
        let r = request(s, books, venue, side, p.requested_units, true, name, now)?;
        ensure!(r.units == p.requested_units && legal_reduction(s, venue, side, r.units, r.limit)?,
            "invalid paired reduction");
        Ok(r)
    };
    let lighter = build(Venue::Lighter, "first")?;
    let entropy = build(Venue::Entropy, "hedge")?;
    let mut next = s.clone();
    let op = next.pending.as_mut().unwrap();
    op.parallel_close = Some(ParallelClose { observed_ms: now, ..Default::default() });
    op.first = Some(lighter.clone());
    op.hedge = Some(entropy.clone());
    check_positions(&next, next.pending.as_ref().unwrap())?;
    save(s, db, next, now, "parallel_close_started")?;
    // Neither side waits for the other acknowledgement. Never short-circuit
    // the sibling future on a transport error.
    let (l,e) = tokio::join!(workers[0].submit(lighter.clone()), workers[1].submit(entropy.clone()));
    observe(s, db, [(0, lighter, l), (1, entropy, e)], workers[0].now_ms().max(now), false)
}

fn receipt(s: &mut Snapshot, slot: usize, r: &OrderRequest, reply: OrderResult) -> Result<()> {
    ensure!(r.reduce_only && r.side == s.direction.side(r.venue, Action::Close), "invalid close side");
    if reply.terminal {
        ensure!(s.fills.values().filter(|f| f.order_id == r.id).all(|f| reply.fills.contains(f)),
            "terminal history omits a prior fill");
    }
    if r.venue == Venue::Lighter {
        lighter_vwap::verify(s, r, &reply.fills)?;
    } else {
        for f in &reply.fills {
            ensure!(f.units > 0 && f.units <= r.units && f.units % s.config.market.venue_step(r.venue) == 0
                && f.price > Decimal::ZERO && if r.side == Side::Buy { f.price <= r.limit } else { f.price >= r.limit },
                "invalid parallel close receipt");
        }
    }
    let terminal = reply.terminal;
    let refused = terminal && reply.fills.is_empty() && minimum_order_failure(&reply.reason);
    apply(s, slot, r, reply)?;
    let p = s.pending.as_mut().unwrap();
    if refused && matches!(slot, 2 | 4) {
        let wire = s.config.market.protected_price(r.venue, r.limit, r.side == Side::Buy)?;
        p.parallel_close.as_mut().unwrap().rejected_minimum = Some((r.venue, wire * s.config.quantity(r.units)));
    }
    if terminal {
        match slot {
            2 => p.repair = None,
            4 => p.align_close = None,
            _ => {}
        }
    }
    check_positions(s, s.pending.as_ref().unwrap())
}

fn outstanding(p: &Operation) -> bool {
    !p.first_terminal || !p.hedge_terminal || p.repair.is_some() || p.align_close.is_some()
}

fn observe(s: &mut Snapshot, db: &mut Store,
    replies: impl IntoIterator<Item=(usize, OrderRequest, Result<OrderResult>)>, now: u64, lookup: bool) -> Result<()> {
    let mut next = s.clone();
    let mut error = None;
    let mut repair = false;
    for (slot, r, reply) in replies {
        repair |= matches!(slot, 2 | 4);
        // Roll back only this receipt on malformed data, retaining the valid
        // sibling and the original ID for an authenticated, read-only lookup.
        let mut checked = next.clone();
        match reply.and_then(|o| receipt(&mut checked, slot, &r, o)) {
            Ok(()) => next = checked,
            Err(e) => error = Some(format!("{:?}: {e}", r.venue)),
        }
    }
    let p = next.pending.as_mut().unwrap();
    p.parallel_close.as_mut().unwrap().observed_ms = now;
    let querying = outstanding(p);
    let mismatch = p.first_filled != p.hedge_filled + p.repair_filled;
    let retry = if querying { lookup } else { repair && mismatch };
    p.repair_retry_after_ms = retry.then(|| now.saturating_add(REPAIR_RETRY_DELAY_MS));
    let overdue = (querying || mismatch) && now > p.created_ms.saturating_add(60_000);
    next.status = if overdue { Status::NeedsAttention } else if querying || mismatch {
        Status::RecoveringExposure
    } else { Status::Recovering };
    next.reason = if querying {
        format!("平仓回报待核对，仅查原单，不重复发单。{}", error.unwrap_or_default())
    } else if mismatch {
        "两边平仓数量不同，核对持仓后只补平差额".into()
    } else { "平仓回报已齐，正在核对两边实际持仓".into() };
    save(s, db, next, now, "parallel_close_observed")
}

async fn lookup(s: &mut Snapshot, db: &mut Store, workers: &[AccountWorker;2], now: u64) -> Result<()> {
    let p = s.pending.as_ref().unwrap();
    let (l,e) = if !p.first_terminal || !p.hedge_terminal {
        ensure!(p.align_close.is_none() && p.repair.is_none(), "repair before both original orders settled");
        (p.first.as_ref().filter(|_|!p.first_terminal).map(|r|(0,r)),
         p.hedge.as_ref().filter(|_|!p.hedge_terminal).map(|r|(1,r)))
    } else {
        ensure!(p.align_close.is_none() || p.repair.is_none(), "conflicting residual orders");
        (p.align_close.as_ref().map(|r|(4,r)),p.repair.as_ref().map(|r|(2,r)))
    };
    let fetch = |item: Option<(usize, &OrderRequest)>| {
        let owned = item.map(|(slot, r)| (slot, r.clone(), venue::LookupEvidence::from_snapshot(s, r)));
        async move {
            let (slot, r, evidence) = owned?;
            let result = workers[r.venue.index()].lookup_reconciled(r.clone(), evidence).await;
            Some((slot, r, result))
        }
    };
    let (l,e) = tokio::join!(fetch(l), fetch(e));
    observe(s, db, [l,e].into_iter().flatten(), workers[0].now_ms().max(now), true)
}

fn defer(s: &mut Snapshot, db: &mut Store, now: u64, reason: String, guard: Option<u32>) -> Result<()> {
    let mut next = s.clone();
    let p = next.pending.as_mut().unwrap();
    if let Some(bps) = guard { p.recovery_slippage_bps = bps; }
    p.repair_retry_after_ms = Some(now.saturating_add(REPAIR_RETRY_DELAY_MS));
    p.recovery_wait_reason = reason.clone();
    next.status = if now > p.created_ms.saturating_add(60_000) {
        Status::NeedsAttention
    } else { Status::RecoveringExposure };
    next.reason = format!("平仓待核对，暂停新增订单。{reason}");
    save(s, db, next, now, "parallel_close_deferred")
}

// The deficit is a base quantity, never a dollar amount. Do not round up,
// reopen the filled side or use another lot as a source of quantity.
fn reduction(s: &Snapshot, books: &[Book;2], now: u64, gap: i64) -> Result<(usize, OrderRequest)> {
    let (slot, venue, suffix) = if gap > 0 {
        (2, Venue::Entropy, "repair")
    } else {
        (4, Venue::Lighter, "align-close")
    };
    let b = &books[venue.index()];
    b.validate(now, s.config.book_max_age_ms)?;
    let side = s.direction.side(venue, Action::Close);
    let step = s.config.market.venue_step(venue);
    let wanted = gap.abs() / step * step;
    ensure!(wanted > 0, "剩余差额小于交易平台数量精度，禁止向上取整");
    let p = s.pending.as_ref().unwrap();
    let mut guard = recovery_slippage(p);
    // A wider sell protection can itself make an otherwise legal order fall
    // below the minimum. Tighten only when that is the obstacle, never widen
    // beyond the selected guard. The book must still fill the proposed slice.
    let valid_at = |bps: u32| legal_reduction(s, venue, side, wanted,
        protected_price_bound(s, b, venue, side, Decimal::from(bps))?);
    if !valid_at(guard)? && valid_at(0)? {
        while guard > 0 && !valid_at(guard)? { guard -= 1; }
    }
    let guard = Decimal::from(guard);
    let mut qty = wanted;
    if venue == Venue::Lighter {
        let limit = protected_price_bound(s, b, venue, side, guard)?;
        let legal = |units| legal_reduction(s, venue, side, units, limit);
        ensure!(legal(wanted)?, MINIMUM_CLOSE_HALT);
        qty = protected_repair_units(s, b, venue, side, wanted, guard)?;
        // Avoid creating an untradeable tail when only partial depth is available.
        if qty < wanted && wanted < s.positions[0].units.abs() && !legal(wanted - qty)? {
            let (mut lo, mut hi) = (1, wanted);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if legal(mid)? { hi = mid; } else { lo = mid + 1; }
            }
            qty = wanted - lo;
        }
        ensure!(legal(qty)?, "insufficient depth");
    }
    let r = request_with_slippage(s, books, venue, side, qty, true, suffix, now, guard)?;
    if let Some((v, prior)) = p.parallel_close.as_ref().unwrap().rejected_minimum {
        let wire = s.config.market.protected_price(venue, r.limit, r.side == Side::Buy)?;
        ensure!(v != venue || s.config.quantity(r.units) * wire > prior.max(Decimal::TEN),
            "平台拒绝最低金额，等待满足更高成交金额");
    }
    ensure!(r.units <= gap.abs() && r.reduce_only && legal_reduction(s,venue,side,r.units,r.limit)?,
        "invalid parallel close residual");
    Ok((slot,r))
}

pub(crate) async fn advance(s: &mut Snapshot, db: &mut Store, workers: &[AccountWorker;2],
    books: &[Book;2], now: u64, shared: Option<&RwLock<[Book;2]>>) -> Result<()> {
    if !due(s,now) { return Ok(()); }
    ensure!(!emergency_exit::active(s) && s.liquidation_protection.is_none() && s.live_orphan.is_none(),
        "another exit owns this account");
    let p = s.pending.as_ref().unwrap();
    check_positions(s,p)?;
    if outstanding(p) {
        return lookup(s,db,workers,now).await;
    }

    // No balances inferred from a timeout or a price movement. After the
    // final terminal receipt independently confirm both accounts, even if
    // both IOC orders reported zero, before releasing this reservation.
    let (l,e) = tokio::join!(workers[0].reconcile_account(), workers[1].reconcile_account());
    let checked = workers[0].now_ms().max(now);
    let verified = (|| -> Result<_> {
        let accounts = [l?,e?];
        minimum_close::verified_accounts(s, &accounts, checked)?;
        let at = p.parallel_close.as_ref().unwrap().observed_ms;
        ensure!(accounts.iter().all(|a|a.observed_ms >= at), "等待成交后的最新持仓");
        Ok(accounts)
    })();
    let accounts = match verified {
        Ok(a) => a,
        Err(e) => return defer(s,db,checked,e.to_string(),None),
    };
    let gap = p.first_filled - p.hedge_filled - p.repair_filled;
    let mut next = s.clone();
    if gap == 0 {
        next.reason = if p.first_filled > 0 {"两平台平仓成交与持仓已核对"} else {"两边均未成交，等待重新确认止盈条件"}.into();
        next.finish_operation(checked)?;
        next.assert_reconciled(&accounts)?;
        return save(s,db,next,checked,"parallel_close_reconciled");
    }
    ensure!(s.config.auto_neutralize, "parallel repair disabled");
    let fresh = shared.map(|lock|lock.read().unwrap().clone());
    let books = fresh.as_ref().unwrap_or(books);
    let guard = next_recovery_slippage(p);
    let op = next.pending.as_mut().unwrap();
    op.recovery_slippage_bps = guard;
    op.repair_attempt = op.repair_attempt.checked_add(1).context("parallel repair count overflow")?;
    op.repair_retry_after_ms = None;
    op.recovery_wait_reason.clear();
    let (slot, r) = match reduction(&next,books,checked,gap) {
        Ok(pair) => pair,
        Err(e) => {
            let minimum = (gap > 0 && gap % s.config.common_step() == 0 && e.to_string() == minimum_close::WAIT)
                || (gap < 0 && s.config.market.is_openai() && e.to_string() == MINIMUM_CLOSE_HALT);
            if minimum
                && minimum_recovery::adopt_parallel(&mut next,books,checked)? {
                return save(s,db,next,checked,"parallel_minimum_reserved");
            }
            return defer(s,db,checked,e.to_string(),Some(guard));
        }
    };
    let op = next.pending.as_mut().unwrap();
    op.parallel_close.as_mut().unwrap().rejected_minimum = None;
    if slot == 2 {
        op.repair_terminal = false;
        op.repair = Some(r.clone());
    } else {
        op.align_close_terminal = false;
        op.align_close = Some(r.clone());
    }
    next.status = if checked > p.created_ms.saturating_add(60_000) {
        Status::NeedsAttention
    } else { Status::RecoveringExposure };
    next.reason = "正在补平已核对的平仓差额".into();
    save(s, db, next, checked, "parallel_repair_started")?;
    let result = workers[r.venue.index()].submit(r.clone()).await;
    observe(s,db,[(slot,r,result)],workers[0].now_ms().max(checked),false)
}
