use super::{accounting::*, *};
use rust_decimal::Decimal;
use std::str::FromStr;

fn d(x: &str) -> Decimal { Decimal::from_str(x).unwrap() }
fn snapshot() -> Snapshot {
    let mut s = Snapshot::new(InventoryConfig::default()).unwrap();
    s.direction = Direction::LighterShort;
    s.config.execution_slippage_bps = Decimal::ZERO;
    s.config.fee_entropy = Decimal::ZERO;
    s.config.fee_lighter = Decimal::ZERO;
    s
}
fn books(now: u64) -> [Book; 2] {
    [105, 100].map(|p| Book { bids: vec![Level { price: Decimal::from(p), units: 100000 }],
        asks: vec![Level { price: Decimal::from(p), units: 100000 }], received_ms: now, connected: true })
}
fn fill(s: &mut Snapshot, op: &str, venue: Venue, side: Side, n: i64, t: u64, price: &str) {
    let f = Fill { id: format!("{op}-{venue:?}-{t}"), order_id: format!("{op}-v2-fill"), venue, side,
        units: n, price: d(price), fee: Decimal::ZERO, time_ms: t };
    s.record_fill(&f, None).unwrap();
}
fn open(s: &mut Snapshot, id: &str, n: i64, t: u64) {
    fill(s, id, Venue::Lighter, Side::Sell, n, t, "112");
    fill(s, id, Venue::Entropy, Side::Buy, n, t + 1, "100");
    s.lots.push(Lot { id: id.into(), level: s.lots.len(), units: n, opened_ms: t + 2,
        entry_spread: d("12"), entry_net_spread: Some(d("12")) });
}
fn close(s: &mut Snapshot, op: &str, allocations: &[(&str, i64)], t: u64) {
    let total = allocations.iter().map(|(_, n)| n).sum();
    fill(s, op, Venue::Lighter, Side::Buy, total, t, "105");
    fill(s, op, Venue::Entropy, Side::Sell, total, t + 1, "100");
    s.closed_lot_allocations.insert(op.into(), allocations.iter().map(|(id, n)|
        CloseAllocation { lot_id: (*id).into(), units: *n }).collect());
    for (id, n) in allocations {
        s.lots.iter_mut().find(|l| l.id == *id).unwrap().units -= n;
    }
    s.lots.retain(|l| l.units > 0);
}
fn funding(id: &str, venue: Venue, t: u64, amount: &str) -> Funding {
    Funding { id: id.into(), venue, time_ms: t, amount: d(amount) }
}
fn report(s: &Snapshot) -> NetProfitAccounting {
    AccountingCache::default().report(s, &books(10000), 10000)
}

fn assert_daily(r: &NetProfitAccounting, today: u64, values: [&str; 7]) {
    let daily = r.daily_profit.as_ref().expect("verified paired-close history");
    let expected = values.map(d);
    assert_eq!(daily.today, today);
    assert_eq!(daily.values, expected);
    assert_eq!(daily.total, expected.into_iter().sum::<Decimal>());
}

const JAN_1_BEIJING: u64 = 1_767_196_800_000; // 2026-01-01 00:00 UTC+8
const DAY_MS: u64 = 86_400_000;

fn parallel_partial(lighter: i64, entropy: i64) -> Snapshot {
    let t = JAN_1_BEIJING;
    let mut s = snapshot();
    open(&mut s, "held", 1000, t - 10_000);
    record_funding(&mut s, funding("before", Venue::Entropy, t - 5000, "-0.02")).unwrap();
    let mut op: Operation = serde_json::from_value(serde_json::json!({
        "id":"exit", "action":"close", "level":0, "requested_units":1000,
        "close_allocations":[{"lot_id":"held","units":1000}], "created_ms":t-1000,
        "first":null, "hedge":null, "repair":null, "failed":false,
        "first_terminal":true, "hedge_terminal":true, "repair_terminal":false,
        "first_filled":lighter, "hedge_filled":entropy, "repair_filled":0,
        "first_value":(lighter*105).to_string(), "hedge_value":(entropy*100).to_string()
    })).unwrap();
    op.parallel_close = Some(Default::default());
    for (venue, leg, units, price) in [(Venue::Entropy, "hedge", entropy, 100),
        (Venue::Lighter, "first", lighter, 105)] {
        let r = OrderRequest { id: format!("exit-v2-{leg}"), venue,
            side: s.direction.side(venue, Action::Close), units: 1000,
            limit: Decimal::from(price), arrival_mid: None, reduce_only: true,
            created_ms: t-1000, expires_ms: t+3000, signed_expires_ms: None };
        let f = Fill { id: leg.into(), order_id: r.id.clone(), venue, side: r.side, units,
            price: r.limit, fee: d("0.001"), time_ms: t-100 };
        s.record_fill(&f, None).unwrap();
        if venue == Venue::Lighter { op.first = Some(r); } else { op.hedge = Some(r); }
    }
    s.pending = Some(op);
    s
}

