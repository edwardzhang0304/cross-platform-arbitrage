//! Synthetic simultaneous entries. The venue steps differ, so both sides
//! can have a tiny remainder even after all original requests are terminal.
use super::*;

const T: u64 = 1_767_196_800_000;

fn books(now: u64) -> [Book; 2] {
    [1070, 1050].map(|price| Book {
        bids: vec![Level {
            price: price.into(),
            units: 30_000,
        }],
        asks: vec![Level {
            price: (price + 1).into(),
            units: 30_000,
        }],
        received_ms: now,
        connected: true,
    })
}

fn accounts(s: &Snapshot, now: u64) -> [AccountEvidence; 2] {
    [L, E].map(|v| AccountEvidence {
        venue: v,
        account: if v == E {
            s.config.entropy_account.clone()
        } else {
            s.config.lighter_account.clone()
        },
        observed_ms: now,
        position_units: s.positions[v.index()].units,
        free_margin: 350.into(),
        equity: 1000.into(),
        leverage: 3,
        isolated: true,
        authenticated: true,
        open_orders: 0,
        liquidation_price: None,
        entry_margin: None,
    })
}

fn reply(r: &OrderRequest, units: i64, terminal: bool) -> OrderResult {
    OrderResult {
        terminal,
        rejection: None,
        exchange_created_ms: None,
        reason: "synthetic".into(),
        fills: if units == 0 {
            vec![]
        } else {
            vec![Fill {
                id: format!("fill-{}", r.id),
                order_id: r.id.clone(),
                venue: r.venue,
                side: r.side,
                units,
                price: r.limit,
                fee: Decimal::new(1, 4),
                time_ms: r.created_ms,
            }]
        },
    }
}

fn fixture(lighter: i64, entropy: i64, held: bool) -> (Store, Snapshot) {
    let (db, mut s) = Store::offline_replay(&InventoryConfig::default()).unwrap();
    s.direction = Direction::LighterShort;
    s.status = Status::Recovering;
    s.paused = false;
    s.stop_requested = false;
    s.funding_synced_ms = T;
    if held {
        for v in [L, E] {
            s.record_fill(
                &Fill {
                    id: format!("old-{v:?}"),
                    order_id: "old-v2-fill".into(),
                    venue: v,
                    side: s.direction.open_side(v),
                    units: 100,
                    price: Decimal::from(if v == L { 1070 } else { 1050 }),
                    fee: Decimal::ZERO,
                    time_ms: T - 20_000,
                },
                None,
            )
            .unwrap();
        }
        s.lots.push(Lot {
            id: "old".into(),
            level: 0,
            units: 100,
            opened_ms: T - 20_000,
            entry_spread: 20.into(),
            entry_net_spread: Some(20.into()),
        });
        s.anchor = Some(20.into());
        s.opened_groups = 1;
    }
    let make = |name: &str, venue: Venue| OrderRequest {
        id: format!("dust-v2-{name}"),
        venue,
        side: s.direction.open_side(venue),
        units: 120,
        limit: Decimal::from(if venue == L { 1070 } else { 1050 }),
        arrival_mid: None,
        reduce_only: false,
        created_ms: T - 9000,
        expires_ms: T - 4000,
        signed_expires_ms: (venue == L).then_some(T + 590_000),
    };
    let first = make("first", E);
    let hedge = make("hedge", L);
    for (r, n) in [(&first, entropy), (&hedge, lighter)] {
        for f in reply(r, n, true).fills {
            s.record_fill(&f, None).unwrap();
        }
    }
    let mut p: Operation = serde_json::from_value(serde_json::json!({
        "id":"dust", "action":"open", "level":s.lots.len(), "requested_units":120,
        "created_ms":T-9500, "first":first, "hedge":hedge, "repair":null,
        "first_terminal":true, "hedge_terminal":true, "repair_terminal":false,
        "first_filled":entropy, "hedge_filled":lighter, "repair_filled":0,
        "first_value":(entropy*1050).to_string(), "hedge_value":(lighter*1070).to_string(),
        "failed":lighter.min(entropy)<s.config.common_step(),
        "first_venue":"entropy", "min_entry_spread":"10", "entry_slippage_bps":1
    }))
    .unwrap();
    p.parallel_entry = Some(ParallelEntry {
        completion_cutoff_ms: None,
        timing: None,
        started_ms: T - 9000,
        observed_ms: T - 1000,
        completion: None,
        completion_terminal: false,
        rollback: true,
        reason: "synthetic".into(),
        rejected_minimum: None,
    });
    s.pending = Some(p);
    (db, s)
}

