fn legacy_rules_snapshot(market: MarketPair, reverse: bool, mode: Mode) -> Snapshot {
    let mut cfg: InventoryConfig = serde_json::from_str(include_str!("../../../tests/fixtures/inventory/live-strategy.json")).unwrap();
    cfg.market = market; cfg.mode = mode;
    cfg.lighter_address = Some(format!("0x{}", "3".repeat(40)));
    if market == MarketPair::Anth && mode == Mode::Live {
        cfg.lighter_account = "anth:live:lighter".into();
        cfg.entropy_account = "anth:live:entropy".into();
    }
    let mut s = Snapshot::new(cfg).unwrap();
    if reverse { s.direction = Direction::LighterShort; }
    s.status = Status::Stopped; s.paused = true; s.stop_requested = true;
    s.anchor = Some(d(10)); s.time_adds_used = 4;
    s.last_open_completed = Some((1_000_000, d(16)));
    s.closed_groups = 7; s.opened_groups = 12;
    s.positions[0] = Position {units: s.direction.sign()*5000, average:d(100),
        fees: Decimal::new(2,2), funding: Decimal::new(-1,2), realized:d(2)};
    s.positions[1] = Position {units: -s.direction.sign()*5000, average:d(110),
        fees: Decimal::new(1,2), funding: Decimal::new(2,2), realized:d(3)};
    s.lots = [0,1,2,3,24].into_iter().enumerate().map(|(i,level)| Lot {
        id:format!("old-{i}"),level,units:1000,opened_ms:900_000+i as u64,
        entry_spread:d(10+2*i as i64),entry_net_spread:Some(Decimal::new(999+200*i as i64,2))
    }).collect();
    s.armed[..4].fill(false);
    s
}

fn half_hour_rules_snapshot(market: MarketPair, reverse: bool, mode: Mode) -> Snapshot {
    let mut s = legacy_rules_snapshot(market, reverse, mode);
    s.config = rules_upgrade::current_config(&s.config).unwrap();
    s.config.moving_spread = false;
    s.config.entry_confirmation_ms = Some(5_000);
    s.config.accumulation.as_mut().unwrap().interval_ms = 1_800_000;
    s.config.grid_spacing = GridSpacing::Fixed;
    // A slot may already have re-armed while its older lot still exists.
    s.armed[0] = true;
    s
}

#[test]
fn rc36_upgrade_preserves_execution_guards_and_money_for_both_account_sizes() {
    for market in [MarketPair::Openai,MarketPair::Anth] {for multiplier in [1,10] {
        let mut s=half_hour_rules_snapshot(market,false,Mode::Live);
        s.config.accumulation.as_mut().unwrap().interval_ms=3_600_000;
        s.config.set_initial_capital(multiplier).unwrap();s.config.entry_slippage_bps=None;
        let before=serde_json::to_value(&s).unwrap();
        let desired=rules_upgrade::current_config(&s.config).unwrap();
        assert_eq!(desired.entry_slippage(),d(if market==MarketPair::Openai {4}else{1}));
        assert_eq!(desired.execution_slippage_bps,s.config.execution_slippage_bps);
        let mut expected=s.config.clone();if market==MarketPair::Openai {
            expected.entry_slippage_bps=Some(d(4));expected.moving_spread=true;
            expected.entry_confirmation_ms=Some(3_000);
        }
        expected.grid_spacing=GridSpacing::CappedDoubling;
        expected.accumulation.as_mut().unwrap().interval_ms=CURRENT_TIME_ADD_INTERVAL_MS;
        assert_eq!(desired,expected);
        assert!(rules_upgrade::migrate_snapshot(&mut s,&desired).unwrap());
        let mut actual=serde_json::to_value(&s).unwrap();
        for (i,l) in actual["lots"].as_array_mut().unwrap().iter_mut().enumerate() {l["level"]=before["lots"][i]["level"].clone();}
        for key in ["config","entry_attempts_remaining","resume_after_recovery","reason","entry_high_water","armed"] {actual[key]=before[key].clone();}
        if before.get("entry_high_water").is_none() {actual.as_object_mut().unwrap().remove("entry_high_water");}
        assert_eq!(actual,before);
    }}
}