#[test]
fn parallel_close_credits_only_matched_units_and_last_fill_day_after_restart() {
    for venue in [Venue::Lighter, Venue::Entropy] {
        let lighter = venue == Venue::Lighter;
        let mut s = if lighter { parallel_partial(300,500) } else { parallel_partial(500,300) };
        verify_parallel_close_receipts(&s, s.pending.as_ref().unwrap()).unwrap();
        assert!(s.finish_operation(JAN_1_BEIJING).is_err());
        assert_eq!(s.paired_units(), 1000);
        assert!(s.closed_lot_allocations.is_empty());
        let suffix = if lighter { "align-close" } else { "repair" };
        for attempt in 1..=2 {
            let f = Fill { id: format!("gap-{attempt}"), venue, side: s.direction.side(venue, Action::Close),
                order_id: format!("exit-v2-{suffix}-{attempt}"), units: 100,
                price: Decimal::from(if lighter { 106 } else { 99 }), fee: d("0.0005"),
                time_ms: if attempt == 1 { JAN_1_BEIJING-1 } else { JAN_1_BEIJING+1 } };
            s.record_fill(&f, None).unwrap();
            let op = s.pending.as_mut().unwrap();
            op.repair_attempt = attempt;
            if lighter {
                op.align_close_filled += 100;
                op.first_filled += 100;
                op.first_value += d("10600");
            } else { op.repair_filled += 100; }
            s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert!(!s.record_fill(&f, None).unwrap());
            verify_parallel_close_receipts(&s, s.pending.as_ref().unwrap()).unwrap();
            if attempt == 1 { assert!(s.finish_operation(JAN_1_BEIJING).is_err()); }
        }
        s.finish_operation(JAN_1_BEIJING+2).unwrap();
        assert!(s.finish_operation(JAN_1_BEIJING+3).is_err());
        assert_eq!(s.paired_units(), 500);
        assert_eq!(s.closed_lot_allocations["exit"][0].units, 500);
        let r = AccountingCache::default().report(&s, &books(JAN_1_BEIJING+4), JAN_1_BEIJING+4);
        // 0.03 * 7 + 0.02 * 6, less 0.003 in fees and half of prior funding.
        assert_eq!(r.closed_net_profit, Some(d("0.317")));
        assert_eq!(r.lots[0].remaining_funding, Some(d("-0.01")));
        assert_eq!(r.daily_profit.unwrap().values[6], d("0.317"));
    }
}

#[test]
fn parallel_close_counts_only_original_deficit_after_entropy_minimum_recovery() {
    let mut s = parallel_partial(500,450);
    for (name, side, units, fee, offset) in [("min-add-1", Side::Buy, 1000, "0.0019", 1),
        ("min-exit-1", Side::Sell, 1050, "0.0021", 2)] {
        s.record_fill(&Fill { id: name.into(), order_id: format!("exit-v2-{name}"),
            venue: Venue::Entropy, side, units, price: d("100"), fee: d(fee),
            time_ms: JAN_1_BEIJING + offset }, None).unwrap();
    }
    let op = s.pending.as_mut().unwrap();
    op.minimum_recovery = Some(MinimumRecovery { original_units: 50, added_units: 1000,
        exited_units: 1050, add_attempts: 1, exit_attempts: 1, ..Default::default() });
    op.repair_filled = 50;
    s.finish_operation(JAN_1_BEIJING+3).unwrap();
    assert_eq!(s.paired_units(), 500);
    let r = AccountingCache::default().report(&s, &books(JAN_1_BEIJING+4), JAN_1_BEIJING+4);
    assert_eq!(r.closed_net_profit, Some(d("0.334")));
    assert_eq!(r.daily_profit.unwrap().values[6], d("0.334"));
    s.group_stops.insert("held".into(), false);
    // 0.334 already closed + 0.05 * 12 still held - 0.01 remaining funding.
    assert_eq!(ProfitFunding::new(&s).stop_cash["held"], d("0.924"));
}

#[test]
fn parallel_close_blocks_missing_or_misassigned_receipts_despite_balanced_positions() {
    for case in 0..5 {
        let mut s = parallel_partial(500,500);
        match case {
            0 => { s.fills.remove("Entropy:hedge").unwrap(); }
            1 => s.fills.get_mut("Lighter:first").unwrap().order_id = "another-v2-first".into(),
            2 => s.pending.as_mut().unwrap().hedge_value += Decimal::ONE,
            3 => s.pending.as_mut().unwrap().hedge_terminal = false,
            _ => s.fills.get_mut("Entropy:hedge").unwrap().order_id = "exit-v2-repair-7".into(),
        }
        assert!(s.finish_operation(JAN_1_BEIJING).is_err());
        assert!(s.pending.is_some() && s.closed_lot_allocations.is_empty());
        assert_eq!(s.paired_units(), 1000);
    }
}

#[test]
fn daily_profit_uses_last_leg_at_beijing_midnight_and_rolls_without_new_fills() {
    let mut s = snapshot();
    let t = JAN_1_BEIJING;
    open(&mut s, "a", 100, t - 6000);
    open(&mut s, "b", 200, t - 5000);
    open(&mut s, "c", 400, t - 4000);
    close(&mut s, "early", &[("a", 100)], t - 2); // both legs on Dec 31
    close(&mut s, "boundary", &[("b", 200)], t - 1); // Entropy completes on Jan 1
    // The other venue can also be the last one to fill.
    fill(&mut s, "reversed", Venue::Entropy, Side::Sell, 400, t + DAY_MS - 1, "100");
    fill(&mut s, "reversed", Venue::Lighter, Side::Buy, 400, t + DAY_MS, "105");
    s.closed_lot_allocations.insert("reversed".into(),
        vec![CloseAllocation { lot_id: "c".into(), units: 400 }]);
    s.lots.clear();
    s.closed_groups = 3;

    let mut cache = AccountingCache::default();
    let missing = [Book::default(), Book::default()];
    let before = cache.report(&s, &missing, t + 6 * DAY_MS - 1);
    assert_daily(&before, 20459, ["0.07", "0.14", "0.28", "0", "0", "0", "0"]);
    let after = cache.report(&s, &missing, t + 6 * DAY_MS);
    assert_daily(&after, 20460, ["0.14", "0.28", "0", "0", "0", "0", "0"]);
    assert_eq!(after.closed_net_profit, Some(d("0.49")));
    let expired = cache.report(&s, &missing, t + 8 * DAY_MS);
    assert_daily(&expired, 20462, ["0"; 7]);
    assert_eq!(expired.closed_net_profit, after.closed_net_profit);
}

