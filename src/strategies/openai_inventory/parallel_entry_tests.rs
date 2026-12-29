//! End-to-end checks through the ordinary decision, journal and account workers.
//! The simulated exchange owns its positions independently of the strategy ledger.
use super::{
    profit_decay_tests::{accounts, books},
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

const QTY: i64 = 970;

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
    fn submit_checked(
        &mut self,
        r: OrderRequest,
        expected: Option<i64>,
    ) -> BoxFuture<'_, OrderResult> {
        assert_eq!(
            expected,
            Some(self.exchange.lock().unwrap().account.position_units)
        );
        self.submit(r)
    }

    fn submit(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            if !r.reduce_only && !r.id.contains("-v2-min-") {
                assert_eq!(
                    venue::entry_preflight_ms().is_some(),
                    r.venue == Venue::Lighter
                );
                venue::timed_entry_step(venue::EntryStep::Preflight, async {}).await;
                venue::timed_entry_step(venue::EntryStep::Send, async {}).await;
            }
            if let Some(gate) = self.gate.take() {
                // Neither venue can acknowledge until both receive their IOC.
                gate.wait().await;
            }
            let mut ex = self.exchange.lock().unwrap();
            ex.sent.push(r.clone());
            let reply = ex.script.pop_front().expect("unexpected additional order");
            let units = match reply {
                Done(n) | Lost(n) | Nonterminal(n) => n,
            };
            assert!(r.venue == ex.account.venue && (0..=r.units).contains(&units));
            if r.reduce_only {
                assert_eq!(r.side.sign(), -ex.account.position_units.signum());
                assert!(r.units <= ex.account.position_units.abs());
            } else {
                if ex.account.position_units != 0 {
                    assert_eq!(r.side.sign(), ex.account.position_units.signum());
                }
            }
            ex.account.position_units += units * r.side.sign();
            let price =
                MarketPair::Openai.protected_price(r.venue, r.limit, r.side == Side::Buy)?;
            let fee = if r.id.contains("-v2-min-") {
                Decimal::new(1, 4)
            } else {
                Decimal::ZERO
            };
            let mut receipt = OrderResult {
                rejection: None,
                exchange_created_ms: None,
                terminal: true,
                reason: if units == 0 {
                    "synthetic IOC rejection"
                } else {
                    "synthetic IOC"
                }
                .into(),
                fills: if units == 0 {
                    vec![]
                } else {
                    vec![Fill {
                        id: format!("fill-{}", r.id),
                        order_id: r.id.clone(),
                        venue: r.venue,
                        side: r.side,
                        units,
                        price,
                        fee,
                        time_ms: r.created_ms,
                    }]
                },
            };
            if !matches!(reply, Done(_)) {
                assert!(ex.unresolved.is_none());
                ex.unresolved = Some((r.id, receipt.clone()));
                if matches!(reply, Lost(_)) {
                    anyhow::bail!("lost acknowledgement");
                }
                receipt.terminal = false;
            }
            Ok(receipt)
        })
    }

    fn lookup(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            assert!(venue::entry_preflight_ms().is_none());
            venue::timed_entry_step(venue::EntryStep::Orders, async {}).await;
            venue::timed_entry_step(venue::EntryStep::Fills, async {}).await;
            let mut ex = self.exchange.lock().unwrap();
            let (id, receipt) = ex
                .unresolved
                .take()
                .expect("queried an already terminal order");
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
        let dir = Self(std::env::temp_dir().join(format!("paired-entry-{}", uuid::Uuid::new_v4())));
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
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn quotes(s: &Snapshot, spread: &str, now: u64) -> [Book; 2] {
    let mut b = books(s, spread, now);
    for book in &mut b {
        book.bids[0].price += Decimal::from(1420);
        book.asks[0].price += Decimal::from(1420);
    }
    b
}

impl Run {
    fn reserve(reverse: bool, now: u64) -> Snapshot {
        let mut c = crate::profiles::paper_config(MarketPair::Openai).unwrap();
        c.set_initial_capital(10).unwrap();
        let mut s = Snapshot::new(c).unwrap();
        s.instance_id = "sim-entry".into();
        s.direction = if reverse {
            Direction::LighterLong
        } else {
            Direction::LighterShort
        };
        s.status = Status::Running;
        s.funding_synced_ms = now - 3000;
        // Authorize the same protected 30 U floor as the original execution
        // scenarios, using the full 1 U manual allowance before dispatch.
        let preview = quotes(&s, "31", now - 3000);
        let a = accounts(&s, now - 3000);
        let q = manual_entry::preview(&s, &preview, Some(&a), now - 3000).unwrap();
        let b = quotes(&s, "30", now);
        let a = accounts(&s, now);
        manual_entry::accept(&mut s, &q, &b, Some(&a), now).unwrap();
        s.pending = strategy::evaluate(&mut s, &b, &a, now).unwrap();
        assert_eq!(s.pending.as_ref().unwrap().created_ms, now);
        s
    }

    fn new(reverse: bool, script: [Vec<Response>; 2]) -> Self {
        let now = crate::domain::now_ms();
        let s = Self::reserve(reverse, now);
        let op = s.pending.as_ref().unwrap();
        assert_eq!((op.action, op.requested_units), (Action::Open, QTY));
        let operation_id = op.id.clone();
        let (mut db, _) = Store::offline_replay(&s.config).unwrap();
        db.commit(&s, now, "operation_reserved").unwrap();
        let mut scripts = script.into_iter();
        let exchanges = accounts(&s, now).map(|account| {
            Arc::new(Mutex::new(Exchange {
                account,
                script: scripts.next().unwrap().into(),
                sent: vec![],
                lookups: vec![],
                unresolved: None,
                reads: 0,
            }))
        });
        let gate = Arc::new(Barrier::new(2));
        let workers = [Venue::Lighter, Venue::Entropy].map(|v| {
            let backend = Backend {
                exchange: exchanges[v.index()].clone(),
                gate: Some(gate.clone()),
            };
            let guarded = venue::GuardedBackend {
                inner: Box::new(backend),
                lease: Arc::new(|| true),
            };
            AccountWorker::spawn(v, Mode::Paper, true, Box::new(guarded)).unwrap()
        });
        Self {
            s,
            db,
            workers,
            exchanges,
            operation_id,
            now,
        }
    }

    async fn tick(&mut self, spread: &str) {
        let t = self.now.max(crate::domain::now_ms());
        let b = quotes(&self.s, spread, t);
        self.drive(b, t).await;
    }
    async fn drive(&mut self, b: [Book; 2], t: u64) {
        self.now = t;
        for ex in &self.exchanges {
            ex.lock().unwrap().account.observed_ms = t;
        }
        tokio::time::timeout(
            Duration::from_secs(3),
            execution::advance(&mut self.s, &mut self.db, &self.workers, &b, t),
        )
        .await
        .unwrap()
        .unwrap();
    }
    fn sent(&self, i: usize) -> Vec<OrderRequest> {
        self.exchanges[i].lock().unwrap().sent.clone()
    }
    fn entry(&self) -> &ParallelEntry {
        self.s
            .pending
            .as_ref()
            .unwrap()
            .parallel_entry
            .as_ref()
            .unwrap()
    }
    fn assert_balanced(&self, n: i64) {
        assert!(self.s.pending.is_none(), "{}", self.s.reason);
        assert_eq!(self.s.paired_units(), n);
        assert_eq!(self.s.lots.len(), usize::from(n > 0));
        if n > 0 {
            assert!(self.s.manual_entry_ids.contains(&self.operation_id));
        }
        for (i, ex) in self.exchanges.iter().enumerate() {
            let ex = ex.lock().unwrap();
            assert_eq!(ex.account.position_units, self.s.positions[i].units);
            assert_eq!(ex.account.position_units.abs(), n);
            assert!(ex.script.is_empty());
            let ids: std::collections::HashSet<_> = ex.sent.iter().map(|r| &r.id).collect();
            assert_eq!(ids.len(), ex.sent.len());
        }
    }
}

#[tokio::test]
async fn parallel_originals_share_strict_threshold_and_are_durable_before_either_receipt() {
    for reverse in [false, true] {
        let mut r = Run::new(reverse, [vec![Done(QTY)], vec![Done(QTY)]]);
        let floor = r.s.pending.as_ref().unwrap().min_entry_spread.unwrap();
        r.tick("30").await;
        let (l, e) = (r.sent(0), r.sent(1));
        assert_eq!((l.len(), e.len()), (1, 1), "{}", r.s.reason);
        assert_eq!(l[0].created_ms, e[0].created_ms);
        assert!((l[0].limit - e[0].limit).abs() >= floor);
        r.tick("30").await;
        r.assert_balanced(QTY);
        assert!(r.s.lots[0].entry_spread >= floor);
        let mut blocked = Run::new(reverse, [vec![], vec![]]);
        blocked.tick("29.9").await;
        assert!(blocked.sent(0).is_empty() && blocked.sent(1).is_empty());
    }
}

#[tokio::test]
async fn manual_open_then_add_survives_rounding_boundary_without_resizing_or_resubmitting() {
    for reverse in [false, true] {
        let mut r = Run::new(reverse, [vec![Done(QTY)], vec![Done(QTY)]]);
        r.tick("30").await;
        r.tick("30").await;
        r.assert_balanced(QTY);
        for ex in &r.exchanges {
            ex.lock().unwrap().script.push_back(Done(950));
        }
        let t = r.now.max(crate::domain::now_ms());
        let a = accounts(&r.s, t);
        let mut b = quotes(&r.s, "36", t);
        for book in &mut b {
            book.asks[0].price += Decimal::new(4094, 2);
            book.bids[0].price += Decimal::new(4094, 2);
        }
        let q = manual_entry::preview(&r.s, &b, Some(&a), t).unwrap();
        assert!(q.adding);
        assert_eq!(q.units, 950);
        // A 0.01 move on both sides changes the rounded 150 U order size,
        // but the original 0.095 is still available at the original spread.
        for book in &mut b {
            book.asks[0].price += Decimal::new(1, 2);
            book.bids[0].price += Decimal::new(1, 2);
        }
        assert_eq!(manual_entry::preview(&r.s, &b, Some(&a), t).unwrap().units, 940);
        let mut thin = b.clone();
        thin[0].asks[0].units = 940;
        thin[0].bids[0].units = 940;
        assert!(manual_entry::accept(&mut r.s, &q, &thin, Some(&a), t).is_err());
        manual_entry::accept(&mut r.s, &q, &b, Some(&a), t).unwrap();
        r.s.pending = strategy::evaluate(&mut r.s, &b, &a, t).unwrap();
        assert_eq!(r.s.pending.as_ref().unwrap().requested_units, 950);
        r.db.commit(&r.s, t, "operation_reserved").unwrap();
        r.drive(b.clone(), t).await;
        r.drive(b.clone(), t).await;
        assert!(r.s.pending.is_none());
        assert_eq!(r.s.lots.len(), 2);
        assert_eq!(r.s.manual_entry_ids.len(), 2);
        assert_eq!(r.s.paired_units(), QTY + 950);
        assert!(manual_entry::accept(&mut r.s, &q, &b, Some(&a), t).is_err());
        for i in 0..2 {
            assert_eq!(r.sent(i).iter().map(|o| o.units).collect::<Vec<_>>(), [QTY, 950]);
        }
    }
}

#[tokio::test]
async fn seven_thousandths_above_minimum_complete_only_the_difference_on_either_venue() {
    for reverse in [false, true] {
        for missing in 0..2 {
            let mut scripts = [vec![Done(QTY)], vec![Done(QTY)]];
            scripts[missing] = vec![Done(900), Done(70)];
            let mut r = Run::new(reverse, scripts);
            r.tick("30").await;
            let floor = r.s.pending.as_ref().unwrap().min_entry_spread.unwrap();
            let mut b = quotes(&r.s, "30", r.now);
            // Reprice only the unfilled leg by 0.8 U. The strict initial budget
            // no longer works, but completion can concede up to 1 U per unit.
            let delta = Decimal::new(8, 1)
                * Decimal::from(r.s.direction.open_side(b_venue(missing)).sign());
            b[missing].asks[0].price += delta;
            b[missing].bids[0].price += delta;
            r.drive(b, r.now).await;
            let req = r.entry().completion.as_ref().expect(&r.s.reason);
            assert_eq!(
                (req.venue.index(), req.units, req.reduce_only),
                (missing, 70, false)
            );
            assert_eq!(
                req.expires_ms,
                (req.created_ms + 3000).min(r.entry().started_ms + 10000)
            );
            assert!(r.s.config.quantity(req.units) * req.limit >= Decimal::TEN);
            r.tick("30").await;
            r.assert_balanced(QTY);
            let spread = r.s.lots[0].entry_spread;
            assert!(
                spread >= floor - Decimal::ONE && spread < floor,
                "{spread} vs {floor}"
            );
        }
    }
}
fn b_venue(i: usize) -> Venue {
    [Venue::Lighter, Venue::Entropy][i]
}

#[tokio::test]
async fn unknown_initial_and_completion_survive_restart_and_cannot_duplicate() {
    let mut r = Run::new(false, [vec![Lost(900), Lost(70)], vec![Nonterminal(QTY)]]);
    let temp = Temp::new();
    r.tick("30").await;
    temp.restart(&mut r);
    r.tick("30").await;
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 1));
    r.tick("30").await;
    assert!(r.entry().completion.is_some());
    temp.restart(&mut r);
    r.tick("30").await;
    r.tick("30").await;
    assert_eq!(r.exchanges[0].lock().unwrap().lookups.len(), 2);
    assert_eq!(r.exchanges[1].lock().unwrap().lookups.len(), 1);
    r.assert_balanced(QTY);
}

