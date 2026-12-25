use super::read;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::path::PathBuf;

// Synthetic store::commit_inner events and Snapshot receipts. No account or venue access.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Ledger {
    db: Connection, // closed before TempDir is dropped, including on Windows
    dir: TempDir,
    state: Value,
    seq: i64,
}

fn request(op: &Value, suffix: &str, venue: &str, units: i64, reduce: bool) -> Value {
    let buy = (venue == "entropy") != reduce;
    json!({
        "id":format!("{}-v2-{suffix}",op["id"].as_str().unwrap()),
        "venue":venue, "side":if buy {"buy"} else {"sell"}, "reduce_only":reduce,
        "units":units, "limit":if buy {"1600"} else {"1400"}, "created_ms":op["created_ms"]
    })
}

impl Ledger {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("entry-stats-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let dir = TempDir(path);
        let db = Connection::open(dir.0.join("inventory.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE state(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL,
                                 kind TEXT NOT NULL, body TEXT NOT NULL);",
        )
        .unwrap();
        let state = json!({"config":{"market":"openai"}, "instance_id":"fixture", "sequence":0,
            "fills":{}, "fill_opening":{}, "pending":null, "direction":"lighter_short"});
        Self {
            db,
            dir,
            state,
            seq: 0,
        }
    }

    fn clock(&self) -> i64 {
        1_700_000_000_000 + 60_000 * self.seq
    }

    fn event(&mut self, kind: &str, pending: &Value) {
        self.state["sequence"] = json!(self.seq);
        self.state["pending"] = pending.clone();
        let body = json!({"sequence":self.seq,"pending":pending,"status":"running","reason":""});
        self.db
            .execute(
                "INSERT INTO events(at_ms,kind,body) VALUES(?1,?2,?3)",
                params![self.clock(), kind, body.to_string()],
            )
            .unwrap();
    }

    fn start(&mut self, parallel: bool) -> Value {
        self.seq += 1;
        let mut op = json!({
            "id":format!("openai-fixture-{}",self.seq), "action":"open", "first_venue":"entropy",
            "requested_units":1000, "created_ms":self.clock(), "first":null, "hedge":null,
            "first_filled":0, "hedge_filled":0, "repair_filled":0, "unwind_hedge_filled":0,
            "first_terminal":false, "hedge_terminal":false, "repair_attempt":0
        });
        self.event("operation_reserved", &op);
        op["first"] = request(&op, "first", "entropy", 1000, false);
        if parallel {
            op["hedge"] = request(&op, "hedge", "lighter", 1000, false);
            op["parallel_entry"] = json!({"started_ms":self.clock(),"observed_ms":self.clock(),
                "completion":null,"completion_terminal":false,"rollback":false});
            self.event("parallel_entry_started", &op);
        } else {
            self.event("attempt_started", &op);
        }
        op
    }

    fn fill(&mut self, req: &Value, units: i64, ms: i64, price: &str, fee: &str) {
        let id = format!("fixture-{}", self.state["fills"].as_object().unwrap().len());
        let venue = if req["venue"] == "entropy" {
            "Entropy"
        } else {
            "Lighter"
        };
        let key = format!("{venue}:{id}");
        self.state["fill_opening"][&key] = json!(req["reduce_only"] == false);
        self.state["fills"][&key] = json!({"id":id,"order_id":req["id"],"venue":req["venue"],
            "side":req["side"],"units":units,"time_ms":self.clock()+ms,"price":price,"fee":fee});
    }

    fn observe(&mut self, op: &mut Value, first: i64, hedge: i64) {
        op["first_filled"] = json!(first);
        op["hedge_filled"] = json!(hedge);
        op["first_terminal"] = json!(true);
        op["hedge_terminal"] = json!(!op["hedge"].is_null());
        self.event(
            if op["parallel_entry"].is_null() {
                "order_observed"
            } else {
                "parallel_entry_observed"
            },
            op,
        );
    }

    fn serial(&mut self, hedge: i64) -> Value {
        let mut op = self.start(false);
        self.fill(&op["first"], 1000, 100, "1500", "0.01");
        self.observe(&mut op, 1000, 0);
        op["hedge"] = request(&op, "hedge", "lighter", 1000, false);
        self.event("attempt_started", &op);
        if hedge > 0 {
            self.fill(&op["hedge"], hedge, 300, "1530", "0");
        }
        self.observe(&mut op, 1000, hedge);
        op
    }