#[test]
fn daily_profit_dates_each_lot_in_a_batch_by_its_completed_quantity() {
    let mut s = snapshot();
    let t = JAN_1_BEIJING;
    open(&mut s, "a", 100, t - 5000);
    open(&mut s, "b", 200, t - 4000);
    fill(&mut s, "batch", Venue::Lighter, Side::Buy, 300, t - 2000, "105");
    fill(&mut s, "batch", Venue::Entropy, Side::Sell, 100, t - 1, "100");
    fill(&mut s, "batch", Venue::Entropy, Side::Sell, 200, t, "102");
    s.closed_lot_allocations.insert("batch".into(), vec![
        CloseAllocation { lot_id: "a".into(), units: 100 },
        CloseAllocation { lot_id: "b".into(), units: 200 },
    ]);
    s.lots.clear();
    s.closed_groups = 2;
    let r = AccountingCache::default().report(&s, &books(t), t);
    assert_daily(&r, 20454, ["0", "0", "0", "0", "0", "0.07", "0.18"]);
    assert_eq!(r.closed_net_profit, Some(d("0.25")));
}

#[test]
fn daily_profit_includes_settlement_on_rolled_back_opening_excess_once() {
    let mut s = snapshot();
    let t = JAN_1_BEIJING;
    open(&mut s, "a", 200, t - 5000);
    fill(&mut s, "a", Venue::Entropy, Side::Buy, 200, t - 4000, "100");
    record_funding(&mut s, funding("temporary", Venue::Entropy, t - 3000, "-0.04")).unwrap();
    fill(&mut s, "a", Venue::Entropy, Side::Sell, 200, t - 2000, "100");
    let mut cache = AccountingCache::default();
    assert_daily(&cache.report(&s, &books(t), t), 20454, ["0"; 7]);
    close(&mut s, "first", &[("a", 100)], t - 1000);
    let partial = cache.report(&s, &books(t), t);
    assert_eq!(partial.closed_net_profit, Some(d("0.04")));
    assert_daily(&partial, 20454, ["0", "0", "0", "0", "0", "0.04", "0"]);
    close(&mut s, "second", &[("a", 100)], t + 1000);
    let full = cache.report(&s, &books(t + 2000), t + 2000);
    assert_eq!(full.closed_net_profit, Some(d("0.10")));
    assert_daily(&full, 20454, ["0", "0", "0", "0", "0", "0.04", "0.06"]);
}

#[test]
fn daily_profit_allocates_partial_fees_and_backfills_funding_to_each_close_day() {
    let mut s = snapshot();
    let t = JAN_1_BEIJING;
    open(&mut s, "lot", 400, t - 4000);
    close(&mut s, "first", &[("lot", 100)], t - 2000);
    close(&mut s, "second", &[("lot", 200)], t + 2000);
    for f in s.fills.values_mut() {
        f.fee = match f.order_id.as_str() {
            "lot-v2-fill" if f.venue == Venue::Lighter => d("0.004"),
            "lot-v2-fill" => d("0.008"),
            "first-v2-fill" => d("0.001"),
            "second-v2-fill" => d("0.003"),
            _ => unreachable!(),
        };
        s.positions[f.venue.index()].fees += f.fee;
    }
    let now = t + DAY_MS;
    let mut cache = AccountingCache::default();
    // Gross 0.07 / 0.14, entry fee shares 0.003 / 0.006, exit fees 0.002 / 0.006.
    let before = cache.report(&s, &books(now), now);
    assert_daily(&before, 20455, ["0", "0", "0", "0", "0.065", "0.128", "0"]);
    // First close pays 0.01. Second pays 0.02 plus 2/3 of the later 0.18 charge.
    let late = funding("late", Venue::Entropy, t - 3000, "-0.04");
    record_funding(&mut s, funding("between", Venue::Lighter, t + 1000, "-0.18")).unwrap();
    record_funding(&mut s, funding("held", Venue::Entropy, t + 3000, "0.03")).unwrap();
    record_funding(&mut s, late.clone()).unwrap();
    let expected = ["0", "0", "0", "0", "0.055", "-0.012", "0"];
    let after = cache.report(&s, &books(now), now);
    assert_daily(&after, 20455, expected);
    assert_eq!(after.closed_net_profit, Some(d("0.043")));
    assert_eq!(after.lots[0].remaining_funding, Some(d("-0.04")));
    let mut restored: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    record_funding(&mut restored, late).unwrap();
    assert_daily(&AccountingCache::default().report(&restored, &books(now), now), 20455, expected);
}