#[tokio::test]
async fn deadline_and_pause_and_cost_never_repeat_the_original_hedge_or_close_the_match() {
    for reason in ["deadline", "budget", "pause", "funding"] {
        let mut r = Run::new(false, [vec![Done(900)], vec![Done(QTY), Lost(70)]]);
        r.tick("30").await;
        match reason {
            "deadline" => r.now = r.entry().started_ms + 10000,
            "pause" => r.s.paused = true,
            "funding" => r.s.funding_synced_ms = 0,
            _ => {}
        }
        r.tick(if reason == "budget" { "28" } else { "30" }).await;
        assert!(r.entry().rollback && r.entry().completion.is_none());
        let req = r.sent(1);
        assert_eq!((req[1].reduce_only, req[1].units), (true, 70));
        Temp::new().restart(&mut r);
        r.tick("30").await;
        r.tick("30").await;
        r.assert_balanced(900);
    }
}

#[tokio::test]
async fn subminimum_gap_is_never_rounded_up_as_a_completion() {
    for missing in 0..2 {
        let mut script = [vec![Done(QTY)], vec![Done(QTY)]];
        script[missing] = vec![Done(900)];
        let mut r = Run::new(false, script);
        r.tick("30").await;
        let t = crate::domain::now_ms();
        let mut b = books(&r.s, "10", t);
        for book in &mut b {
            for level in book.asks.iter_mut().chain(&mut book.bids) {
                level.price += Decimal::from(1300);
            }
        }
        r.drive(b.clone(), t).await;
        assert!(r.entry().rollback && r.entry().completion.is_none());
        let m =
            r.s.pending
                .as_ref()
                .unwrap()
                .minimum_recovery
                .as_ref()
                .unwrap();
        assert_eq!(m.original_units, 70);
        assert_eq!(usize::from(!m.lighter), 1 - missing);
        assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 1));
        assert_eq!(r.s.paired_units(), 0);
        // The temporary order itself must meet the minimum. The matching
        // reduce-only order can close only this order plus the original tail.
        let i = 1 - missing;
        let add = execution::minimum_recovery::plan(&r.s, &b, t).unwrap();
        assert!(!add.reduce_only && add.venue == b_venue(i));
        assert!(r.s.config.quantity(add.units) * add.limit >= Decimal::TEN);
        r.exchanges[i]
            .lock()
            .unwrap()
            .script
            .extend([Done(add.units), Done(add.units + 70)]);
        let mut note = String::new();
        let mut a = None;
        let books = std::sync::RwLock::new(b);
        for _ in 0..3 {
            execution::minimum_recovery::advance(
                &mut r.s, &mut r.db, &r.workers, &books, &mut a, &mut note,
            )
            .await
            .unwrap();
            assert!(note.is_empty(), "{note}");
        }
        let orders = r.sent(i);
        assert_eq!(orders.len(), 3);
        assert!(orders[2].reduce_only && orders[2].units == orders[1].units + 70);
        r.tick("30").await;
        r.assert_balanced(900);
    }
}

