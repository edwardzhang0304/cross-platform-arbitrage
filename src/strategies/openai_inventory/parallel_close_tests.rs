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
    sync::{Arc, Mutex},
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
            assert!(r.reduce_only && r.venue == ex.account.venue && (0..=r.units).contains(&units));
            assert_eq!(r.side.sign(), -ex.account.position_units.signum());
            assert!(r.units <= ex.account.position_units.abs());
            ex.account.position_units += units * r.side.sign();
            let mut receipt = OrderResult {
                rejection: None, exchange_created_ms: None, terminal: true,
                reason: if units == 0 { "synthetic IOC rejection" } else { "synthetic IOC" }.into(),
                fills: if units == 0 { vec![] } else { vec![Fill {
                    id: format!("fill-{}", r.id), order_id: r.id.clone(), venue: r.venue,
                    side: r.side, units, price: r.limit, fee: Decimal::ZERO, time_ms: r.created_ms,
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
        run.db.export_replay(&path).unwrap();
        (run.db, run.s) = Store::open(&path, &run.s.config).unwrap();
    }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

impl Run {
    fn new(reverse: bool, script: [Vec<Response>; 2], barrier: bool) -> Self {
        let now = crate::domain::now_ms();
        let mut s = seed(MarketPair::Openai, 1, reverse, 60_000);
        s.config.moving_spread = true;
        s.config.execution_slippage_bps = Decimal::ONE;
        s.config.close_slice_notional = Decimal::from(150);
        s.funding_synced_ms = now - 3_000;
        // Open at 50, arm at 40, then confirm a rebound to 43 twice.
        for (time, spread) in [(now - 2_000, "40"), (now - 1_000, "43"), (now, "43")] {
            let b = quotes(&s, spread, time);
            let a = accounts(&s, time);
            s.pending = strategy::evaluate(&mut s, &b, &a, time).unwrap();
            assert_eq!(s.pending.is_some(), time == now);
        }
        let op = s.pending.as_ref().unwrap();
        assert_eq!((op.action, op.requested_units), (Action::Close, QTY));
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
            AccountWorker::spawn(v, Mode::Paper, true, Box::new(backend)).unwrap()
        });
        Self { s, db, workers, exchanges, operation_id, now }
    }

    async fn tick(&mut self, spread: &str) {
        self.now = self.now.max(crate::domain::now_ms());
        for ex in &self.exchanges { ex.lock().unwrap().account.observed_ms = self.now; }
        let b = quotes(&self.s, spread, self.now);
        execution::advance(&mut self.s, &mut self.db, &self.workers, &b, self.now).await.unwrap();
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
        assert!(p.minimum_recovery.is_none() && p.repair_retry_after_ms.is_some());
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