fn minimum_fill(s: &mut Snapshot, phase: &str, n: i64, t: u64, price: &str, fee: &str) {
    let side = s.direction.open_side(Venue::Entropy);
    let f = Fill { id: format!("receipt-{t}"), order_id: format!("exit-v2-min-{phase}"),
        venue: Venue::Entropy, side: if phase.starts_with("add-") { side } else { side.opposite() },
        units: n, price: d(price), fee: d(fee), time_ms: t };
    assert!(s.record_fill(&f, None).unwrap());
    assert!(!s.record_fill(&f, None).unwrap());
}

fn minimum_partial_close() -> Snapshot {
    let mut s = snapshot();
    open(&mut s, "chosen", 100, 1000);
    open(&mut s, "held", 130, 2000);
    fill(&mut s, "exit", Venue::Lighter, Side::Buy, 70, 3000, "1405");
    minimum_fill(&mut s, "add-1", 30, 3100, "1401", "0.0004");
    minimum_fill(&mut s, "add-1", 50, 3101, "1401", "0.0006");
    minimum_fill(&mut s, "exit-2", 50, 3200, "1400", "0.001");
    // A later retry reduces only what remains of the combined order.
    minimum_fill(&mut s, "exit-3", 100, 3300, "1399", "0.002");
    s.closed_lot_allocations.insert("exit".into(), vec![
        CloseAllocation { lot_id: "chosen".into(), units: 70 }]);
    s.lots[0].units -= 70;
    s
}

#[test]
fn daily_profit_keeps_the_last_minimum_exit_with_its_close_across_midnight() {
    let mut s = snapshot();
    let t = JAN_1_BEIJING;
    open(&mut s, "a", 70, t - 4000);
    fill(&mut s, "exit", Venue::Lighter, Side::Buy, 70, t - 3000, "1405");
    minimum_fill(&mut s, "add-1", 80, t - 2000, "1401", "0.001");
    minimum_fill(&mut s, "exit-1", 70, t - 1000, "1400", "0.001");
    minimum_fill(&mut s, "exit-2", 80, t, "1399", "0.002");
    s.closed_lot_allocations.insert("exit".into(), vec![CloseAllocation { lot_id: "a".into(), units: 70 }]);
    s.lots.clear();
    s.closed_groups = 1;
    let r = AccountingCache::default().report(&s, &books(t), t);
    assert_eq!(r.closed_net_profit, Some(d("0.029")));
    assert_daily(&r, 20454, ["0", "0", "0", "0", "0", "0", "0.029"]);
    // A takeover records allocations by fill ID, including an excess-only final fill.
    let allocation = s.closed_lot_allocations.remove("exit").unwrap();
    s.closed_lot_allocations.insert("emergency".into(), allocation.clone());
    s.emergency_fill_allocations.extend([
        (format!("Lighter:exit-Lighter-{}", t - 3000), allocation.clone()),
        (format!("Entropy:receipt-{}", t - 2000), vec![]),
        (format!("Entropy:receipt-{}", t - 1000), allocation),
        (format!("Entropy:receipt-{t}"), vec![]),
    ]);
    let emergency = AccountingCache::default().report(&s, &books(t), t);
    assert_daily(&emergency, 20454, ["0", "0", "0", "0", "0", "0", "0.029"]);
}

#[test]
fn minimum_close_replays_exact_cash_fees_and_late_funding_without_charging_held_lots() {
    let mut s = minimum_partial_close();
    let mut cache = AccountingCache::default();
    // 0.007 * (12 - 5) - 0.008 * 1 - 0.010 * 1 - 0.004 fees.
    assert_eq!(cache.report(&s, &books(10000), 10000).closed_net_profit, Some(d("0.027")));
    // Entropy at settlement has 50 chosen, 130 held and 80 temporary units.
    // Lighter has 30 chosen and 130 held. 20 chosen and all 80 temporary
    // Entropy units still have to be sold, so -0.010 belongs to this close.
    let payment = funding("late", Venue::Entropy, 3250, "-0.026");
    record_funding(&mut s, payment.clone()).unwrap();
    record_funding(&mut s, funding("offset", Venue::Lighter, 3250, "0.016")).unwrap();
    let r = cache.report(&s, &books(10000), 10000);
    assert!(r.funding_complete);
    assert_eq!(r.closed_net_profit, Some(d("0.017")));
    assert_daily(&r, 0, ["0", "0", "0", "0", "0", "0", "0.017"]);
    assert_eq!(r.lots.len(), 2);
    assert_eq!(r.lots[0].settled_funding, Some(d("-0.002")));
    assert_eq!(r.lots[1].settled_funding, Some(Decimal::ZERO));
    assert_eq!(r.unallocated_funding, Decimal::ZERO);
    assert!(r.lots.iter().all(|l| l.remaining_funding == Some(Decimal::ZERO)));
    assert_eq!(ProfitFunding::new(&s).slice(&s.lots[0], 30).unwrap(), Decimal::ZERO);
    let held: Decimal = r.lots.iter().map(|l| l.estimated_exit_net.unwrap()).sum();
    assert!((r.closed_net_profit.unwrap() + held - s.total_pnl(&books(10000)).unwrap()).abs()
        < d("0.000000000000000000000001"));
    let mut restored: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    record_funding(&mut restored, payment).unwrap();
    for id in ["chosen","held"] { restored.group_stops.insert(id.into(), false); }
    let net = ProfitFunding::new(&restored).stop_cash;
    assert_eq!(net["chosen"], d("0.053")); // 0.017 closed + 0.003 * 12 remaining.
    assert_eq!(net["held"], d("0.156")); // No bridge cost on the other lot.
    assert_eq!(report(&restored).closed_net_profit, r.closed_net_profit);
    close(&mut restored, "later", &[("held", 130)], 4000);
    assert_eq!(report(&restored).closed_net_profit, Some(d("0.108")));
    assert_daily(&report(&restored), 0, ["0", "0", "0", "0", "0", "0", "0.108"]);
}