#[tokio::test]
async fn rollback_retries_only_a_terminal_remainder_and_never_reopens() {
    for missing in 0..2 {
        let mut script = [vec![], vec![]];
        script[missing] = vec![Done(0), Done(100)];
        script[1 - missing] = vec![Done(QTY), Done(0), Done(600), Done(270)];
        let mut r = Run::new(false, script);
        r.tick("30").await;
        r.tick("30").await;
        assert!(r.entry().completion_terminal);
        r.tick("30").await;
        assert!(r.entry().rollback);
        for _ in 0..3 {
            r.now += 1100;
            r.tick("34").await;
        }
        r.assert_balanced(100);
        let reductions = r
            .sent(1 - missing)
            .into_iter()
            .filter(|r| r.reduce_only)
            .map(|r| r.units)
            .collect::<Vec<_>>();
        assert_eq!(reductions, [870, 870, 270]);
    }
}
#[tokio::test]
async fn unmatched_only_exits_when_accounts_and_orders_are_clear() {
    let mut r = Run::new(false, [vec![Done(0)], vec![Done(QTY), Done(QTY)]]);
    r.tick("30").await;
    r.exchanges[0].lock().unwrap().account.open_orders = 1;
    r.tick("30").await;
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 1));
    r.exchanges[0].lock().unwrap().account.open_orders = 0;
    r.exchanges[0].lock().unwrap().account.position_units = 10;
    r.now += 1100;
    r.tick("30").await;
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 1));
    r.exchanges[0].lock().unwrap().account.position_units = 0;
    r.exchanges[1].lock().unwrap().account.liquidation_price = Some(1500.into());
    r.now += 1100;
    r.tick("30").await;
    r.tick("30").await;
    r.assert_balanced(0);
    assert_eq!(r.s.consecutive_rollbacks, 1);
}

