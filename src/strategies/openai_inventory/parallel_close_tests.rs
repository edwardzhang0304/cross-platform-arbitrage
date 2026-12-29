//! End-to-end checks through the ordinary decision, journal and account workers.
//! The simulated exchange owns its positions independently of the strategy ledger.
use super::{
    profit_decay_tests::{accounts, books, seed},
    store::Store,
    venue::{AccountWorker, BoxFuture, VenueBackend},
    *,
};
use rust_decimal::Decimal;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::Barrier;

const QTY: i64 = 1_000;

enum Response {
    Done(i64),
    Lost(i64),
    Nonterminal(i64),
}
use Response::*;

struct Exchange {
    account: AccountEvidence,
    script: VecDeque<Response>,
    sent: Vec<OrderRequest>,
    lookups: Vec<String>,
    unresolved: Option<(String, OrderResult)>,
    reads: usize,
}

struct Backend {
    exchange: Arc<Mutex<Exchange>>,
    gate: Option<Arc<Barrier>>,
}

impl VenueBackend for Backend {
    fn submit_checked(&mut self, r: OrderRequest, expected: Option<i64>) -> BoxFuture<'_, OrderResult> {
        let guarded = r.venue == Venue::Lighter && r.id.contains("-v2-min-");
        assert_eq!(expected, guarded.then(||self.exchange.lock().unwrap().account.position_units));
        self.submit(r)
    }

    fn submit(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            if let Some(gate) = self.gate.take() {
                // Neither venue can acknowledge until both receive their IOC.
                gate.wait().await;
            }
            let mut ex = self.exchange.lock().unwrap();
            ex.sent.push(r.clone());
            let reply = ex.script.pop_front().expect("unexpected additional order");
            let units = match reply { Done(n) | Lost(n) | Nonterminal(n) => n };
            assert!(r.venue == ex.account.venue && (0..=r.units).contains(&units));
            if r.reduce_only {
                assert_eq!(r.side.sign(), -ex.account.position_units.signum());
                assert!(r.units <= ex.account.position_units.abs());
            } else {
                assert!(r.venue == Venue::Lighter && r.id.contains("-v2-min-add-"));
                assert_eq!(r.side.sign(), ex.account.position_units.signum());
            }
            ex.account.position_units += units * r.side.sign();
            let price = if r.venue == Venue::Lighter {
                MarketPair::Openai.protected_price(r.venue, r.limit, r.side == Side::Buy)?
            } else { r.limit };
            let fee = if r.id.contains("-v2-min-") { Decimal::new(1, 4) } else { Decimal::ZERO };
            let mut receipt = OrderResult {
                rejection: None, exchange_created_ms: None, terminal: true,
                reason: if units == 0 { "synthetic IOC rejection" } else { "synthetic IOC" }.into(),
                fills: if units == 0 { vec![] } else { vec![Fill {
                    id: format!("fill-{}", r.id), order_id: r.id.clone(), venue: r.venue,
                    side: r.side, units, price, fee, time_ms: r.created_ms,
                }] },
            };
            if !matches!(reply, Done(_)) {
                assert!(ex.unresolved.is_none());
                ex.unresolved = Some((r.id, receipt.clone()));
                if matches!(reply, Lost(_)) { anyhow::bail!("lost acknowledgement"); }
                receipt.terminal = false;
            }
            Ok(receipt)
        })
    }

    fn lookup(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            let mut ex = self.exchange.lock().unwrap();
            let (id, receipt) = ex.unresolved.take().expect("queried an already terminal order");
            assert_eq!(id, r.id);
            ex.lookups.push(id);
            Ok(receipt)
        })
    }

    fn account(&mut self) -> BoxFuture<'_, AccountEvidence> {
        Box::pin(async move {
            let mut ex = self.exchange.lock().unwrap();
            ex.reads += 1;
            let mut a = ex.account.clone();
            a.observed_ms = a.observed_ms.max(crate::domain::now_ms());
            Ok(a)
        })
    }
}

fn quotes(s: &Snapshot, spread: &str, now: u64) -> [Book; 2] {
    let mut b = books(s, spread, now);
    for book in &mut b {
        book.asks[0].price += Decimal::from(1200);
        book.bids[0].price += Decimal::from(1200);
    }
    b
}