#[test]
fn minimum_zero_fill_add_followed_by_legal_exit_charges_only_the_actual_reduction() {
    let mut s = snapshot();
    open(&mut s, "chosen", 100, 1000);
    fill(&mut s, "exit", Venue::Lighter, Side::Buy, 70, 3000, "1435");
    minimum_fill(&mut s, "exit-1", 70, 3300, "1430", "0.002");
    s.closed_lot_allocations.insert("exit".into(), vec![
        CloseAllocation { lot_id: "chosen".into(), units: 70 }]);
    s.lots[0].units -= 70;
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.closed_net_profit, Some(d("0.047")));
    assert_daily(&r, 0, ["0", "0", "0", "0", "0", "0", "0.047"]);
    assert_eq!(r.lots[0].estimated_exit_net, Some(d("0.021")));
}

#[test]
fn minimum_reverse_anth_uses_actual_base_precision_signed_cash_and_rebate() {
    let mut s = snapshot();
    s.config.market = MarketPair::Anth;
    s.direction = Direction::LighterLong;
    for (id, units) in [("chosen", 700), ("held", 1000)] {
        fill(&mut s, id, Venue::Lighter, Side::Buy, units, 1000, "1400");
        fill(&mut s, id, Venue::Entropy, Side::Sell, units, 1001, "1412");
        s.lots.push(Lot { id: id.into(), level: s.lots.len(), units, opened_ms: 1002,
            entry_spread: d("12"), entry_net_spread: Some(d("12")) });
    }
    fill(&mut s, "exit", Venue::Lighter, Side::Sell, 700, 3000, "1397");
    minimum_fill(&mut s, "add-2", 800, 3100, "1401", "-0.0005");
    minimum_fill(&mut s, "exit-1", 1500, 3300, "1402", "0.0015");
    s.closed_lot_allocations.insert("exit".into(), vec![
        CloseAllocation { lot_id: "chosen".into(), units: 700 }]);
    s.lots.remove(0);
    s.closed_groups = 1;
    record_funding(&mut s, funding("rebate", Venue::Entropy, 3200, "0.025")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].remaining_funding, Some(d("0.01")));
    // 0.007 * (12 - 5) - 0.008 - 0.001 net fees + 0.015 settled.
    assert_eq!(r.closed_net_profit, Some(d("0.055")));
    assert_daily(&r, 0, ["0", "0", "0", "0", "0", "0", "0.055"]);
}

#[test]
fn minimum_missing_or_ambiguous_evidence_never_creates_profit_or_funding() {
    for case in 0..5 {
        let mut s = minimum_partial_close();
        match case {
            0 => { s.fills.remove("Entropy:receipt-3100"); }
            1 => { s.fill_opening.remove("Entropy:receipt-3101"); }
            2 => s.fills.get_mut("Entropy:receipt-3300").unwrap().order_id = "exit-v2-repair-4".into(),
            3 => { s.fills.remove("Entropy:receipt-3300"); }
            _ => record_funding(&mut s, funding("boundary", Venue::Entropy, 3100, "-0.1")).unwrap(),
        }
        record_funding(&mut s, funding("charge", Venue::Entropy, 3250, "-0.026")).unwrap();
        let r = report(&s);
        assert!(!r.funding_complete, "case {case}");
        assert_eq!(r.closed_net_profit, None);
        assert!(r.daily_profit.is_none(), "case {case}");
        assert!(r.lots.iter().all(|l| l.remaining_funding.is_none()));
        assert!(ProfitFunding::new(&s).slice(&s.lots[1], 130).is_err());
    }
}

#[test]
fn minimum_emergency_takeover_counts_only_actual_excess_after_original_allocations() {
    let mut s = snapshot();
    open(&mut s, "a", 70, 1000);
    open(&mut s, "b", 130, 2000);
    fill(&mut s, "exit", Venue::Lighter, Side::Buy, 70, 3000, "1405");
    minimum_fill(&mut s, "add-1", 80, 3100, "1401", "0.001");
    minimum_fill(&mut s, "exit-2", 100, 3200, "1400", "0.002");
    fill(&mut s, "rescue", Venue::Lighter, Side::Buy, 130, 3300, "1405");
    fill(&mut s, "rescue", Venue::Entropy, Side::Sell, 180, 3400, "1399");
    let allocation = |id: &str, units| CloseAllocation { lot_id: id.into(), units };
    s.emergency_fill_allocations.extend([
        ("Lighter:exit-Lighter-3000".into(), vec![allocation("a", 70)]),
        ("Entropy:receipt-3100".into(), vec![]),
        ("Entropy:receipt-3200".into(), vec![allocation("a", 70), allocation("b", 30)]),
        ("Lighter:rescue-Lighter-3300".into(), vec![allocation("b", 130)]),
        ("Entropy:rescue-Entropy-3400".into(), vec![allocation("b", 100)]),
    ]);
    s.closed_lot_allocations.insert("rescue".into(), vec![allocation("a", 70), allocation("b", 130)]);
    s.closed_groups = 2;
    s.lots.clear();
    record_funding(&mut s, funding("late", Venue::Entropy, 3250, "-0.018")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.unallocated_funding, Decimal::ZERO);
    assert_eq!(r.closed_net_profit, Some(d("0.093")));
    assert_daily(&r, 0, ["0", "0", "0", "0", "0", "0", "0.093"]);
    assert!((r.closed_net_profit.unwrap() - s.total_pnl(&books(10000)).unwrap()).abs()
        < d("0.000000000000000000000001"));
}