// Deterministic decision fixtures for the cross-platform release trace.
// Isolate the completion calculation after the ledger has observed both legs.
pub(crate) fn trace(mode: Mode) -> Vec<serde_json::Value> {
    let start = 1_800_000_000;
    let mut trace = vec![];
    for reverse in [false, true] {
        for i in 0..2 {
            let mut s = Run::reserve(reverse, start);
            s.config.mode = mode;
            let b = quotes(&s, "30", start);
            let mut op = s.pending.take().unwrap();
            op.parallel_entry = Some(ParallelEntry {
                completion_cutoff_ms: Some(start + 10_000),
                timing: None,
                started_ms: start,
                observed_ms: start,
                completion: None,
                completion_terminal: false,
                rollback: false,
                reason: String::new(),
                rejected_minimum: None,
            });
            op.first_terminal = true;
            op.hedge_terminal = true;
            for (j, v) in [Venue::Lighter, Venue::Entropy].into_iter().enumerate() {
                let units = if j == i { 900 } else { QTY };
                let price = b[j].mid().unwrap();
                let f = Fill {
                    id: format!("fixture-{j}"),
                    order_id: format!("{}-v2-{}", op.id, if j == 0 { "hedge" } else { "first" }),
                    venue: v,
                    side: s.direction.open_side(v),
                    units,
                    price,
                    fee: Decimal::ZERO,
                    time_ms: start,
                };
                s.record_fill(&f, None).unwrap();
                if j == 0 {
                    op.hedge_value = price * Decimal::from(units);
                    op.hedge_filled = units;
                } else {
                    op.first_value = price * Decimal::from(units);
                    op.first_filled = units;
                }
            }
            s.pending = Some(op);
            for (elapsed, drift, eligible) in [
                (1, 0, true),
                (7920, 1, true),
                (10000, 0, false),
                (50, 2, false),
            ] {
                let t = start + elapsed;
                let mut books = quotes(&s, "30", t);
                let delta = Decimal::from(drift * s.direction.open_side(b_venue(i)).sign());
                books[i].asks[0].price += delta;
                books[i].bids[0].price += delta;
                let request =
                    execution::parallel_entry::completion(&s, &books, &accounts(&s, t), t).ok();
                assert_eq!(request.is_some(), eligible);
                trace.push(serde_json::json!({"parallel_entry":request,"ms":elapsed,"move":drift,"reverse":reverse,"missing":i}));
            }
        }
    }
    trace
}