fn bridge(db: &mut Store, s: &mut Snapshot, v: Venue, quantity: i64, t: u64) {
    assert!(adopt_entry(s, &books(t), t, v, quantity).unwrap());
    let add = reserve(s, db, &accounts(s, t), &books(t), t).unwrap();
    assert!(!add.reduce_only && add.venue == v && add.id == format!("dust-v2-{}min-add-1", entry_leg(v)));
    // After a crash the reserved ID can only be looked up. Repeated reports
    // of the same execution cannot authorize another add or count twice.
    *s = serde_json::from_slice(&serde_json::to_vec(s).unwrap()).unwrap();
    assert!(plan(s, &books(t + 5000), t + 5000).is_err());
    apply_receipt(s, reply(&add, add.units, false), t + 1).unwrap();
    assert!(apply_receipt(&mut s.clone(), reply(&add, 0, true), t + 2).is_err());
    apply_receipt(s, reply(&add, add.units, true), t + 2).unwrap();
    assert_eq!(prospective(s).unwrap().added_units, add.units);
    assert!(reserve(s, db, &accounts(s, t + 1), &books(t + 2), t + 2).is_err());
    let mut altered = s.clone();
    altered.fills.retain(|_, f| f.order_id != add.id);
    assert!(plan(&altered, &books(t + 3), t + 3).is_err());
    accounting::record_funding(
        s,
        Funding {
            id: format!("bridge-{v:?}"),
            venue: v,
            time_ms: t + 3,
            amount: Decimal::new(-1, 2),
        },
    )
    .unwrap();
    let exit = reserve(s, db, &accounts(s, t + 4), &books(t + 4), t + 4).unwrap();
    assert!(exit.reduce_only && exit.venue == v && exit.units == add.units + quantity);
    apply_receipt(s, reply(&exit, exit.units, true), t + 5).unwrap();
    assert_eq!(entry_totals(s).unwrap()[v.index()], 0);
    assert!(s.clone().finish_operation(t + 6).is_err());
    assert!(finish(s, db, &accounts(s, t + 4), t + 6).is_err());
    finish(s, db, &accounts(s, t + 6), t + 6).unwrap();
    assert_eq!(entry_totals(s).unwrap()[v.index()], quantity);
    assert!(adopt_entry(s, &books(t + 7), t + 7, v, quantity).is_err());
}

#[test]
fn two_entry_bridges_are_independent_and_match_actual_cash_and_funding() {
    for sequence in [[L, E], [E, L]] {
        let (mut db, mut s) = fixture(103, 110, false);
        for (i, v) in sequence.into_iter().enumerate() {
            bridge(
                &mut db,
                &mut s,
                v,
                if v == L { 3 } else { 10 },
                T + 100 * i as u64,
            );
        }
        assert_eq!(entry_totals(&s).unwrap(), [3, 10]);
        s.finish_operation(T + 200).unwrap();
        assert_eq!(s.status, Status::Running);
        let cash = |s: &Snapshot| {
            s.fills
                .values()
                .map(|f| -s.config.quantity(f.units * f.side.sign()) * f.price - f.fee)
                .sum::<Decimal>()
        };
        assert_eq!(s.lots.len(), 1);
        assert_eq!((s.lots[0].units, s.lots[0].entry_spread), (100, 20.into()));
        assert_eq!(
            s.lots[0].entry_net_spread,
            Some(cash(&s) / s.config.quantity(100))
        );
        assert_eq!(s.cumulative_fees(), Decimal::new(6, 4));
        let mut cache = accounting::AccountingCache::default();
        let report = cache.report(&s, &books(T + 201), T + 201);
        assert!(report.funding_complete && report.unallocated_funding.is_zero());
        assert_eq!(report.lots[0].settled_funding, Some(Decimal::new(-2, 2)));
        assert_eq!(report.closed_net_profit, Some(Decimal::ZERO));
        for v in [L, E] {
            s.record_fill(
                &Fill {
                    id: format!("close-{v:?}"),
                    order_id: "close-v2-fill".into(),
                    venue: v,
                    side: s.direction.side(v, Action::Close),
                    units: 100,
                    price: 1050.into(),
                    fee: Decimal::new(1, 4),
                    time_ms: T + 300,
                },
                None,
            )
            .unwrap();
        }
        s.closed_lot_allocations.insert(
            "close".into(),
            vec![CloseAllocation {
                lot_id: "dust".into(),
                units: 100,
            }],
        );
        s.lots.clear();
        let report = cache.report(&s, &books(T + 301), T + 301);
        let net = cash(&s) - Decimal::new(2, 2);
        assert_eq!(report.closed_net_profit, Some(net));
        assert_eq!(report.daily_profit.unwrap().total, net);
    }
}