#[test]
fn settlement_uses_historical_size_and_offsets_income_against_expense() {
    let mut s = snapshot();
    open(&mut s, "a", 100, 1000);
    open(&mut s, "b", 200, 2000);
    record_funding(&mut s, funding("early", Venue::Entropy, 1500, "-0.03")).unwrap();
    record_funding(&mut s, funding("later", Venue::Entropy, 2500, "-0.09")).unwrap();
    record_funding(&mut s, funding("income", Venue::Lighter, 2500, "0.012")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].settled_funding, Some(d("-0.056")));
    assert_eq!(r.lots[1].settled_funding, Some(d("-0.052")));
    assert_eq!(r.settled_funding, d("-0.108"));
    let total: Decimal = r.lots.iter().map(|l| l.estimated_exit_net.unwrap()).sum();
    assert_eq!(total, s.total_pnl(&books(10000)).unwrap());
    assert_eq!(r.unallocated_funding, Decimal::ZERO);
}

#[test]
fn late_payment_respects_partial_close_and_does_not_charge_closed_units_again() {
    let mut s = snapshot();
    open(&mut s, "a", 300, 1000);
    close(&mut s, "close-a", &[("a", 100)], 2000);
    record_funding(&mut s, funding("new", Venue::Entropy, 2500, "-0.02")).unwrap();
    record_funding(&mut s, funding("late", Venue::Entropy, 1500, "-0.09")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].settled_funding, Some(d("-0.11")));
    assert_eq!(r.lots[0].remaining_funding, Some(d("-0.08")));
    assert_eq!(r.lots[0].estimated_exit_net, Some(d("0.06")));
    assert_eq!(r.closed_net_profit, Some(d("0.04")));
}

#[test]
fn late_funding_of_a_closed_lot_is_not_assigned_to_its_replacement() {
    let mut s = snapshot();
    open(&mut s, "old", 100, 1000);
    close(&mut s, "close-old", &[("old", 100)], 2000);
    open(&mut s, "new", 100, 3000);
    record_funding(&mut s, funding("late", Venue::Entropy, 1500, "-0.03")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].lot_id, "new");
    assert_eq!(r.lots[0].remaining_funding, Some(Decimal::ZERO));
    assert_eq!(r.settled_funding, d("-0.03"));
    assert_eq!(r.closed_net_profit, Some(d("0.04")));
}

#[test]
fn legacy_backfill_restart_and_duplicates_never_double_book_funding() {
    let mut s = snapshot(); open(&mut s, "a", 100, 1000);
    s.funding_ids.insert("Entropy:old".into());
    s.positions[1].funding = d("-0.03");
    let mut old = serde_json::to_value(&s).unwrap();
    old.as_object_mut().unwrap().remove("funding_records");
    let mut s: Snapshot = serde_json::from_value(old).unwrap();
    let before = s.total_pnl(&books(10000)).unwrap();
    assert!(!report(&s).funding_complete);
    assert!(report(&s).daily_profit.is_none());
    assert_eq!(report(&s).lots[0].estimated_exit_net, None);
    let f = funding("old", Venue::Entropy, 1500, "-0.03");
    record_funding(&mut s, f.clone()).unwrap();
    let mut s: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    record_funding(&mut s, f).unwrap();
    assert!(report(&s).funding_complete);
    assert_eq!(s.total_pnl(&books(10000)).unwrap(), before);
    assert_eq!(s.positions[1].funding, d("-0.03"));
    assert!(record_funding(&mut s, funding("old", Venue::Entropy, 1500, "-0.04")).is_err());
    assert_eq!(s.positions[1].funding, d("-0.03"));
}

#[test]
fn funding_rounding_conserves_cash_and_batch_close_consumes_allocations_in_order() {
    let mut s = snapshot();
    for id in ["a", "b", "c"] { open(&mut s, id, 100, 1000); }
    record_funding(&mut s, funding("split", Venue::Entropy, 1500, "-1")).unwrap();
    let r = report(&s);
    assert_eq!(r.lots.iter().map(|l| l.settled_funding.unwrap()).sum::<Decimal>(), d("-1"));
    close(&mut s, "batch", &[("a", 100), ("b", 50)], 2000);
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].lot_id, "b");
    assert_eq!(r.lots[0].remaining_funding.unwrap(), r.lots[0].settled_funding.unwrap() / d("2"));
    assert_eq!(r.lots[1].remaining_funding, r.lots[1].settled_funding);
    let held: Decimal = r.lots.iter().map(|l| l.estimated_exit_net.unwrap()).sum();
    assert!((r.closed_net_profit.unwrap() + held - s.total_pnl(&books(10000)).unwrap()).abs()
        < d("0.000000000000000000000001"));
}