    fn report(&self) -> Value {
        self.db
            .execute(
                "INSERT OR REPLACE INTO state VALUES(1,?1)",
                [self.state.to_string()],
            )
            .unwrap();
        let result = read(&self.dir.0.join("inventory.sqlite")).unwrap();
        assert_eq!(result["available"], true, "{result}");
        assert!(
            !result.to_string().contains("fixture"),
            "private identifiers leaked"
        );
        result
    }
}

fn number(value: &Value, expected: f64) {
    let actual = value.as_str().unwrap().parse::<f64>().unwrap();
    assert!((actual - expected).abs() < 0.000001, "{actual} != {expected}");
}

#[test]
fn serial_history_includes_old_pairs_and_unsent_retries_do_not_count_as_filled() {
    let mut log = Ledger::new();
    log.serial(1000);
    log.event("operation_matched", &Value::Null);
    // Push the successful trade past both existing diagnostic tail limits.
    log.db
        .execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<65537)
         INSERT INTO events(at_ms,kind,body) SELECT 1700000090000,'command','{}' FROM n;",
        )
        .unwrap();
    let mut op = log.serial(0);
    for attempt in 1..=4 {
        op["entry_hedge_retry"] = json!({"attempt":attempt,"abandoned":attempt==4});
        log.event("entry_hedge_retry_not_sent", &op);
    }
    op["repair"] = request(&op, "repair", "entropy", 1000, true);
    log.event("attempt_started", &op);
    log.fill(&op["repair"], 1000, 23_100, "1497", "0.02");
    op["repair_filled"] = json!(1000);
    op["repair_terminal"] = json!(true);
    log.event("order_observed", &op);
    log.event("operation_matched", &Value::Null);
    let report = log.report();
    let b = &report["sequential"];
    assert_eq!(b["started"], 2);
    assert_eq!(b["samples"], 2);
    assert_eq!(b["first_pair_count"], 1);
    assert_eq!(b["needs_completion_count"], 1);
    assert_eq!(b["completion_filled_count"], 0);
    assert_eq!(b["rollback_count"], 1);
    number(&b["first_pair_pct"], 50.);
    number(&b["needs_completion_pct"], 50.);
    number(&b["mean_unhedged_ms"], 11_600.);
    number(&b["rollback_net_loss_u"], 0.33);
    number(&b["rollback_loss_per_100_u"], 16.5);
    assert_eq!(report["parallel"]["started"], 0);
    assert_eq!(report["unclassified"], 0);
}

#[test]
fn both_modes_keep_completion_separate_from_the_initial_orders() {
    let mut log = Ledger::new();
    let mut op = log.serial(900);
    op["entry_hedge_retry"] = json!({"attempt":1,"abandoned":false});
    op["hedge"] = request(&op, "hedge-retry-1", "lighter", 100, false);
    op["hedge_terminal"] = json!(false);
    log.event("attempt_started", &op);
    log.fill(&op["hedge"], 100, 3500, "1529", "0");
    log.observe(&mut op, 1000, 1000);
    log.event("operation_matched", &Value::Null);

    // Two imbalanced intervals, 100..300 and 700..1000. The flat gap is excluded.
    let mut op = log.start(true);
    log.fill(&op["first"], 400, 100, "1500", "0");
    log.fill(&op["first"], 500, 700, "1500", "0");
    log.fill(&op["hedge"], 400, 300, "1530", "0");
    log.fill(&op["hedge"], 500, 1000, "1530", "0");
    log.observe(&mut op, 900, 900);
    log.event("parallel_entry_reconciled", &Value::Null);

    let mut op = log.start(true);
    log.fill(&op["hedge"], 1000, 100, "1530", "0");
    log.observe(&mut op, 0, 1000);
    op["parallel_entry"]["completion"] = request(&op, "entry-complete", "entropy", 1000, false);
    log.event("parallel_entry_completion", &op);
    log.fill(&op["parallel_entry"]["completion"], 1000, 400, "1501", "0.01");
    op["parallel_entry"]["completion_terminal"] = json!(true);
    log.observe(&mut op, 1000, 1000);
    log.event("parallel_entry_reconciled", &Value::Null);
    let report = log.report();
    for mode in ["sequential", "parallel"] {
        let b = &report[mode];
        assert_eq!(b["needs_completion_count"], 1);
        assert_eq!(b["completion_filled_count"], 1);
        assert_eq!(b["rollback_count"], 0);
    }
    let b = &report["parallel"];
    assert_eq!(b["samples"], 2);
    assert_eq!(b["first_pair_count"], 1);
    assert_eq!(b["partial_pair_count"], 1);
    number(&b["mean_unhedged_ms"], 400.);
    number(&report["sequential"]["mean_unhedged_ms"], 3400.);
    number(&report["sequential"]["first_pair_pct"], 0.);
}