#[test]
fn rc47_upgrade_preserves_open_lots_owned_quota_and_rebased_clock_without_new_fields() {
    for mode in [Mode::Live, Mode::Paper] {
        let mut old = half_hour_rules_snapshot(MarketPair::Openai, true, mode);
        old.config.grid_spacing = GridSpacing::CappedDoubling;
        old.config.accumulation.as_mut().unwrap().interval_ms = 14_400_000;
        old.config.set_initial_capital(10).unwrap();
        old.armed[0] = false;
        old.entry_high_water = Some(d(65));
        old.last_open_completed = Some((1_000_000, d(65)));
        old.time_add_rebased_ms = Some(1_200_000);
        old.time_adds_used = 1;
        old.time_add_lot_ids = Some(["old-4".to_owned()].into_iter().collect());
        old.lots[4].level = old.config.max_groups;
        for (lot, spread) in old.lots.iter_mut().zip([10, 15, 25, 45, 45]) {
            lot.entry_spread = d(spread);
            lot.entry_net_spread = Some(d(spread) - Decimal::new(1, 2));
        }
        // An actual rc47 snapshot predates both the new config flag and observation state.
        let mut json = serde_json::to_value(&old).unwrap();
        json.as_object_mut().unwrap().remove("moving");
        assert!(json["config"].get("moving_spread").is_none() && json.get("trailing_lows").is_none());
        let mut s: Snapshot = serde_json::from_value(json).unwrap();
        let desired = rules_upgrade::current_config(&s.config).unwrap();
        let mut expected = old.config.clone();
        expected.moving_spread = true;
        expected.entry_confirmation_ms = Some(3_000);
        assert_eq!(desired, expected);
        assert!(rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
        assert_eq!(s.config, expected);
        assert_eq!(serde_json::to_value(&s.lots).unwrap(), serde_json::to_value(&old.lots).unwrap());
        assert_eq!(s.time_add_lot_ids, old.time_add_lot_ids);
        assert_eq!(s.time_adds_used, 1);
        assert_eq!(s.armed, old.armed);
        assert_eq!(s.entry_high_water, old.entry_high_water);
        assert_eq!(s.last_open_completed, old.last_open_completed);
        assert!(!s.time_add_ready(1_200_000 + 14_400_000 - 1));
        assert!(s.time_add_ready(1_200_000 + 14_400_000));
        assert!(s.trailing_lows.is_empty());
        assert_eq!(s.status, Status::Stopped);
        assert_eq!(s.entry_attempts_remaining, Some(0));
        assert!(!rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
    }
}

#[test]
fn rc49_upgrade_keeps_old_zone_lots_trailing_lows_grid_and_time_add_clock() {
    for mode in [Mode::Live, Mode::Paper] {
        let mut old = half_hour_rules_snapshot(MarketPair::Openai, true, mode);
        old.config.grid_spacing = GridSpacing::CappedDoubling;
        old.config.accumulation.as_mut().unwrap().interval_ms = CURRENT_TIME_ADD_INTERVAL_MS;
        old.config.moving_spread = true;
        old.config.set_initial_capital(10).unwrap();
        assert_eq!(old.config.entry_confirmation_ms, Some(5_000));
        old.config.validate().unwrap();
        old.armed[0] = false;
        old.entry_high_water = Some(d(65));
        old.last_open_completed = Some((1_000_000, d(65)));
        old.time_add_rebased_ms = Some(1_200_000);
        old.time_adds_used = 1;
        old.time_add_lot_ids = Some(["old-4".to_owned()].into_iter().collect());
        let time_level = old.config.max_groups;
        for (lot, (level, spread)) in old.lots.iter_mut().zip([(0,10), (1,15), (1000,32), (1001,35), (time_level,35)]) {
            lot.level = level;
            lot.entry_spread = d(spread);
            lot.entry_net_spread = Some(d(spread) - Decimal::new(1, 2));
        }
        old.trailing_lows.insert("old-2".into(), d(19));
        old.trailing_lows.insert("old-3".into(), d(20));
        old.previous_group_exit.insert("old-2".into(), 1_300_000);
        let mut json = serde_json::to_value(&old).unwrap();
        // Old rc49 observation windows and one-use replacements are no longer signals.
        json["moving"] = serde_json::json!({
            "bars": [[3, ["-32","32"]]], "first_ms": 900_000, "sampled_ms": 901_000,
            "windows": [{"highs":[],"lows":[]},{"highs":[],"lows":[]}],
            "flat_until_ms": 1_900_000, "replacements": ["33"]
        });
        let mut s: Snapshot = serde_json::from_value(json).unwrap();
        let mut desired = old.config.clone();
        desired.entry_confirmation_ms = Some(3_000);
        assert_eq!(rules_upgrade::current_config(&s.config).unwrap(), desired);
        assert!(rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
        assert_eq!(s.config, desired);
        assert_eq!(serde_json::to_value(&s.lots).unwrap(), serde_json::to_value(&old.lots).unwrap());
        assert_eq!(serde_json::to_value(&s.positions).unwrap(), serde_json::to_value(&old.positions).unwrap());
        assert_eq!(s.trailing_lows, old.trailing_lows);
        assert!(s.previous_group_exit.is_empty());
        assert_eq!(s.armed, old.armed);
        assert_eq!(s.entry_high_water, old.entry_high_water);
        assert_eq!(s.time_add_lot_ids, old.time_add_lot_ids);
        assert_eq!(s.time_adds_used, 1);
        assert_eq!(s.last_open_completed, old.last_open_completed);
        assert_eq!(s.time_add_rebased_ms, old.time_add_rebased_ms);
        assert!(!s.time_add_ready(1_200_000 + CURRENT_TIME_ADD_INTERVAL_MS - 1));
        assert!(s.time_add_ready(1_200_000 + CURRENT_TIME_ADD_INTERVAL_MS));
        assert!(s.stop_requested && s.paused && s.status == Status::Stopped);
        assert!(!rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
    }
}

#[test]
fn old_stage_upgrade_preserves_money_quota_and_completion_clock() {
    for market in [MarketPair::Openai, MarketPair::Anth] {
        for reverse in [false, true] { for mode in [Mode::Paper, Mode::Live] {
            for used in [0, 4, 5] {
                let mut s = half_hour_rules_snapshot(market, reverse, mode);
                s.time_adds_used = used;
                let before = serde_json::to_value(&s).unwrap();
                let desired = rules_upgrade::current_config(&s.config).unwrap();
                let mut expected_config = s.config.clone();
                expected_config.moving_spread = market == MarketPair::Openai;
                if expected_config.moving_spread { expected_config.entry_confirmation_ms = Some(3_000); }
                expected_config.accumulation.as_mut().unwrap().interval_ms = CURRENT_TIME_ADD_INTERVAL_MS;
                expected_config.grid_spacing = GridSpacing::CappedDoubling;
                assert_eq!(desired, expected_config);
                assert!(rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
                let mut actual = serde_json::to_value(&s).unwrap();
                for (i,l) in actual["lots"].as_array_mut().unwrap().iter_mut().enumerate() {l["level"]=before["lots"][i]["level"].clone();}
                for key in ["config", "entry_attempts_remaining", "resume_after_recovery", "reason", "entry_high_water", "armed"] {
                    actual[key] = before[key].clone();
                }
                if before.get("entry_high_water").is_none() {actual.as_object_mut().unwrap().remove("entry_high_water");}
                assert_eq!(actual, before, "economic lot fields, quota and last fill clock must remain exact");
                let after = serde_json::to_value(&s).unwrap();
                assert!(!rules_upgrade::migrate_snapshot(&mut s, &desired).unwrap());
                assert_eq!(serde_json::to_value(&s).unwrap(), after);
            }
        }}
    }
}

#[test]
fn half_hour_upgrade_preserves_smaller_quota_and_rejects_unknown_interval_or_running_state() {
    let mut s = half_hour_rules_snapshot(MarketPair::Openai, false, Mode::Live);
    s.config.accumulation.as_mut().unwrap().max_time_adds = 3;
    let desired = rules_upgrade::current_config(&s.config).unwrap();
    assert_eq!(desired.accumulation.as_ref().unwrap().max_time_adds, 3);
    s.status = Status::Running;
    let before = serde_json::to_value(&s).unwrap();
    assert!(rules_upgrade::migrate_snapshot(&mut s, &desired).is_err());
    assert_eq!(serde_json::to_value(&s).unwrap(), before);
    s.config.accumulation.as_mut().unwrap().interval_ms = 2_700_000;
    assert!(rules_upgrade::current_config(&s.config).is_err());
}

#[test]
fn rule_upgrade_preserves_money_inventory_and_used_quota_for_both_markets_and_modes() {
    for market in [MarketPair::Openai,MarketPair::Anth] {
        for reverse in [false,true] { for mode in [Mode::Paper,Mode::Live] {
            let mut s=legacy_rules_snapshot(market,reverse,mode);
            let before=serde_json::to_value(&s).unwrap();
            let desired=rules_upgrade::current_config(&s.config).unwrap();
            assert_eq!(desired.grid,d(5));
            assert_eq!(desired.moving_spread,market==MarketPair::Openai);
            let r=desired.accumulation.as_ref().unwrap();
            assert_eq!((r.interval_ms,r.max_time_adds,r.quota_scope),(CURRENT_TIME_ADD_INTERVAL_MS,5,TimeAddQuotaScope::GridStage));
            assert!(rules_upgrade::migrate_snapshot(&mut s,&desired).unwrap());
            assert_eq!(s.lots.iter().map(|l|l.level).collect::<Vec<_>>(),vec![0,0,0,1,24]);
            assert_eq!(s.time_adds_used,4);
            let mut actual=serde_json::to_value(&s).unwrap();
            // Legacy round-wide usage stays reserved. No pre-upgrade ID can
            // refund a slot in the new grid stage without proof of ownership.
            assert!(before.get("time_add_lot_ids").is_none());
            assert_eq!(actual.as_object_mut().unwrap().remove("time_add_lot_ids"),
                (market == MarketPair::Openai).then(|| serde_json::json!([])));
            for (i,l) in actual["lots"].as_array_mut().unwrap().iter_mut().enumerate() {l["level"]=before["lots"][i]["level"].clone();}
            for key in ["config","entry_attempts_remaining","resume_after_recovery","reason","entry_high_water","armed"] {actual[key]=before[key].clone();}
            if before.get("entry_high_water").is_none() {actual.as_object_mut().unwrap().remove("entry_high_water");}
            assert_eq!(actual,before,"balances, fills, prices, fees, funding, group IDs and history must stay intact");
            let after=serde_json::to_value(&s).unwrap();
            assert!(!rules_upgrade::migrate_snapshot(&mut s,&desired).unwrap());
            assert_eq!(serde_json::to_value(&s).unwrap(),after);
        }}
    }
}

#[test]
fn rule_upgrade_rejects_running_unpaired_pending_and_changed_identity_without_mutation() {
    let now=4_000_000;
    let (mut candidate,mut accounts)=accumulation_fixture(now,false);
    strategy::evaluate(&mut candidate,&books(now,12),&accounts,now).unwrap();
    for a in &mut accounts {a.observed_ms=now+1000;}
    let pending=strategy::evaluate(&mut candidate,&books(now+1000,12),&accounts,now+1000).unwrap().unwrap();
    for bad in ["running","unpaired","pending","identity","symbol","close","unknown_rule"] {
        let mut s=legacy_rules_snapshot(MarketPair::Openai,false,Mode::Live);
        let mut desired=rules_upgrade::current_config(&s.config).unwrap();
        match bad {
            "running"=>s.status=Status::Running,
            "unpaired"=>s.positions[0].units+=10,
            "pending"=>s.pending=Some(pending.clone()),
            "identity"=>desired.entropy_address=format!("0x{}","4".repeat(40)),
            "symbol"=>desired.market=MarketPair::Anth,
            "close"=>s.close_requested=true,
            _=>s.config.grid=d(7),
        }
        let before=serde_json::to_value(&s).unwrap();
        assert!(rules_upgrade::migrate_snapshot(&mut s,&desired).is_err(),"{bad}");
        assert_eq!(serde_json::to_value(&s).unwrap(),before);
    }
}

#[test]
fn migrated_inventory_uses_new_grid_and_four_hour_gate_before_granting_next_stage_quota() {
    let now=4_200_000; // A five-minute boundary.
    let (mut s,mut a)=accumulation_fixture(now,false);
    s.status=Status::Stopped;s.stop_requested=true;s.paused=true;s.time_adds_used=4;
    s.config.accumulation.as_mut().unwrap().max_time_adds=5;
    s.last_open_completed=Some((now-900_000,d(10)));
    let desired=rules_upgrade::current_config(&s.config).unwrap();
    assert_eq!(s.config.entry_confirmation_ms,Some(1_000));
    assert!(rules_upgrade::migrate_snapshot(&mut s,&desired).unwrap());
    assert!(s.config.moving_spread);
    assert_eq!(s.config.entry_confirmation_ms,Some(3_000));
    s.status=Status::Running;s.stop_requested=false;s.paused=false;s.entry_attempts_remaining=None;
    assert!(!s.time_add_ready(now),"the old 15-minute timer no longer qualifies");
    let mut tick=|s:&mut Snapshot,at:u64,spread:i64| {
        for x in &mut a{x.observed_ms=at;}
        s.funding_synced_ms=at;
        strategy::evaluate(s,&books(at,spread),&a,at).unwrap()
    };
    // Nine hourly endpoints across eight hours, with every intervening 5m bar.
    // The rising trend allows grid adds but not a competing same-price entry.
    for i in 0..=96 {
        assert!(tick(&mut s,now+i*300_000,7+(6*i/96) as i64).is_none());
    }
    let t=now+97*300_000;
    assert!(s.time_add_ready(t));
    assert_eq!(s.moving.trend(t,s.direction),Some(moving::Trend::Rising));
    for i in 0..=3 {
        assert!(tick(&mut s,t+i*1_000,13).is_none(),"old 2U grid must not open");
    }
    // A steady 16U clears the 15U grid floor after costs without a pullback.
    for i in 4..=6 {
        assert!(tick(&mut s,t+i*1_000,16).is_none(),"must confirm for three fresh seconds");
    }
    let completed=t+7_000;
    let mut op=tick(&mut s,completed,16).unwrap();
    assert_eq!((op.action,op.level,op.min_entry_spread),(Action::Open,1,Some(d(15))));
    assert_eq!(s.time_adds_used,4);
    op.first_filled=op.requested_units;op.hedge_filled=op.requested_units;
    op.first_terminal=true;op.hedge_terminal=true;
    op.first_value=d(116)*Decimal::from(op.requested_units);op.hedge_value=d(100)*Decimal::from(op.requested_units);
    for p in &mut s.positions{p.units+=p.units.signum()*op.requested_units;}
    s.pending=Some(op);s.finish_operation(completed).unwrap();
    assert_eq!(s.time_adds_used,0);
    assert_eq!(s.last_open_completed,Some((completed,d(16))));
}

#[test]
fn rule_upgrade_transaction_is_locked_idempotent_and_recovers_between_ledger_and_config_writes() {
    use crate::portable::{ProfilePaths,Settings};
    for market in [MarketPair::Openai, MarketPair::Anth] {
        let root=std::env::temp_dir().join(format!("rule-upgrade-{}",uuid::Uuid::new_v4()));
        let paths=ProfilePaths::new(&root,market);
        let s=half_hour_rules_snapshot(market,false,Mode::Live);
        let cfg=s.config.clone();let desired=rules_upgrade::current_config(&cfg).unwrap();
        let (mut db,_)=store::Store::open(&paths.database,&cfg).unwrap();
        db.commit(&s,1,"synthetic-stopped").unwrap();
        let mut settings=Settings{accounts:crate::config::AppConfig::default(),strategy:cfg.clone()};
        paths.save(&settings).unwrap();
        std::fs::create_dir_all(paths.vault.parent().unwrap()).unwrap();
        let feishu = paths.vault.with_file_name("feishu.vault");
        // Opaque synthetic bytes: migration must never read or rewrite either vault.
        std::fs::write(&paths.vault, b"synthetic-trading-vault").unwrap();
        std::fs::write(&feishu, b"synthetic-feishu-vault").unwrap();
        let accounts_before = serde_json::to_value(&settings.accounts).unwrap();
        assert!(rules_upgrade::migrate_ledger(&paths.database,&desired).is_err(),"active DB lock");
        drop(db);
        assert!(rules_upgrade::migrate_ledger(&paths.database,&desired).unwrap());
        // Simulate a crash before the separate strategy file replacement.
        assert_eq!(paths.load().unwrap().unwrap().strategy,cfg);
        paths.upgrade_rules(&mut settings).unwrap();
        assert_eq!(settings.strategy,desired);
        assert_eq!(serde_json::to_value(&settings.accounts).unwrap(), accounts_before);
        assert_eq!(paths.load().unwrap().unwrap().strategy,desired);
        paths.upgrade_rules(&mut settings).unwrap();
        let raw=rusqlite::Connection::open(&paths.database).unwrap();
        let kind=if market==MarketPair::Openai {"rules_range_v2"}else{"rules_capped_grid_24h_v1"};
        let count:i64=raw.query_row("SELECT count(*) FROM events WHERE kind=?1",[kind],|r|r.get(0)).unwrap();
        assert_eq!(count,1);
        let event:String=raw.query_row("SELECT body FROM events WHERE kind=?1",[kind],|r|r.get(0)).unwrap();
        let event:serde_json::Value=serde_json::from_str(&event).unwrap();
        assert_eq!(event["moving_spread"],market==MarketPair::Openai);
        assert_eq!(event["profit_decay_ms"],serde_json::json!((market==MarketPair::Anth).then_some(strategy::PROFIT_DECAY_MS)));
        assert_eq!(event["from_interval_ms"],1_800_000);
        assert_eq!(event["to_interval_ms"],CURRENT_TIME_ADD_INTERVAL_MS);
        let body:String=raw.query_row("SELECT body FROM state WHERE id=1",[],|r|r.get(0)).unwrap();
        let restored:Snapshot=serde_json::from_str(&body).unwrap();
        assert_eq!(restored.config,desired);assert_eq!(restored.time_adds_used,4);assert_eq!(restored.closed_groups,7);
        let mut migrated=s.clone();rules_upgrade::migrate_snapshot(&mut migrated,&desired).unwrap();
        assert_eq!(restored.armed,migrated.armed);
        assert_eq!(restored.entry_high_water,Some(d(18)));
        assert_eq!(restored.last_open_completed,s.last_open_completed);
        assert_eq!(std::fs::read(&paths.vault).unwrap(),b"synthetic-trading-vault");
        assert_eq!(std::fs::read(&feishu).unwrap(),b"synthetic-feishu-vault");
        drop(raw);std::fs::remove_dir_all(root).unwrap();
    }
}

fn stopped_legacy_minimum_close(config: InventoryConfig) -> Snapshot {
    let mut s = execution::minimum_close_fixture(100_000);
    s.config = config;
    s.config.moving_spread = false;
    s.config.entry_confirmation_ms = Some(5_000);
    s.config.grid_spacing = GridSpacing::Fixed;
    s.config.accumulation.as_mut().unwrap().interval_ms = 3_600_000;
    s.config.set_initial_capital(10).unwrap();
    s.paused = true;
    s.stop_requested = true;
    s.resume_after_recovery = false;
    s
}

#[test]
fn old_minimum_close_keeps_original_rules_through_unknown_retry_then_upgrades_once() {
    use crate::{account_profiles::AccountProfile, portable::{ProfilePaths, Settings}, profiles};
    for mode in [Mode::Live, Mode::Paper] {
        let root = std::env::temp_dir().join(format!("minimum-load-{}", uuid::Uuid::new_v4()));
        let market = MarketPair::Openai;
        let mut profile = AccountProfile::new(market, "synthetic second".into(),
            &uuid::Uuid::new_v4().to_string()).unwrap();
        profile.capital_multiplier = 10;
        let paths = ProfilePaths::for_profile(&root, profile.clone());
        let paper = profiles::ProfileId::new(market, Mode::Paper);
        let (ledger, file, s) = if mode == Mode::Live {
            let mut c = half_hour_rules_snapshot(market, true, mode).config;
            c.lighter_account = profile.alias("lighter");
            c.entropy_account = profile.alias("entropy");
            let s = stopped_legacy_minimum_close(c);
            paths.save(&Settings { accounts: Default::default(), strategy: s.config.clone() }).unwrap();
            (paths.database.clone(), paths.strategy.clone(), s)
        } else {
            let s = stopped_legacy_minimum_close(profiles::paper_config(market).unwrap());
            let file = paper.directory(&root).join("config/strategy.json");
            crate::portable::atomic_json(&file, &s.config).unwrap();
            (paper.ledger(&root), file, s)
        };
        let load = || -> anyhow::Result<InventoryConfig> {
            if mode == Mode::Live {
                let mut settings = paths.load()?.unwrap();
                paths.upgrade_rules(&mut settings)?;
                Ok(settings.strategy)
            } else {
                profiles::load_paper_config(&root, market)
            }
        };
        let old_file = std::fs::read(&file).unwrap();
        let desired = rules_upgrade::current_config(&s.config).unwrap();
        let (mut db, _) = store::Store::open(&ledger, &s.config).unwrap();
        db.commit(&s, 100_000, "synthetic-terminal-failure").unwrap();
        assert!(load().is_err(), "old owner still holds the ledger lock");
        drop(db);
        assert!(rules_upgrade::migrate_ledger(&ledger, &desired).is_err());
        // Simulate an interrupted write. The deferred flag and recovery event
        // must either both persist or both roll back; the old file is intact.
        let raw = rusqlite::Connection::open(&ledger).unwrap();
        raw.execute_batch("CREATE TRIGGER refuse_deferral BEFORE INSERT ON events
            WHEN NEW.kind='rules_deferred_minimum_close_v1'
            BEGIN SELECT RAISE(ABORT, 'synthetic event failure'); END;").unwrap();
        assert!(load().is_err());
        let body: String = raw.query_row("SELECT body FROM state WHERE id=1", [], |r|r.get(0)).unwrap();
        assert_eq!(body, serde_json::to_string(&s).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), old_file);
        raw.execute_batch("DROP TRIGGER refuse_deferral;").unwrap();
        drop(raw);
        assert_eq!(load().unwrap(), s.config);
        assert_eq!(load().unwrap(), s.config, "restart before the worker opened its journal");
        let (mut db, mut resumed) = store::Store::open(&ledger, &s.config).unwrap();
        assert!(resumed.deferred_rules_recovery && resumed.stop_requested && resumed.paused);
        assert_eq!(serde_json::to_value(&resumed.pending).unwrap(), serde_json::to_value(&s.pending).unwrap());
        assert_eq!(resumed.fills, s.fills);
        let p = resumed.pending.as_mut().unwrap();
        p.repair_attempt += 1;
        p.repair_terminal = false;
        p.recovery_wait_reason.clear();
        let request = p.repair.as_mut().unwrap();
        request.id = format!("{}-v2-repair-{}", p.id, p.repair_attempt);
        request.created_ms = 110_000;
        request.expires_ms = 115_000;
        request.limit = d(1500);
        let request = request.clone();
        db.commit(&resumed, 110_000, "attempt_started").unwrap();
        drop(db);
        assert_eq!(load().unwrap(), s.config, "a dispatched retry must stay queryable");
        assert_eq!(std::fs::read(&file).unwrap(), old_file);
        let (mut db, mut resumed) = store::Store::open(&ledger, &s.config).unwrap();
        let p = resumed.pending.as_mut().unwrap();
        assert!(!p.repair_terminal);
        assert_eq!(p.repair.as_ref().unwrap().id, request.id);
        p.repair_terminal = true;
        p.repair_filled = request.units;
        let fill = Fill {id:"synthetic-repair-fill".into(), order_id:request.id, venue:request.venue,
            side:request.side, units:request.units, price:request.limit, fee:Decimal::ZERO, time_ms:111_000};
        assert!(resumed.record_fill(&fill, None).unwrap());
        resumed.finish_operation(111_001).unwrap();
        assert_eq!(resumed.status, Status::Stopped);
        assert!(resumed.stop_requested && resumed.paused && resumed.pending.is_none());
        db.commit(&resumed, 111_001, "operation_matched").unwrap();
        drop(db);
        assert_eq!(load().unwrap(), desired);
        assert_eq!(load().unwrap(), desired);
        let db = rusqlite::Connection::open(&ledger).unwrap();
        for name in ["rules_deferred_minimum_close_v1", "rules_range_v2"] {
            let count: i64 = db.query_row("SELECT count(*) FROM events WHERE kind=?1", [name], |r|r.get(0)).unwrap();
            assert_eq!(count, 1);
        }
        let body: String = db.query_row("SELECT body FROM state WHERE id=1", [], |r|r.get(0)).unwrap();
        let upgraded: Snapshot = serde_json::from_str(&body).unwrap();
        assert!(!upgraded.deferred_rules_recovery && upgraded.pending.is_none());
        assert_eq!(upgraded.config, desired);
        assert_eq!(upgraded.fills, resumed.fills);
        assert_eq!(upgraded.paired_units(), s.paired_units() - request.units);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn old_minimum_close_never_migrates_or_cancels_a_new_loss_stop_on_restart() {
    let root=std::env::temp_dir().join(format!("protected-deferred-{}",uuid::Uuid::new_v4()));
    let ledger=root.join("synthetic.sqlite");
    let mut s=stopped_legacy_minimum_close(crate::profiles::paper_config(MarketPair::Openai).unwrap());
    let (mut db,_)=store::Store::open(&ledger,&s.config).unwrap();
    db.commit(&s,100_000,"synthetic-stop").unwrap();
    drop(db);
    assert_eq!(rules_upgrade::prepare_for_load(&ledger,&s.config).unwrap(),s.config);
    let (mut db,resumed)=store::Store::open(&ledger,&s.config).unwrap();
    s=resumed;
    s.loss_stop=Some(LossStop{at_ms:101_000,net_pnl:Decimal::from(-310)});
    s.stop_requested=false;s.close_requested=true;s.stop_after_close=true;
    db.commit(&s,101_000,"synthetic-loss-stop").unwrap();
    drop(db);
    assert_eq!(rules_upgrade::prepare_for_load(&ledger,&s.config).unwrap(),s.config);
    let (db,loaded)=store::Store::open(&ledger,&s.config).unwrap();
    assert!(loaded.deferred_rules_recovery && loaded.loss_stop.is_some() && loaded.close_requested);
    assert!(loaded.paused && loaded.stop_after_close && loaded.pending.is_some());
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn deferred_rules_admission_rejects_unknown_or_different_operations_without_mutation() {
    let root = std::env::temp_dir().join(format!("minimum-gates-{}", uuid::Uuid::new_v4()));
    let ledger = root.join("synthetic.sqlite");
    let s = stopped_legacy_minimum_close(crate::profiles::paper_config(MarketPair::Openai).unwrap());
    let desired = rules_upgrade::current_config(&s.config).unwrap();
    for bad in ["not_stopped","not_paused","unknown","nonminimum","changed_config","wrong_operation",
                "wrong_lot","wrong_retry","wrong_terminal","wrong_missing","no_event"] {
        let mut candidate = s.clone();
        let mut source = s.config.clone();
        if bad.starts_with("wrong_") {
            let (mut db, _) = store::Store::open(&ledger, &source).unwrap();
            db.commit(&s, 100_000, "synthetic-stop").unwrap();
            drop(db);
            assert_eq!(rules_upgrade::prepare_for_load(&ledger, &source).unwrap(), source);
            candidate.deferred_rules_recovery = true;
        }
        match bad {
            "not_stopped" => candidate.stop_requested = false,
            "not_paused" => candidate.paused = false,
            "unknown" => candidate.pending.as_mut().unwrap().repair_terminal = false,
            "nonminimum" => candidate.pending.as_mut().unwrap().recovery_wait_reason = "timeout".into(),
            "changed_config" => {
                source.accumulation.as_mut().unwrap().interval_ms = 1_800_000;
                assert_eq!(rules_upgrade::current_config(&source).unwrap(), desired);
            }
            "wrong_operation" => candidate.pending.as_mut().unwrap().id.push_str("-different"),
            "wrong_terminal" => candidate.pending.as_mut().unwrap().repair.as_mut().unwrap().id.push_str("-different"),
            "wrong_missing" => {
                let p=candidate.pending.as_mut().unwrap();
                p.repair=None;p.repair_terminal=false;
            }
            "wrong_lot" => candidate.pending.as_mut().unwrap().close_allocations[0].lot_id.push_str("-different"),
            "wrong_retry" => {
                let p = candidate.pending.as_mut().unwrap();
                p.repair_attempt += 1;
                p.repair_terminal = false;
                p.repair.as_mut().unwrap().id = "another-order".into();
            }
            _ => candidate.deferred_rules_recovery = true,
        }
        let (mut db, _) = store::Store::open(&ledger, &s.config).unwrap();
        db.commit(&candidate, 100_001, "synthetic-invalid").unwrap();
        drop(db);
        assert!(rules_upgrade::prepare_for_load(&ledger, &source).is_err(), "{bad}");
        let db = rusqlite::Connection::open(&ledger).unwrap();
        let body: String = db.query_row("SELECT body FROM state WHERE id=1", [], |r|r.get(0)).unwrap();
        assert_eq!(body, serde_json::to_string(&candidate).unwrap());
        drop(db);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