#[test]
fn failed_open_funding_stays_outside_later_lot_profit_but_inside_total() {
    let mut s = snapshot(); open(&mut s, "a", 100, 1000);
    fill(&mut s, "failed", Venue::Entropy, Side::Buy, 50, 1400, "100");
    fill(&mut s, "failed", Venue::Entropy, Side::Sell, 50, 1700, "100");
    record_funding(&mut s, funding("charge", Venue::Entropy, 1500, "-0.03")).unwrap();
    let r = report(&s);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].remaining_funding, Some(d("-0.02")));
    assert_eq!(r.unallocated_funding, d("-0.01"));
    assert_eq!(r.lots[0].estimated_exit_net.unwrap() + r.unallocated_funding,
        s.total_pnl(&books(10000)).unwrap());
}

#[test]
fn ambiguous_settlement_boundary_and_stale_quotes_never_display_false_profit() {
    let mut s = snapshot(); open(&mut s, "a", 100, 1000);
    record_funding(&mut s, funding("boundary", Venue::Entropy, 1001, "-0.03")).unwrap();
    assert!(!report(&s).funding_complete);
    assert_eq!(report(&s).lots[0].estimated_exit_net, None);
    assert_eq!(report(&s).closed_net_profit, None);
    let mut clean = snapshot(); open(&mut clean, "a", 100, 1000);
    let r = AccountingCache::default().report(&clean, &books(1000), 10000);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].estimated_exit_net, None);
}

#[test]
fn closed_profit_uses_selected_group_actual_cash_and_fees_not_global_position_average() {
    let mut s = snapshot();
    open(&mut s, "closed", 100, 1000);
    // A later group has a different opening price and large entry fees; none belongs to the close.
    for (venue, side, price) in [(Venue::Lighter, Side::Sell, "140"),
        (Venue::Entropy, Side::Buy, "100")] {
        let f = Fill { id: format!("held-{venue:?}"), order_id: "held".into(),
            venue, side, units: 200, price: d(price), fee: d("0.04"), time_ms: 2000 };
        s.record_fill(&f, None).unwrap();
    }
    s.lots.push(Lot { id: "held".into(), level: 1, units: 200, opened_ms: 2001,
        entry_spread: d("40"), entry_net_spread: Some(d("36")) });
    close(&mut s, "close-old", &[("closed", 100)], 3000);
    // Include fees on all four actual fills of the closed group (including a rebate).
    for f in s.fills.values_mut().filter(|f| !f.order_id.starts_with("held")) {
        f.fee = if f.venue == Venue::Lighter { d("-0.001") } else { d("0.003") };
    }
    for venue in [Venue::Lighter, Venue::Entropy] {
        s.positions[venue.index()].fees = s.fills.values().filter(|f| f.venue == venue)
            .map(|f| f.fee).sum();
    }
    record_funding(&mut s, funding("income", Venue::Lighter, 1500, "0.01")).unwrap();
    record_funding(&mut s, funding("expense", Venue::Entropy, 1500, "-0.02")).unwrap();
    record_funding(&mut s, funding("held-only", Venue::Entropy, 3500, "-0.3")).unwrap();
    let mut cache = AccountingCache::default();
    let r = cache.report(&s, &books(10000), 10000);
    // 0.01 * (12 - 5) - 0.004 actual fees + 0.01 - 0.02 funding = 0.056.
    assert_eq!(r.closed_net_profit, Some(d("0.056")));
    assert_daily(&r, 0, ["0", "0", "0", "0", "0", "0", "0.056"]);
    assert_ne!(s.positions.iter().map(|p| p.realized).sum::<Decimal>(), d("0.07"));
    // Closed cash is independent of quotes, including stale/missing books.
    assert_eq!(cache.report(&s, &[Book::default(), Book::default()], 999999).closed_net_profit,
        r.closed_net_profit);
    let restored: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(report(&restored).closed_net_profit, r.closed_net_profit);
}

#[test]
fn closed_profit_is_zero_before_closing_and_unknown_without_legacy_close_evidence() {
    let mut s = snapshot();
    assert_eq!(report(&s).closed_net_profit, Some(Decimal::ZERO));
    open(&mut s, "a", 100, 1000);
    record_funding(&mut s, funding("held", Venue::Entropy, 1500, "-0.03")).unwrap();
    let mut cache = AccountingCache::default();
    let held = cache.report(&s, &books(10000), 10000);
    assert_eq!(held.closed_net_profit, Some(Decimal::ZERO));
    assert_daily(&held, 0, ["0"; 7]);
    s.closed_groups = 1;
    let incomplete = cache.report(&s, &books(10000), 10000);
    assert_eq!(incomplete.closed_net_profit, None);
    assert!(incomplete.daily_profit.is_none());
}

#[test]
fn closed_profit_supports_reverse_direction_losses_and_late_funding() {
    let mut s = snapshot();
    s.direction = Direction::LighterLong;
    fill(&mut s, "a", Venue::Lighter, Side::Buy, 100, 1000, "100");
    fill(&mut s, "a", Venue::Entropy, Side::Sell, 100, 1001, "112");
    s.lots.push(Lot { id: "a".into(), level: 0, units: 100, opened_ms: 1002,
        entry_spread: d("12"), entry_net_spread: Some(d("12")) });
    fill(&mut s, "exit", Venue::Lighter, Side::Sell, 100, 2000, "99");
    fill(&mut s, "exit", Venue::Entropy, Side::Buy, 100, 2001, "115");
    s.closed_lot_allocations.insert("exit".into(), vec![CloseAllocation { lot_id: "a".into(), units: 100 }]);
    s.lots.clear();
    s.closed_groups = 1;
    let mut cache = AccountingCache::default();
    assert_eq!(cache.report(&s, &books(10000), 10000).closed_net_profit, Some(d("-0.04")));
    let charge = funding("late", Venue::Entropy, 1500, "-0.03");
    record_funding(&mut s, charge.clone()).unwrap();
    assert_eq!(cache.report(&s, &books(10000), 10000).closed_net_profit, Some(d("-0.07")));
    record_funding(&mut s, charge).unwrap();
    assert_eq!(cache.report(&s, &books(10000), 10000).closed_net_profit, Some(d("-0.07")));
}