#[test]
fn temporary_minimum_top_up_is_rollback_turnover_not_a_hedge_or_a_new_entry() {
    let mut log = Ledger::new();
    let mut op = log.start(true);
    log.fill(&op["first"], 1000, 100, "1500", "0.01");
    log.fill(&op["hedge"], 980, 100, "1530", "0");
    log.observe(&mut op, 1000, 980);
    op["parallel_entry"]["rollback"] = json!(true);
    op["minimum_recovery"] = json!({"original_units":20,"added_units":0,"exited_units":0});
    log.event("parallel_entry_minimum", &op);
    let add = request(&op, "entry-e-v2-min-add-1", "entropy", 70, false);
    op["minimum_recovery"]["current"] = add.clone();
    log.event("minimum_attempt_started", &op);
    log.fill(&add, 70, 200, "1499", "0.0007");
    op["minimum_recovery"]["added_units"] = json!(70);
    op["minimum_recovery"]["current"] = Value::Null;
    log.event("minimum_order_observed", &op);
    let exit = request(&op, "entry-e-v2-min-exit-1", "entropy", 90, true);
    op["minimum_recovery"]["current"] = exit.clone();
    log.event("minimum_attempt_started", &op);
    log.fill(&exit, 90, 400, "1498", "0.0009");
    op["minimum_recovery"]["exited_units"] = json!(90);
    op["minimum_recovery"]["current"] = Value::Null;
    log.event("minimum_order_observed", &op);
    op["minimum_recovery"] = Value::Null;
    op["repair_filled"] = json!(20);
    log.event("minimum_entry_rollback_reconciled", &op);
    log.event("parallel_entry_reconciled", &Value::Null);
    let report = log.report();
    let b = &report["parallel"];
    assert_eq!(b["started"], 1);
    assert_eq!(b["needs_completion_count"], 1);
    assert_eq!(b["completion_filled_count"], 0);
    assert_eq!(b["rollback_count"], 1);
    number(&b["mean_unhedged_ms"], 300.);
    // 0.002 * 2 + 0.007 * 1 + 0.0002 allocated entry fees + 0.0016 bridge fees.
    number(&b["rollback_net_loss_u"], 0.0128);
    number(&b["rollback_loss_per_100_u"], 1.28);
}

#[test]
fn empty_unfinished_and_missing_receipts_stay_out_of_the_rates() {
    let mut log = Ledger::new();
    log.seq += 1;
    let close = json!({"id":"openai-fixture-1","action":"close","requested_units":1000,
                        "first_filled":0,"hedge_filled":0,"repair_filled":0,"unwind_hedge_filled":0,
                        "first":{"id":"openai-fixture-1-v2-first","venue":"lighter","side":"buy","reduce_only":true}});
    log.event("attempt_started", &close);
    log.event("operation_matched", &Value::Null);
    log.seq += 1;
    log.event(
        "operation_reserved",
        &json!({"id":"openai-fixture-2","action":"open","first":null}),
    );
    log.event("unsent_entry_cancelled", &Value::Null);
    let orphan =
        json!({"id":"openai-fixture-missing-v2-first","venue":"entropy","side":"buy","reduce_only":false});
    log.fill(&orphan, 1000, 100, "1500", "0.01");
    let mut op = log.start(false);
    log.observe(&mut op, 0, 0);
    log.event("operation_empty", &Value::Null);

    let mut op = log.start(false);
    log.fill(&op["first"], 1000, 100, "1500", "0.01");
    log.observe(&mut op, 1000, 0);
    op["hedge"] = request(&op, "hedge", "lighter", 1000, false);
    log.event("attempt_started", &op);
    log.observe(&mut op, 1000, 1000); // receipt for the second leg is missing
    log.event("operation_matched", &Value::Null);
    let mut op = log.start(true);
    log.fill(&op["first"], 1000, 100, "1500", "0.01");
    log.observe(&mut op, 1000, 0);
    let report = log.report();
    assert_eq!(report["unclassified"], 1);
    let b = &report["sequential"];
    assert_eq!(b["started"], 2);
    assert_eq!(b["unfilled"], 1);
    assert_eq!(b["incomplete"], 1);
    assert_eq!(report["parallel"]["pending"], 1);
    for mode in ["sequential", "parallel"] {
        let b = &report[mode];
        assert_eq!(b["samples"], 0);
        assert_eq!(b["first_pair_pct"], Value::Null);
        assert_eq!(b["mean_unhedged_ms"], Value::Null);
        assert_eq!(b["rollback_loss_per_100_u"], Value::Null);
    }
}

