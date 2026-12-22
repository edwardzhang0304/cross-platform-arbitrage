use super::*;
use rust_decimal::Decimal;

// Synthetic stopped paper ledger. The most recent grid lot is already gone.
// 9 and 10 intentionally straddle a decimal boundary in the operation IDs.
fn legacy(remaining: [i64; 7]) -> Snapshot {
    let mut s = Snapshot::new(crate::profiles::paper_config(MarketPair::Openai).unwrap()).unwrap();
    s.time_add_lot_ids = None;
    s.paused = true;
    s.stop_requested = true;
    s.time_adds_used = 4;
    s.sequence = 30;
    s.anchor = Some(Decimal::from(30));
    s.entry_high_water = Some(Decimal::from(43));
    s.armed[..2].fill(false);
    for ((seq, level, spread), units) in [
        (1, 0, 30), (2, 20, 31), (4, 1, 35), (6, 20, 36),
        (8, 21, 39), (9, 22, 40), (10, 23, 43),
    ].into_iter().zip(remaining) {
        let id = format!("openai-{}-{seq}", s.instance_id);
        let opened_ms = seq * 16_000_000_u64;
        let entry_spread = Decimal::from(spread);
        s.last_open_completed = Some((opened_ms, entry_spread));
        s.opened_groups += 1;
        if units > 0 {
            s.lots.push(Lot { id: id.clone(), level, units, opened_ms, entry_spread, entry_net_spread: None });
        } else {
            s.closed_groups += 1;
        }
        if units < 1000 {
            s.closed_lot_allocations.entry(format!("openai-{}-21", s.instance_id)).or_default()
                .push(CloseAllocation { lot_id: id, units: 1000 - units });
        }
    }
    let held = s.paired_units();
    for v in [Venue::Lighter, Venue::Entropy] {
        s.positions[v.index()].units = s.direction.open_side(v).sign() * held;
    }
    s
}

#[test]
fn old_clock_fallback_requires_a_proven_drop_and_never_uses_startup_time() {
    let mut s = legacy([530, 0, 0, 0, 0, 0, 0]);
    let (store, _) = Store::offline_replay(&s.config).unwrap();
    let opened = s.last_open_completed.unwrap().0;
    s.last_action_ms = opened + 20_000;
    assert_eq!(legacy_rebase_ms(&store.db, &s), Some(s.last_action_ms));
    s.time_add_rebased_ms = Some(opened + 1_000);
    assert_eq!(legacy_rebase_ms(&store.db, &s), None);
    assert_eq!(s.time_add_clock_ms(), Some(opened + 1_000));
    let mut intact = legacy([530, 0, 0, 0, 0, 0, 500]);
    intact.last_action_ms = s.last_action_ms;
    assert_eq!(legacy_rebase_ms(&store.db, &intact), None);
    assert_eq!(intact.time_add_clock_ms(), Some(opened));
}