#[tokio::test]
async fn concession_never_crosses_five_or_a_reconciled_limit_after_restart() {
    let mut r = Run::new(false, [vec![Done(0)], vec![Done(QTY)]]);
    r.tick("30").await;
    let now = crate::domain::now_ms();
    let p = r.s.pending.as_mut().unwrap();
    p.min_entry_spread = Some(Decimal::new(55, 1));
    let avg = p.first_value / Decimal::from(p.first_filled);
    let mut b = quotes(&r.s, "5", now);
    let a = accounts(&r.s, now);
    let request = |b: &[Book; 2]| execution::parallel_entry::completion(&r.s, b, &a, now);
    b[0].bids[0].price = avg + Decimal::from(5) - Decimal::new(1, 2);
    assert!(request(&b).is_err());
    b[0].bids[0].price += Decimal::new(1, 2);
    b[0].asks[0].price = b[0].bids[0].price;
    let mut complete = request(&b).unwrap();
    assert_eq!(complete.limit, avg + Decimal::from(5));
    complete.limit -= Decimal::new(1, 2);
    r.s.pending
        .as_mut()
        .unwrap()
        .parallel_entry
        .as_mut()
        .unwrap()
        .completion = Some(complete);
    assert!(execution::parallel_entry::verify(&r.s, r.s.pending.as_ref().unwrap()).is_err());
}