#[test]
fn settled_funding_blocks_accumulation_profit_exit_when_net_is_negative() {
    let mut s = snapshot(); open(&mut s, "a", 1000, 1000);
    s.config.shared_exit_conditions = true;
    s.config.accumulation = Some(AccumulationRules { contraction_ratio: d("0.5"),
        entry_floor: d("5"), interval_ms: 900000, max_time_adds: 5, quota_scope: TimeAddQuotaScope::Round });
    assert!(strategy::group_exit_eligible(&s, &s.lots[0], &books(10000), 1000, 10000).unwrap());
    record_funding(&mut s, funding("cost", Venue::Entropy, 2000, "-0.8")).unwrap();
    assert_eq!(report(&s).lots[0].estimated_exit_net, Some(d("-0.1")));
    assert!(!strategy::group_exit_eligible(&s, &s.lots[0], &books(10000), 1000, 10000).unwrap());
}

#[test]
fn profit_exit_funding_stays_with_its_group_and_remaining_partial_quantity() {
    let mut s=snapshot();open(&mut s,"old",1000,1000);
    funding_setup(&mut s);
    record_funding(&mut s,funding("old-cost",Venue::Entropy,2000,"-0.8")).unwrap();
    open(&mut s,"new",1000,3000);
    assert!(!strategy::group_exit_eligible(&s,&s.lots[0],&books(10000),1000,10000).unwrap());
    assert!(strategy::group_exit_eligible(&s,&s.lots[1],&books(10000),1000,10000).unwrap());
    close(&mut s,"partial",&[("old",500)],5000);
    let f=ProfitFunding::new(&s);
    assert_eq!(f.slice(&s.lots[0],500).unwrap(),d("-0.4"));
    assert_eq!(f.slice(&s.lots[0],250).unwrap(),d("-0.2"));
    assert_eq!(f.slice(&s.lots[1],1000).unwrap(),Decimal::ZERO);
    assert_eq!(s.lots[0].opened_ms,1002);
    assert!(!strategy::group_exit_eligible(&s,&s.lots[0],&books(10000),500,10000).unwrap());
}

fn funding_setup(s:&mut Snapshot) {
    s.config.shared_exit_conditions=true;
    s.config.accumulation=Some(AccumulationRules{contraction_ratio:d("0.5"),entry_floor:d("5"),
        interval_ms:900000,max_time_adds:5,quota_scope:TimeAddQuotaScope::Round});
}

#[test]
fn accounting_cache_refreshes_after_settlement_and_after_partial_close() {
    let mut s = snapshot(); open(&mut s, "a", 200, 1000);
    let mut cache = AccountingCache::default();
    assert_eq!(cache.report(&s, &books(10000), 10000).lots[0].remaining_funding, Some(d("0")));
    record_funding(&mut s, funding("cost", Venue::Entropy, 1500, "-0.02")).unwrap();
    assert_eq!(cache.report(&s, &books(10000), 10000).lots[0].remaining_funding, Some(d("-0.02")));
    close(&mut s, "close", &[("a", 100)], 2000);
    assert_eq!(cache.report(&s, &books(10000), 10000).lots[0].remaining_funding, Some(d("-0.01")));
}

#[test]
fn reverse_direction_includes_actual_open_fees_and_protected_close_costs_once() {
    let mut s = snapshot();
    s.direction = Direction::LighterLong;
    s.config.execution_slippage_bps = d("1");
    s.config.fee_lighter = d("0.0001");
    s.config.fee_entropy = d("0.0004");
    for (venue, side, price, fee) in [(Venue::Lighter, Side::Buy, "100", "0.001"),
        (Venue::Entropy, Side::Sell, "112", "0.002")] {
        let f = Fill { id: format!("reverse-{venue:?}"), order_id: "reverse-v2-fill".into(),
            venue, side, units: 100, price: d(price), fee: d(fee), time_ms: 1000 };
        s.record_fill(&f, None).unwrap();
    }
    s.lots.push(Lot { id: "reverse".into(), level: 0, units: 100, opened_ms: 1001,
        entry_spread: d("12"), entry_net_spread: Some(d("11.7")) });
    record_funding(&mut s, funding("cost", Venue::Lighter, 2000, "-0.003")).unwrap();
    let mut current = books(10000);
    current[1].asks[0].price = d("110");
    let mut cache = AccountingCache::default();
    let r = cache.report(&s, &current, 10000);
    assert!(r.funding_complete);
    assert_eq!(r.lots[0].estimated_exit_net, Some(d("0.0632399665")));
    assert_eq!(r.lots[0].estimated_exit_net, Some(s.total_pnl(&current).unwrap()));
    current[1].asks[0].price = d("111");
    let changed = cache.report(&s, &current, 10000);
    assert!(changed.lots[0].estimated_exit_net < r.lots[0].estimated_exit_net);
    assert_eq!(changed.lots[0].estimated_exit_net, Some(s.total_pnl(&current).unwrap()));
}