#[test]
fn stopped_upgrade_recovers_last_timed_lot_without_old_allocations_and_is_idempotent() {
    let mut s = legacy([530, 0, 0, 0, 0, 0, 990]);
    s.closed_lot_allocations.clear();
    let expected = BTreeSet::from([s.lots[1].id.clone()]);
    let original = serde_json::to_value(&s).unwrap();
    assert!(original.get("time_add_lot_ids").is_none());
    let dir = std::env::temp_dir().join(format!("time-quota-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("paper.sqlite");
    let (mut db, _) = Store::offline_replay(&s.config).unwrap();
    db.commit(&s, 1, "stopped").unwrap();
    db.export_replay(&path).unwrap();
    for _ in 0..2 {
        let (mut store, mut loaded) = Store::open(&path, &s.config).unwrap();
        assert_eq!(loaded.time_adds_used, 1);
        assert_eq!(loaded.time_add_lot_ids.as_ref(), Some(&expected));
        assert_eq!(loaded.next_time_level(), 20);
        let restored = serde_json::to_value(&loaded).unwrap();
        for key in ["lots", "positions", "anchor", "entry_high_water", "last_open_completed",
            "armed", "opened_groups", "closed_groups", "sequence", "config"] {
            assert_eq!(restored[key], original[key], "{key}");
        }
        loaded.status = Status::Stopped;
        store.commit(&loaded, 2, "stopped").unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn numeric_order_distinguishes_reused_levels_and_a_closed_grid_boundary() {
    let s = legacy([500, 1000, 0, 800, 0, 0, 1000]);
    // The two level-20 lots came from different stages. A partial close
    // recorded against the newer one must not duplicate it or free it.
    assert_eq!(s.lots[1].level, s.lots[2].level);
    assert_eq!(legacy_stage_owners(&s), Some(BTreeSet::from([
        s.lots[2].id.clone(), s.lots[3].id.clone(),
    ])));
    let s = legacy([500, 1000, 0, 0, 1000, 0, 0]);
    assert_eq!(legacy_stage_owners(&s), Some(BTreeSet::from([s.lots[2].id.clone()])));
    let mut grid_only = legacy([500, 0, 1000, 0, 0, 0, 0]);
    grid_only.closed_lot_allocations.clear();
    assert_eq!(legacy_stage_owners(&grid_only), Some(BTreeSet::new()));
}

#[test]
fn unknown_history_and_unreconciled_or_legacy_scopes_preserve_the_quota() {
    let mut s = legacy([500, 1000, 0, 1000, 0, 0, 1000]);
    s.closed_lot_allocations.clear();
    assert_eq!(legacy_stage_owners(&s), None);
    let mut s = legacy([500, 0, 0, 0, 0, 0, 1000]);
    s.closed_lot_allocations.clear();
    let mut wrong_clock = s.clone();
    wrong_clock.last_open_completed.as_mut().unwrap().0 += 1;
    assert_eq!(legacy_stage_owners(&wrong_clock), None);
    let mut stale_leg = s.clone();
    stale_leg.positions[0].units += 10;
    assert_eq!(legacy_stage_owners(&stale_leg), None);
    let mut running = s.clone();
    running.status = Status::Running;
    assert_eq!(legacy_stage_owners(&running), None);
    let mut round = s.clone();
    round.config.accumulation.as_mut().unwrap().quota_scope = TimeAddQuotaScope::Round;
    assert_eq!(legacy_stage_owners(&round), None);
    let mut anth = s.clone();
    anth.config.market = MarketPair::Anth;
    assert_eq!(legacy_stage_owners(&anth), None);
    s.pending = Some(serde_json::from_value(serde_json::json!({
        "id":"synthetic", "action":"close", "level":23, "requested_units":1000,
        "created_ms":1, "first_terminal":true, "hedge_terminal":false, "repair_terminal":false,
        "first_filled":1000, "hedge_filled":0, "repair_filled":0,
        "first_value":"1000", "hedge_value":"0", "failed":false
    })).unwrap());
    assert_eq!(legacy_stage_owners(&s), None);
}

#[test]
fn new_slots_after_an_unresolved_legacy_prefix_do_not_reuse_it() {
    let mut s = legacy([500, 1000, 0, 1000, 0, 0, 1000]);
    s.closed_lot_allocations.clear();
    assert_eq!(legacy_stage_owners(&s), None);
    assert_eq!(s.next_time_level(), 24);
    // Three uncertain slots are still charged. A confirmed new level 23
    // may later be released while the second new level 24 remains held.
    let mut new = s.lots.last().unwrap().clone();
    new.id = "paired-new".into();
    new.level = 24;
    s.time_add_lot_ids = Some(BTreeSet::from([new.id.clone()]));
    s.lots.push(new);
    assert_eq!(s.next_time_level(), 23);
    assert_eq!(legacy_stage_owners(&s), None);
}