#[tokio::test]
async fn separate_three_second_completion_window_is_capped_at_ten_and_legacy_expiry_is_unchanged() {
    use execution::parallel_entry::{completion, valid_completion_time, verify};
    for reverse in [false, true] {
        for missing in 0..2 {
            let mut script = [vec![Done(QTY)], vec![Done(QTY)]];
            script[missing] = vec![Done(900)];
            let mut r = Run::new(reverse, script);
            r.tick("30").await;
            let start = r.entry().started_ms;
            assert_eq!(r.entry().completion_cutoff_ms, Some(start + 10000));
            for elapsed in [4500, 5000, 6000, 7000, 7920, 9999, 10_000, 10300] {
                let now = start + elapsed;
                let a = accounts(&r.s, now);
                let b = quotes(&r.s, "30", now);
                let got = completion(&r.s, &b, &a, now);
                if elapsed >= 10000 {
                    assert_eq!(got.unwrap_err().to_string(), "补差时间已过");
                    continue;
                }
                let mut order = got.unwrap();
                assert_eq!(order.created_ms, now);
                assert_eq!(order.expires_ms - now, 3000.min(10000 - elapsed));
                assert_eq!(order.units, 70);
                assert!(valid_completion_time(r.entry(), &order));
                order.expires_ms += 1;
                assert!(!valid_completion_time(r.entry(), &order));
                let mut modified = r.s.pending.clone().unwrap();
                modified.parallel_entry.as_mut().unwrap().completion = Some(order);
                assert!(verify(&r.s, &modified).is_err());
            }
            let mut legacy = serde_json::to_value(r.s.pending.take().unwrap()).unwrap();
            let pe = legacy["parallel_entry"].as_object_mut().unwrap();
            pe.remove("timing");
            pe.remove("completion_cutoff_ms");
            r.s.pending = Some(serde_json::from_value(legacy).unwrap());
            let at = start + 5000;
            assert!(completion(&r.s, &quotes(&r.s, "30", at), &accounts(&r.s, at), at).is_err());
            let at = start + 4900;
            let old = completion(&r.s, &quotes(&r.s, "30", at), &accounts(&r.s, at), at).unwrap();
            assert_eq!(old.expires_ms, start + 5000);
            assert!(valid_completion_time(
                r.entry(),
                &OrderRequest {
                    created_ms: start,
                    ..old
                }
            ));
        }
    }
}