#[test]
fn failed_addition_does_not_consume_old_positions_or_attribute_its_costs_to_them() {
    let (mut db, mut s) = fixture(3, 0, true);
    bridge(&mut db, &mut s, L, 3, T);
    s.finish_operation(T + 200).unwrap();
    assert_eq!(s.lots.len(), 1);
    assert_eq!(
        (s.lots[0].id.as_str(), s.lots[0].units, s.lots[0].entry_net_spread),
        ("old", 100, Some(20.into()))
    );
    assert_eq!(s.positions.each_ref().map(|p| p.units), [-100, 100]);
    let report = accounting::AccountingCache::default().report(&s, &books(T + 201), T + 201);
    assert!(report.funding_complete && report.unallocated_funding < Decimal::ZERO);
    assert_eq!(report.closed_net_profit, Some(Decimal::ZERO));
    assert_eq!(
        report.lots[0].settled_funding.unwrap() + report.unallocated_funding,
        Decimal::new(-1, 2)
    );
}

#[test]
fn entry_minimum_retry_uses_fresh_ids_and_only_the_unfilled_reduction() {
    let (mut db, mut s) = fixture(100, 110, false);
    assert!(adopt_entry(&mut s, &books(T), T, E, 10).unwrap());
    let mut send = |s: &mut Snapshot, t| reserve(s, &mut db, &accounts(s, t), &books(t), t).unwrap();
    let rejected = send(&mut s, T);
    apply_receipt(&mut s, reply(&rejected, 0, true), T).unwrap();
    let t = T + REPAIR_RETRY_DELAY_MS;
    assert!(plan(&s, &books(t - 1), t - 1).is_err());
    let add = send(&mut s, t);
    assert_ne!(add.id, rejected.id);
    assert!(!add.reduce_only);
    apply_receipt(&mut s, reply(&add, add.units, true), t).unwrap();
    let exit = send(&mut s, t + 1);
    assert!(exit.reduce_only && exit.units == add.units + 10);
    apply_receipt(&mut s, reply(&exit, 10, true), t + 1).unwrap();
    let next = t + 1 + REPAIR_RETRY_DELAY_MS;
    let rest = send(&mut s, next);
    assert!(rest.reduce_only && rest.id != exit.id && rest.units == exit.units - 10);
    apply_receipt(&mut s, reply(&rest, rest.units, true), next).unwrap();
    let evidence = accounts(&s, next + 1);
    finish(&mut s, &mut db, &evidence, next + 1).unwrap();
    s.finish_operation(next + 2).unwrap();
    assert_eq!(s.paired_units(), 100);
    assert_eq!(
        s.fills
            .values()
            .filter(|f| f.order_id.contains("-v2-min-add-"))
            .count(),
        1
    );
}

#[test]
fn entry_dust_becoming_directly_tradable_needs_no_topup() {
    let (mut db, mut s) = fixture(20, 110, false);
    assert!(adopt_entry(&mut s, &books(T), T, E, 90).unwrap());
    let mut improved = books(T + 1);
    improved[E.index()].bids[0].price = 1120.into();
    improved[E.index()].asks[0].price = 1121.into();
    let a = accounts(&s, T + 1);
    let exit = reserve(&mut s, &mut db, &a, &improved, T + 1).unwrap();
    assert!(exit.reduce_only && exit.units == 90);
    apply_receipt(&mut s, reply(&exit, 90, true), T + 2).unwrap();
    let a = accounts(&s, T + 3);
    finish(&mut s, &mut db, &a, T + 3).unwrap();
    assert_eq!(entry_totals(&s).unwrap(), [0, 90]);
    s.finish_operation(T + 4).unwrap();
    assert_eq!(s.paired_units(), 20);
}

#[test]
fn entry_minimum_never_increases_exposure_for_unsettled_or_inconsistent_orders() {
    let (_, s) = fixture(103, 110, false);
    for mutate in [
        (|x: &mut Operation| x.first_terminal = false) as fn(&mut Operation),
        |x| x.hedge_terminal = false,
        |x| x.hedge_filled -= 1,
        |x| x.parallel_entry.as_mut().unwrap().rollback = false,
    ] {
        let mut bad = s.clone();
        mutate(bad.pending.as_mut().unwrap());
        assert!(adopt_entry(&mut bad, &books(T), T, L, 3).is_err());
        assert!(!active(&bad));
    }
    assert!(adopt_entry(&mut s.clone(), &books(T), T, L, 4).is_err());
    assert!(!adopt_entry(&mut s.clone(), &books(T - 30_000), T, E, 10).unwrap());
    let (_, mut standalone) = fixture(3, 0, false);
    assert!(!adopt_entry(&mut standalone, &books(T), T, L, 3).unwrap());
}