struct Run {
    s: Snapshot,
    db: Store,
    workers: [AccountWorker; 2],
    exchanges: [Arc<Mutex<Exchange>>; 2],
    operation_id: String,
    now: u64,
}

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let dir = Self(std::env::temp_dir().join(format!("parallel-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir(&dir.0).unwrap();
        dir
    }
    fn restart(&self, run: &mut Run) {
        let path = self.0.join("state.sqlite");
        if path.exists() {
            // Drop the SQLite handle and its exclusive lock before loading again.
            run.db = Store::offline_replay(&run.s.config).unwrap().0;
        } else {
            run.db.export_replay(&path).unwrap();
        }
        (run.db, run.s) = Store::open(&path, &run.s.config).unwrap();
    }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

impl Run {
    fn new(reverse: bool, script: [Vec<Response>; 2], barrier: bool) -> Self {
        Self::with_slice(reverse, script, barrier, 150, QTY)
    }

    fn with_slice(reverse: bool, script: [Vec<Response>; 2], barrier: bool,
        notional: i64, expected: i64) -> Self {
        let now = crate::domain::now_ms();
        let mut s = seed(MarketPair::Openai, 1, reverse, 60_000);
        s.config.moving_spread = true;
        s.config.execution_slippage_bps = Decimal::ONE;
        s.config.close_slice_notional = Decimal::from(notional);
        s.funding_synced_ms = now - 3_000;
        // Open at 50, arm at 40, then confirm a rebound to 43 twice.
        for (time, spread) in [(now - 2_000, "40"), (now - 1_000, "43"), (now, "43")] {
            let b = quotes(&s, spread, time);
            let a = accounts(&s, time);
            s.pending = strategy::evaluate(&mut s, &b, &a, time).unwrap();
            assert_eq!(s.pending.is_some(), time == now);
        }
        let op = s.pending.as_ref().unwrap();
        assert_eq!((op.action, op.requested_units), (Action::Close, expected));
        let operation_id = op.id.clone();
        let (mut db, _) = Store::offline_replay(&s.config).unwrap();
        db.commit(&s, now, "operation_reserved").unwrap();
        let mut scripts = script.into_iter();
        let exchanges = accounts(&s, now).map(|account| Arc::new(Mutex::new(Exchange {
            account, script: scripts.next().unwrap().into(), sent: vec![], lookups: vec![],
            unresolved: None, reads: 0,
        })));
        let gate = barrier.then(|| Arc::new(Barrier::new(2)));
        let workers = [Venue::Lighter, Venue::Entropy].map(|v| {
            let backend = Backend {exchange: exchanges[v.index()].clone(), gate: gate.clone()};
            let guarded=venue::GuardedBackend {inner: Box::new(backend), lease: Arc::new(||true)};
            AccountWorker::spawn(v, Mode::Paper, true, Box::new(guarded)).unwrap()
        });
        Self { s, db, workers, exchanges, operation_id, now }
    }

    async fn tick(&mut self, spread: &str) {
        self.now = self.now.max(crate::domain::now_ms());
        for ex in &self.exchanges { ex.lock().unwrap().account.observed_ms = self.now; }
        let b = quotes(&self.s, spread, self.now);
        execution::advance(&mut self.s, &mut self.db, &self.workers, &b, self.now).await.unwrap();
    }

    async fn minimum_tick(&mut self, fresh: bool) -> bool {
        let mut b = quotes(&self.s, "43", crate::domain::now_ms());
        {
            let mut ex = self.exchanges[0].lock().unwrap();
            let mark = b[0].mid().unwrap();
            ex.account.entry_margin = Some(entry_margin::EntryMarginEvidence {
                reported_available: Some(ex.account.free_margin), collateral: Some(ex.account.free_margin),
                allocated_margin: Some(100.into()), unrealized_pnl: Some(Decimal::ZERO),
                position_value: Some(mark * self.s.config.quantity(ex.account.position_units.abs())),
                mark_price: Some(mark), initial_margin_fraction: Some(Decimal::new(3333, 4)), isolated_only: true,
            });
        }
        if !fresh { b[0].connected = false; }
        let mut note = String::new();
        let progress = execution::minimum_recovery::advance(
            &mut self.s, &mut self.db, &self.workers, &RwLock::new(b), &mut None, &mut note,
        ).await.unwrap();
        if !note.is_empty() { eprintln!("synthetic minimum: {note}"); }
        progress
    }

    async fn settle(&mut self) {
        for _ in 0..5 {
            if self.s.pending.is_none() { break; }
            self.tick("43").await;
        }
        assert!(self.s.pending.is_none(), "{}", self.s.reason);
    }

    fn orders(&self) -> [Vec<i64>; 2] {
        self.exchanges.each_ref().map(|ex| ex.lock().unwrap().sent.iter().map(|r| r.units).collect())
    }

    fn check_reduction(&self, closed: i64) {
        assert!(self.s.pending.is_none());
        assert_eq!(self.s.paired_units(), QTY - closed);
        assert_eq!(self.s.closed_groups, u64::from(closed == QTY));
        let booked: i64 = self.s.closed_lot_allocations.get(&self.operation_id)
            .into_iter().flatten().map(|a| a.units).sum();
        assert_eq!(booked, closed);
        for ex in &self.exchanges {
            let ex = ex.lock().unwrap();
            let actual = self.s.positions[ex.account.venue.index()].units;
            assert_eq!(actual, ex.account.position_units);
            assert_eq!(actual.abs(), QTY - closed);
            assert!(ex.script.is_empty() && ex.unresolved.is_none());
        }
    }
}

#[tokio::test]
async fn both_orders_reach_workers_before_either_can_acknowledge() {
    let mut run = Run::new(false, [vec![Done(QTY)], vec![Done(QTY)]], true);
    tokio::time::timeout(Duration::from_secs(2), run.tick("43"))
        .await.expect("a serial sender cannot pass the two-worker barrier");
    assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
    let [l, e] = run.exchanges.each_ref().map(|ex| ex.lock().unwrap().sent[0].clone());
    assert_eq!(l.created_ms, e.created_ms);
    assert_ne!(l.id, e.id);
    assert!(l.limit - e.limit <= Decimal::from(45));
    run.settle().await;
    run.check_reduction(QTY);
}

#[tokio::test]
async fn matched_partial_and_zero_receipts_never_reissue_the_original_quantity() {
    for n in [0, 600] {
        let mut run = Run::new(false, [vec![Done(n)], vec![Done(n)]], false);
        run.settle().await;
        assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
        run.check_reduction(n);
        // Both a zero execution and a partial one require two fresh signals.
        let now = run.s.last_action_ms;
        for (offset, spread) in [(1_000, "43"), (2_000, "46"), (3_000, "43"), (4_000, "43")] {
            let time = now + offset;
            let b = quotes(&run.s, spread, time);
            let a = accounts(&run.s, time);
            let next = strategy::evaluate(&mut run.s, &b, &a, time).unwrap();
            if offset < 4_000 {
                assert!(next.is_none());
            } else {
                let next = next.unwrap();
                assert_eq!((next.action, next.requested_units), (Action::Close, QTY - n));
                assert_ne!(next.id, run.operation_id);
            }
        }
    }
}

#[tokio::test]
async fn only_lagging_venue_reduces_the_exact_gap_in_either_direction() {
    for reverse in [false, true] {
        for (small, large) in [(0, QTY), (400, 700)] {
            for behind in 0..2 {
                let script = std::array::from_fn(|i| if i == behind {
                    vec![Done(small), Done(large - small)]
                } else {vec![Done(large)]});
                let mut run = Run::new(reverse, script, false);
                run.tick("43").await;
                assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
                run.settle().await;
                assert_eq!(run.orders()[behind], vec![QTY, large - small]);
                assert_eq!(run.orders()[1 - behind], vec![QTY]);
                run.check_reduction(large);
                assert!(run.exchanges.iter().all(|ex| ex.lock().unwrap().reads > 0));
            }
        }
    }
}

#[tokio::test]
async fn lost_ack_and_repeated_partial_fill_are_looked_up_by_original_id_after_restart() {
    let dir = Temp::new();
    let mut run = Run::new(false, [vec![Lost(QTY)], vec![Nonterminal(400), Lost(600)]], false);
    run.tick("43").await;
    assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
    dir.restart(&mut run);
    let p = run.s.pending.as_ref().unwrap();
    assert!(p.parallel_close.is_some() && p.first.is_some() && p.hedge.is_some());
    assert!(!p.first_terminal && !p.hedge_terminal);
    run.settle().await;
    assert_eq!(run.orders(), [vec![QTY], vec![QTY, 600]]);
    run.check_reduction(QTY);
    for ex in &run.exchanges {
        let ex = ex.lock().unwrap();
        assert_eq!(ex.lookups, ex.sent.iter().map(|r| r.id.clone()).collect::<Vec<_>>());
    }
    assert_eq!(run.s.fills.len(), 5, "two opening, two original close and one repair fill");
}

#[tokio::test]
async fn preflight_discards_both_orders_when_protected_contraction_or_funding_fails() {
    for stale in [false, true] {
        let mut run = Run::new(false, [vec![], vec![]], false);
        if stale { run.s.funding_synced_ms = 0; }
        // 5.10 gross is under the 5U floor at the two protected limits.
        run.tick(if stale { "43" } else { "44.9" }).await;
        assert!(run.orders().iter().all(Vec::is_empty));
        run.check_reduction(0);
    }
}

#[tokio::test]
async fn no_gap_order_while_accounts_disagree_or_show_outstanding_orders() {
    for mismatch in [false, true] {
        let mut run = Run::new(false, [vec![Done(QTY)], vec![Done(400)]], false);
        run.tick("43").await;
        {
            let mut ex = run.exchanges[0].lock().unwrap();
            if mismatch { ex.account.position_units = -600; } else { ex.account.open_orders = 1; }
        }
        run.tick("43").await;
        assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
        assert!(run.s.pending.is_some());
        assert_eq!(run.s.paired_units(), QTY);
        assert!(run.s.closed_lot_allocations.is_empty());
    }
}

#[tokio::test]
async fn prior_loss_latch_preserves_the_protective_serial_exit() {
    let mut run = Run::new(false, [vec![Done(QTY)], vec![Done(QTY)]], false);
    let b = quotes(&run.s, "400", run.now);
    assert!(strategy::enforce_loss_limit(&mut run.s, &b, run.now).unwrap());
    assert!(run.s.loss_stop.is_some() && run.s.close_requested);
    run.tick("400").await;
    assert_eq!(run.orders(), [vec![QTY], vec![]]);
    assert!(run.s.pending.as_ref().unwrap().parallel_close.is_none());
}

#[tokio::test]
async fn retry_waits_three_seconds_and_only_reduces_the_remaining_gap_with_a_new_id() {
    let mut run = Run::new(false, [vec![Done(400), Done(200), Done(400)], vec![Done(QTY)]], false);
    run.tick("43").await;
    // A confirmed single-leg exposure still requires repair if spreads move away.
    run.tick("50").await;
    assert_eq!(run.orders(), [vec![QTY, 600], vec![QTY]]);
    let p = run.s.pending.as_ref().unwrap();
    let retry = p.repair_retry_after_ms.unwrap();
    assert_eq!(retry, p.parallel_close.as_ref().unwrap().observed_ms + 3_000);
    assert!(!execution::parallel_close::due(&run.s, retry - 1));
    assert!(execution::parallel_close::due(&run.s, retry));
    run.now = retry;
    run.settle().await;
    assert_eq!(run.orders(), [vec![QTY, 600, 400], vec![QTY]]);
    let ex = run.exchanges[0].lock().unwrap();
    assert_ne!(ex.sent[1].id, ex.sent[2].id);
    assert!(ex.sent[2].created_ms >= retry);
    drop(ex);
    run.check_reduction(QTY);
}

#[tokio::test]
async fn rejected_entropy_repair_keeps_its_backoff_and_attempt_identity_on_restart() {
    let dir = Temp::new();
    let mut run = Run::new(false, [vec![Done(QTY)], vec![Done(400), Done(0), Done(600)]], false);
    run.tick("43").await;
    run.tick("43").await;
    assert_eq!(run.orders(), [vec![QTY], vec![QTY, 600]]);
    let retry = run.s.pending.as_ref().unwrap().repair_retry_after_ms.unwrap();
    dir.restart(&mut run);
    let b = quotes(&run.s, "43", retry - 1);
    execution::advance(&mut run.s, &mut run.db, &run.workers, &b, retry - 1).await.unwrap();
    assert_eq!(run.orders(), [vec![QTY], vec![QTY, 600]]);
    run.now = retry;
    run.settle().await;
    assert_eq!(run.orders(), [vec![QTY], vec![QTY, 600, 600]]);
    run.check_reduction(QTY);
    let ex = run.exchanges[1].lock().unwrap();
    assert_ne!(ex.sent[1].id, ex.sent[2].id);
    assert!(ex.sent[2].created_ms >= retry);
}

#[tokio::test]
async fn incomplete_terminal_history_is_not_a_zero_fill_or_authority_to_resend() {
    let mut run = Run::new(false, [vec![Done(QTY)], vec![Nonterminal(400)]], false);
    run.tick("43").await;
    run.exchanges[1].lock().unwrap().unresolved.as_mut().unwrap().1.fills.clear();
    run.tick("43").await;
    let op = run.s.pending.as_ref().unwrap();
    assert!(op.first_terminal && !op.hedge_terminal);
    assert_eq!((op.first_filled, op.hedge_filled), (QTY, 400));
    assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
    assert_eq!(run.exchanges[1].lock().unwrap().lookups.len(), 1);
    assert!(run.s.closed_lot_allocations.is_empty());
}

#[tokio::test]
async fn illegal_partial_dust_or_substep_gap_cannot_consume_another_lot() {
    // Lighter is short 0.001 of its reduction, or Entropy is short 0.0001.
    for (l, e) in [(590, 600), (601, 600)] {
        let mut run = Run::new(false, [vec![Done(l)], vec![Done(e)]], false);
        run.tick("43").await;
        run.tick("43").await;
        assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
        let p = run.s.pending.as_ref().unwrap();
        if l < e {
            assert_eq!(p.minimum_recovery.as_ref().unwrap().original_units, e - l);
        } else {
            assert!(p.minimum_recovery.is_none() && p.repair_retry_after_ms.is_some());
        }
        assert_eq!(run.s.closed_groups, 0);
    }
    // The opposite small partial deficit belongs to the existing Entropy bridge.
    let mut run = Run::new(false, [vec![Done(600)], vec![Done(590)]], false);
    run.tick("43").await;
    run.tick("43").await;
    let m = run.s.pending.as_ref().unwrap().minimum_recovery.as_ref().unwrap();
    assert_eq!((m.original_units, m.added_units), (10, 0));
    assert_eq!(run.orders(), [vec![QTY], vec![QTY]]);
}

#[tokio::test]
async fn inherited_lighter_close_replays_split_fills_and_lost_minimum_orders_exactly_once() {
    let dir = Temp::new();
    // Synthetic 1343/1300 books. A 13 U slice is 90 units; 75 is the
    // smallest tradable Lighter order, and 20 units need matching.
    let mut run = Run::with_slice(false, [vec![Lost(70), Lost(75), Lost(95)], vec![Done(90)]],
        false, 13, 90);
    run.tick("43").await;
    {
        let mut ex = run.exchanges[0].lock().unwrap();
        let receipt = &mut ex.unresolved.as_mut().unwrap().1;
        // The expensive fill arrives first. Weighted price is just inside
        // the wire guard, but one individual price would fail a per-fill check.
        let mut low = receipt.fills[0].clone();
        low.id.push_str("-second");
        low.units = 50;
        low.price -= Decimal::new(10, 2);
        receipt.fills[0].units = 20;
        receipt.fills[0].price += Decimal::new(24, 2);
        receipt.fills.push(low);
    }
    // State persisted by an older build: first receipt was rejected as a
    // whole, the sibling was booked, and the operator has stopped entries.
    run.s.status = Status::NeedsAttention;
    run.s.stop_requested = true;
    run.db.commit(&run.s, run.now, "synthetic_pending_close").unwrap();
    dir.restart(&mut run);
    assert_eq!((run.s.positions[0].units, run.s.positions[1].units), (-QTY, QTY - 90));
    run.tick("43").await;
    let p = run.s.pending.as_ref().unwrap();
    assert!(p.first_terminal && p.hedge_terminal, "{}", run.s.reason);
    assert_eq!((p.first_filled, p.hedge_filled), (70, 90));
    run.tick("43").await;
    assert_eq!(run.orders(), [vec![90], vec![90]]);
    assert_eq!(run.s.pending.as_ref().unwrap().minimum_recovery.as_ref().unwrap().original_units, 20);

    for (phase, qty, reduce) in [("min-add-1", 75, false), ("min-exit-1", 95, true)] {
        let before = run.orders();
        run.exchanges[1].lock().unwrap().account.open_orders = 1;
        assert!(!run.minimum_tick(true).await);
        run.exchanges[1].lock().unwrap().account.open_orders = 0;
        assert_eq!(run.orders(), before, "an open sibling order must block both recovery phases");
        assert!(!run.minimum_tick(true).await);
        let m = run.s.pending.as_ref().unwrap().minimum_recovery.as_ref().unwrap();
        let r = m.current.as_ref().unwrap_or_else(|| panic!("{}", run.s.reason));
        assert_eq!(r.id, format!("{}-v2-{phase}", run.operation_id));
        assert_eq!((r.venue, r.units, r.reduce_only), (Venue::Lighter, qty, reduce));
        assert!(run.s.closed_lot_allocations.is_empty());
        let sent = run.orders();
        dir.restart(&mut run);
        let m = run.s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap();
        assert!(m.current.as_ref().unwrap().id.ends_with(phase));
        // Advance only the simulated retry deadline. Re-read the exact ID
        // even without quotes. A lost reply never allows a second submission.
        m.retry_after_ms = 0;
        assert!(run.minimum_tick(false).await, "{}", run.s.reason);
        assert_eq!(run.orders(), sent);
        assert!(run.s.pending.is_some() && run.s.closed_lot_allocations.is_empty());
        dir.restart(&mut run);
    }
    // Even after all fills, neither stale balances nor open orders may
    // release this close reservation or cause any additional trade.
    run.exchanges[1].lock().unwrap().account.open_orders = 1;
    assert!(!run.minimum_tick(false).await);
    run.exchanges[1].lock().unwrap().account.open_orders = 0;
    run.exchanges[0].lock().unwrap().account.position_units -= 1;
    assert!(!run.minimum_tick(false).await);
    run.exchanges[0].lock().unwrap().account.position_units += 1;
    assert!(run.minimum_tick(false).await, "{}", run.s.reason);
    run.check_reduction(90);
    assert_eq!(run.orders(), [vec![90, 75, 95], vec![90]]);
    assert!(run.s.stop_requested && run.s.paused);
    let l = run.exchanges[0].lock().unwrap();
    assert_eq!(l.lookups, l.sent.iter().map(|r| r.id.clone()).collect::<Vec<_>>());
    drop(l);
    assert_eq!(run.s.fills.len(), 7);
    assert_eq!(run.s.opened_groups, 1);
    let now = crate::domain::now_ms();
    let report = accounting::AccountingCache::default().report(&run.s, &quotes(&run.s, "43", now), now);
    let cash: Decimal = run.s.fills.values().filter(|f| f.order_id.starts_with(&run.operation_id))
        .map(|f| -run.s.config.quantity(f.units) * f.price * Decimal::from(f.side.sign()) - f.fee).sum();
    let expected = run.s.config.quantity(90) * Decimal::from(50) + cash;
    assert_eq!(report.closed_net_profit, Some(expected));
    // The daily ledger apportions one fill 20/95 and 75/95 before
    // summing. Ignore only the last decimal places of that division.
    assert_eq!(report.daily_profit.unwrap().total.round_dp(24), expected);

    // Replay a funding settlement strictly between the add and exit. Of
    // 1,005 funded units, 910 remain in the lot and 95 belong to the exit.
    let mut replay = run.s.clone();
    for f in replay.fills.values_mut() {
        if f.order_id.ends_with("-v2-min-add-1") { f.time_ms = now + 1; }
        if f.order_id.ends_with("-v2-min-exit-1") { f.time_ms = now + 3; }
    }
    accounting::record_funding(&mut replay, Funding {
        id: "synthetic-bridge".into(), venue: Venue::Lighter, time_ms: now + 2,
        amount: Decimal::new(-1005, 5),
    }).unwrap();
    let report = accounting::AccountingCache::default().report(&replay, &quotes(&replay, "43", now + 4), now + 4);
    assert_eq!(report.lots[0].remaining_funding, Some(Decimal::new(-910, 5)));
    assert_eq!(report.closed_net_profit, Some(expected - Decimal::new(95, 5)));
    assert_eq!(report.daily_profit.unwrap().total.round_dp(24), expected - Decimal::new(95, 5));
}

#[tokio::test]
async fn lighter_bridge_requires_real_capacity_and_both_books_and_checks_tampering() {
    let mut run = Run::with_slice(false, [vec![Done(73)], vec![Done(90)]], false, 13, 90);
    run.tick("43").await;
    run.tick("43").await;
    let now = crate::domain::now_ms();
    let b = quotes(&run.s, "43", now);
    let plan = |s: &Snapshot, books: &[Book; 2]| execution::minimum_recovery::plan(s, books, now);
    let add = plan(&run.s, &b).unwrap();
    assert_eq!((add.units, add.side, add.reduce_only), (75, Side::Sell, false));
    for mutate in [
        (|s: &mut Snapshot| s.pending.as_mut().unwrap().first_terminal = false) as fn(&mut Snapshot),
        |s| s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap().original_units += 1,
        |s| s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap().lighter = false,
        |s| s.pending.as_mut().unwrap().first_filled += 1,
        |s| s.pending.as_mut().unwrap().close_allocations.clear(),
        |s| s.fills.retain(|_, f| !f.order_id.ends_with("-v2-first")),
        |s| s.config.auto_neutralize = false,
        |s| s.loss_stop = Some(LossStop {at_ms: 1, net_pnl: (-30).into()}),
        |s| s.config.max_notional_per_venue = Decimal::TEN,
    ] {
        let mut altered = run.s.clone();
        mutate(&mut altered);
        assert!(plan(&altered, &b).is_err());
    }
    let mut thin = b.clone();
    thin[0].asks[0].units = 91; // 75 + 17 requires 92 units of combined exit depth.
    assert!(plan(&run.s, &thin).is_err());
    let mut stale = b.clone();
    stale[1].connected = false;
    assert!(plan(&run.s, &stale).is_err());
    let mut high = b.clone();
    high[0].asks[0].price = 2100.into();
    high[0].bids[0].price = 2100.into();
    // Keep the simulated total loss limit outside this artificial price shock.
    let mut capped = run.s.clone();
    capped.config.max_loss_usdc = 1000.into();
    assert_eq!(plan(&capped, &high).unwrap().units, 50);
    run.s.funding_synced_ms = 0;
    assert!(!run.minimum_tick(true).await);
    run.s.funding_synced_ms = now;
    run.exchanges[0].lock().unwrap().account.free_margin = Decimal::ZERO;
    assert!(!run.minimum_tick(true).await);
    assert_eq!(run.orders(), [vec![90], vec![90]]);
}

#[tokio::test]
async fn reverse_lighter_bridge_retries_only_a_proven_zero_and_honors_native_step() {
    let mut run = Run::with_slice(true, [vec![Done(73), Done(0), Done(77), Done(94)], vec![Done(90)]],
        false, 12, 90);
    run.tick("43").await;
    run.tick("43").await;
    assert!(!run.minimum_tick(true).await);
    let m = run.s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap();
    assert!(m.lighter && m.current.is_none() && m.add_attempts == 1 && m.added_units == 0);
    let retry = m.retry_after_ms;
    assert!(execution::minimum_recovery::plan(&run.s, &quotes(&run.s, "43", retry-1), retry-1).is_err());
    run.s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap().retry_after_ms = 0;
    for _ in 0..3 { assert!(run.minimum_tick(true).await, "{}",run.s.reason); }
    run.check_reduction(90);
    let ex = run.exchanges[0].lock().unwrap();
    assert_eq!(ex.sent.len(), 4);
    assert_ne!(ex.sent[1].id, ex.sent[2].id);
    assert_eq!((ex.sent[2].side, ex.sent[2].units), (Side::Buy, 77));
    assert!(ex.sent[3].reduce_only && ex.sent[3].side == Side::Sell && ex.sent[3].units == 94);
}

#[tokio::test]
async fn zero_direct_exit_then_lower_price_allows_one_topup_without_reusing_exit_id() {
    let dir = Temp::new();
    let mut run = Run::with_slice(false, [vec![Done(20), Done(0), Done(75), Done(145)], vec![Done(90)]],
        false, 13, 90);
    run.tick("43").await;
    run.tick("43").await;
    // A price rise makes the exact 70-unit reduction legal. Its final
    // receipt confirms zero fills before the price falls below 10 U again.
    let mut high = quotes(&run.s, "43", crate::domain::now_ms());
    for book in &mut high {
        book.asks[0].price += Decimal::from(100);
        book.bids[0].price += Decimal::from(100);
    }
    assert!(!execution::minimum_recovery::advance(
        &mut run.s, &mut run.db, &run.workers, &RwLock::new(high), &mut None, &mut String::new(),
    ).await.unwrap());
    assert_eq!(run.orders(), [vec![90, 70], vec![90]]);
    dir.restart(&mut run);
    let m = run.s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap();
    assert!(m.current.is_none() && m.exit_attempts == 1 && m.exited_units == 0);
    m.retry_after_ms = 0;
    for _ in 0..3 { assert!(run.minimum_tick(true).await, "{}", run.s.reason); }
    run.check_reduction(90);
    assert_eq!(run.orders(), [vec![90, 70, 75, 145], vec![90]]);
    let l = run.exchanges[0].lock().unwrap();
    for (r, suffix, reduce) in [(&l.sent[1], "exit-1", true), (&l.sent[2], "add-1", false),
                                (&l.sent[3], "exit-2", true)] {
        assert_eq!(r.id, format!("{}-v2-min-{suffix}", run.operation_id));
        assert_eq!(r.reduce_only, reduce);
    }
}

#[tokio::test]
async fn lighter_positive_temporary_fill_never_replenishes_and_only_the_remainder_can_exit() {
    for (script, expected, complete) in [
        (vec![Done(70), Done(55), Done(75)], vec![90, 75, 75], true),
        (vec![Done(70), Done(75), Done(20), Done(75)], vec![90, 75, 95, 75], true),
        (vec![Done(70), Done(15)], vec![90, 75], false),
        (vec![Done(70), Done(75), Done(80)], vec![90, 75, 95], false),
    ] {
        let mut run = Run::with_slice(false, [script, vec![Done(90)]], false, 13, 90);
        run.tick("43").await;
        run.tick("43").await;
        for _ in 0..5 {
            let Some(p) = &mut run.s.pending else { break; };
            p.minimum_recovery.as_mut().unwrap().retry_after_ms = 0;
            run.minimum_tick(true).await;
        }
        assert_eq!(run.orders(), [expected, vec![90]], "{}", run.s.reason);
        let l = run.exchanges[0].lock().unwrap();
        assert_eq!(l.sent.iter().filter(|r| !r.reduce_only).count(), 1);
        assert!(l.sent.iter().skip(2).all(|r| r.reduce_only && r.side == Side::Buy));
        drop(l);
        if complete {
            run.check_reduction(90);
        } else {
            let m = run.s.pending.as_ref().unwrap().minimum_recovery.as_ref().unwrap();
            assert!(m.current.is_none() && m.add_attempts == 1);
            assert!(run.s.closed_lot_allocations.is_empty());
            assert_eq!(run.s.paired_units(), QTY);
        }
    }
}

#[tokio::test]
async fn emergency_takeover_preserves_both_unknown_original_requests() {
    let mut run = Run::new(false, [vec![Lost(QTY)], vec![Lost(0)]], false);
    run.tick("43").await;
    emergency_exit::latch(&mut run.s, run.now).unwrap();
    let prior = &run.s.emergency_exit.as_ref().unwrap().prior;
    assert_eq!(prior.len(), 2);
    for order in prior {
        assert!(!order.terminal);
        let ex = run.exchanges[order.request.venue.index()].lock().unwrap();
        assert_eq!(order.request.id, ex.sent[0].id);
    }
}

#[tokio::test]
async fn minimum_sell_uses_tighter_legal_limit_before_any_temporary_topup() {
    let mut run = Run::new(false, [vec![Done(600)], vec![Done(530), Done(70)]], false);
    run.tick("43").await;
    let now = crate::domain::now_ms();
    let mut b = quotes(&run.s, "43", now);
    for book in &mut b {
        for level in book.bids.iter_mut().chain(book.asks.iter_mut()) {
            level.price += Decimal::new(1286,1);
        }
    }
    // At 1428.60, 0.007 can sell for 10.0002. Even 1 bp would fail at the
    // wire price. A legal, protected reduction is possible at the best bid.
    execution::advance(&mut run.s, &mut run.db, &run.workers, &b, now).await.unwrap();
    assert_eq!(run.orders(), [vec![QTY], vec![QTY,70]]);
    let req = run.exchanges[1].lock().unwrap().sent[1].clone();
    assert!(req.reduce_only && req.limit == Decimal::new(14286,1));
    run.settle().await;
    run.check_reduction(600);
}

#[tokio::test]
async fn unconfirmed_repair_cannot_finish_or_cause_a_new_attempt_with_incomplete_history() {
    let mut run = Run::new(false, [vec![Done(400), Nonterminal(200)],vec![Done(900)]],false);
    run.tick("43").await;
    run.tick("43").await;
    let p = run.s.pending.as_ref().unwrap();
    let id = p.align_close.as_ref().unwrap().id.clone();
    assert_eq!(p.first_filled,600);
    run.exchanges[0].lock().unwrap().unresolved.as_mut().unwrap().1.fills.clear();
    run.tick("43").await;
    assert_eq!(run.orders(),[vec![QTY,500],vec![QTY]]);
    assert_eq!(run.exchanges[0].lock().unwrap().lookups,vec![id]);
    let p = run.s.pending.as_ref().unwrap();
    assert!(!p.align_close_terminal && p.align_close.is_some());
    assert_eq!(p.align_close_filled,200);
    assert_eq!(run.s.paired_units(),QTY);
}

#[tokio::test]
async fn venue_minimum_refusal_does_not_repeat_the_same_reduction_after_restart() {
    let temp = Temp::new();
    let mut run = Run::new(false, [vec![Done(QTY)],vec![Done(900), Lost(0)]],false);
    run.tick("43").await;
    run.tick("43").await;
    run.exchanges[1].lock().unwrap().unresolved.as_mut().unwrap().1.reason =
        "Order must have minimum value".to_string();
    run.tick("43").await;
    temp.restart(&mut run);
    run.now = run.s.pending.as_ref().unwrap().repair_retry_after_ms.unwrap();
    run.tick("43").await;
    assert_eq!(run.orders(),[vec![QTY],vec![QTY,100]]);
    assert!(run.s.pending.as_ref().unwrap().parallel_close.as_ref().unwrap().rejected_minimum.is_some());
    assert_eq!(run.s.closed_groups,0);
}

#[tokio::test]
async fn group_loss_stop_uses_parallel_reduction_and_recovers_a_lost_reply_without_resending() {
    for reverse in [false,true] {
        let mut run = Run::new(reverse, [vec![Lost(QTY)],vec![Done(QTY)]],true);
        // Replace the fixture's unsent profit proposal with a fresh stop.
        run.s.pending = None;
        run.s.group_stops.insert(run.s.lots[0].id.clone(), false);
        run.now += 1000;
        let b=quotes(&run.s,"160",run.now);
        let a=accounts(&run.s,run.now);
        let op=strategy::evaluate(&mut run.s,&b,&a,run.now).unwrap().unwrap();
        assert_eq!(op.action,Action::Close);
        run.operation_id=op.id.clone();
        run.s.pending=Some(op);
        run.db.commit(&run.s,run.now,"operation_reserved").unwrap();
        tokio::time::timeout(Duration::from_secs(2),run.tick("160")).await.unwrap();
        assert_eq!(run.orders(),[vec![QTY],vec![QTY]]);
        for exchange in &run.exchanges {
            assert!(exchange.lock().unwrap().sent[0].reduce_only);
        }
        run.settle().await;
        assert_eq!(run.orders(),[vec![QTY],vec![QTY]]);
        run.check_reduction(QTY);
        assert!(run.s.group_stops.is_empty());
    }
}