#[tokio::test]
async fn slow_originals_can_complete_once_and_keep_timings_after_a_lost_receipt_and_restart() {
    let mut r = Run::new(false, [vec![Done(QTY)], vec![Lost(420), Lost(550)]]);
    r.tick("30").await;
    // Simulate an earlier dispatch without using a timer or live exchange.
    let op = r.s.pending.as_mut().unwrap();
    let shift = 7200;
    op.created_ms -= shift;
    for orig in [op.first.as_mut().unwrap(), op.hedge.as_mut().unwrap()] {
        orig.created_ms -= shift;
        orig.expires_ms -= shift;
        if let Some(s) = orig.signed_expires_ms.as_mut() {
            *s -= shift;
        }
    }
    let pe = op.parallel_entry.as_mut().unwrap();
    pe.started_ms -= shift;
    *pe.completion_cutoff_ms.as_mut().unwrap() -= shift;
    pe.timing.as_mut().unwrap().started_ms -= shift;
    let start = pe.started_ms;
    r.tick("30").await;
    assert!(r.entry().completion.is_none());
    r.tick("30").await;
    let completion = r.entry().completion.as_ref().unwrap().clone();
    assert_eq!(completion.units, 550);
    assert_eq!(completion.expires_ms, start + 10_000);
    assert!(completion.created_ms >= start + shift);
    assert!(!r.entry().completion_terminal);
    assert_eq!(r.sent(1).len(), 2);
    let t = r.entry().timing.as_ref().unwrap();
    assert!(t.originals_confirmed_ms.unwrap() >= shift);
    assert!(t.accounts_verified_ms >= t.originals_confirmed_ms);
    assert_eq!(
        t.completion_window_ms,
        Some(completion.expires_ms - completion.created_ms)
    );
    assert!(t.completion_submit_ms.is_some());
    let temp = Temp::new();
    temp.restart(&mut r);
    r.now = start + 11_000;
    r.tick("30").await;
    r.tick("30").await;
    r.assert_balanced(QTY);
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 2));
    assert_eq!(
        r.exchanges[1].lock().unwrap().lookups.last(),
        Some(&completion.id)
    );
    r.db = Store::offline_replay(&r.s.config).unwrap().0;
    let db = rusqlite::Connection::open(temp.0.join("state.sqlite")).unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM events WHERE kind='parallel_entry_reconciled'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(event["pending"].is_null());
    let t = &event["entry_timing"];
    assert!(t["total_ms"].as_u64().unwrap() >= 11000);
    assert!(t["rollback_submit_ms"].is_null());
    assert_eq!(t["entropy"]["lookup_count"], 2);
    assert_eq!(t["lighter"]["lookup_count"], 0);
    for k in [
        "orders_ms",
        "fills_ms",
        "send_ms",
        "preflight_ms",
        "accounts_ms",
        "submit_ms",
        "lookup_ms",
    ] {
        assert!(t["entropy"][k].is_u64(), "{k} {t}");
    }
    assert!(t["lighter"]["lookup_ms"].is_null());
}

#[tokio::test]
async fn expired_unknown_is_only_looked_up_and_rollback_does_not_reopen_completion() {
    let mut r = Run::new(false, [vec![Lost(QTY), Lost(70)], vec![Done(900)]]);
    r.tick("30").await;
    r.now = r.entry().started_ms + 12000;
    r.tick("30").await;
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (1, 1));
    r.tick("30").await;
    assert!(r.entry().rollback && r.entry().completion.is_none());
    assert_eq!(
        r.entry().timing.as_ref().unwrap().completion_window_ms,
        Some(0)
    );
    assert!(r.sent(0)[1].reduce_only);
    Temp::new().restart(&mut r);
    r.tick("30").await;
    r.tick("30").await;
    r.assert_balanced(900);
    assert_eq!((r.sent(0).len(), r.sent(1).len()), (2, 1));
}