#[test]
fn profitable_lighter_unwind_is_a_signed_credit_even_with_same_time_receipts() {
    let mut log = Ledger::new();
    let mut op = log.start(true);
    log.fill(&op["hedge"], 600, 100, "1531", "0");
    log.fill(&op["hedge"], 400, 100, "1530", "0");
    log.observe(&mut op, 0, 1000);
    op["parallel_entry"]["rollback"] = json!(true);
    op["repair_attempt"] = json!(1);
    op["unwind_hedge"] = request(&op, "unwind-hedge-1", "lighter", 1000, true);
    log.event("parallel_entry_rollback", &op);
    log.fill(&op["unwind_hedge"], 1000, 200, "1529", "0.01");
    op["unwind_hedge_filled"] = json!(1000);
    op["unwind_hedge_terminal"] = json!(true);
    log.event("parallel_entry_observed", &op);
    log.event("parallel_entry_reconciled", &Value::Null);
    let report = log.report();
    let b = &report["parallel"];
    assert_eq!(b["samples"], 1);
    assert_eq!(b["rollback_count"], 1);
    number(&b["mean_unhedged_ms"], 100.);
    number(&b["rollback_net_loss_u"], -0.15);
    number(&b["rollback_loss_per_100_u"], -15.);
}

#[test]
fn legacy_lighter_first_and_repeated_observations_count_once_in_the_copied_ledger() {
    let mut log = Ledger::new();
    log.seq = 1;
    let mut op = json!({
        "id":"openai-fixture-1","action":"open", "requested_units":1000,
        "first_filled":0, "hedge_filled":0, "repair_filled":0
    });
    // Older reservations did not include first_venue or the new parallel_entry object.
    op["first"] = request(&op, "first", "lighter", 1000, false);
    log.event("attempt_started", &op);
    log.fill(&op["first"], 600, 120, "1525", "0");
    log.fill(&op["first"], 400, 150, "1526", "0");
    log.observe(&mut op, 1000, 0);
    op["hedge"] = request(&op, "hedge", "entropy", 1000, false);
    log.event("attempt_started", &op);
    log.fill(&op["hedge"], 1000, 420, "1500", "0.012");
    log.observe(&mut op, 1000, 1000);
    log.event("timed_out_request_rechecked", &op);
    log.event("operation_matched", &Value::Null);

    let mut op = log.start(true);
    log.fill(&op["first"], 1000, 125, "1500", "0.012");
    log.fill(&op["hedge"], 1000, 125, "1526", "0");
    log.observe(&mut op, 1000, 1000);
    log.event("parallel_entry_reconciled", &Value::Null);

    let result = log.report();
    for mode in ["sequential", "parallel"] {
        assert_eq!(result[mode]["samples"], 1);
        assert_eq!(result[mode]["first_pair_pct"], "100.00");
        assert_eq!(result[mode]["rollback_loss_per_100_u"], "0.00000000");
    }
    assert_eq!(result["sequential"]["mean_unhedged_ms"], "300.00");
    assert_eq!(result["parallel"]["mean_unhedged_ms"], "0.00");
}

#[test]
fn readonly_diagnostics_ignore_uncommitted_writes_and_do_not_create_a_ledger() {
    let mut log = Ledger::new();
    log.db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    log.serial(1000);
    log.event("operation_matched", &Value::Null);
    let expected = log.report();
    let missing = log.dir.0.join("missing.sqlite");
    assert!(read(&missing).is_err());
    assert!(!missing.exists());
    let path = log.dir.0.join("inventory.sqlite");
    let writer = log.db.transaction().unwrap();
    writer
        .execute("UPDATE state SET body='{}' WHERE id=1", [])
        .unwrap();
    assert_eq!(read(&path).unwrap(), expected);
    writer.rollback().unwrap();
    assert_eq!(read(&path).unwrap(), expected);
}
