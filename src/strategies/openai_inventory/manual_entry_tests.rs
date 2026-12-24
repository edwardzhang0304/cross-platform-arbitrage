use super::*;
use crate::openai_inventory::{profit_decay_tests::{accounts, books}, time_quota_tests::finish};
use std::sync::{Arc, RwLock, atomic::AtomicU64};
use serde_json::{Value,json};

const NOW: u64 = 1_800_000_000;

fn seed(mode: Mode, dir: Direction) -> Snapshot {
    let mut c = crate::profiles::paper_config(MarketPair::Openai).unwrap();
    c.set_initial_capital(10).unwrap();
    let mut s = Snapshot::new(c).unwrap();
    s.config.mode = mode;
    s.instance_id = "manual-51".into();
    s.status = Status::Running;
    s.direction = dir;
    s.funding_synced_ms = NOW;
    s
}

fn request(s: &mut Snapshot, price: &str, t: u64) -> Quote {
    let b = books(s,price,t);
    let a = accounts(s,t);
    let q = preview(s,&b,Some(&a),t).unwrap();
    assert_eq!(q.margin,Decimal::from(50));
    assert_eq!(q.direction,s.direction);
    assert_eq!(q.adding,!s.lots.is_empty());
    assert!(q.estimated_fee > Decimal::ZERO && q.protected_spread < q.spread);
    accept(s,&q,&b,Some(&a),t).unwrap();
    assert!(accept(s,&q,&b,Some(&a),t).is_err());
    q
}

fn tick(s: &mut Snapshot, price: &str, t: u64) -> Option<Operation> {
    let b = books(s,price,t);
    let a = accounts(s,t);
    strategy::evaluate(s,&b,&a,t).unwrap()
}

fn reserve(s: &mut Snapshot, price: &str, start: u64, trace: &mut Vec<Value>) -> Operation {
    let q = request(s,price,start);
    for seconds in 0..=3 {
        let t = start + seconds * 1000;
        let op = tick(s,price,t);
        trace.push(json!({"manual":q,"at":t,"reservation":op,"direction":s.direction,"ids":s.manual_entry_ids}));
        if seconds < 3 {
            assert!(op.is_none() && s.manual.confirming(),"{:?}",s.manual);
            continue;
        }
        let op = op.unwrap();
        assert_eq!((op.action,op.level,op.requested_units),(Action::Open,LEVEL,q.units));
        assert_eq!(op.min_entry_spread,Some(q.protected_spread));
        assert!(!s.manual.confirming() && !s.manual_entry_ids.contains(&op.id));
        return op;
    }
    unreachable!()
}

pub(crate) fn trace(mode: Mode, dir: Direction) -> Vec<Value> {
    let mut s = seed(mode,dir);
    let mut trace = vec![];
    for (i,price) in ["30","36"].into_iter().enumerate() {
        let op = reserve(&mut s,price,NOW+i as u64*4000,&mut trace);
        let id = op.id.clone();
        let units = op.requested_units;
        let completed = op.created_ms;
        finish(&mut s,op,price,units);
        s = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
        assert!(s.manual_entry_ids.contains(&id));
        assert_eq!(s.manual_entry_ids.len(),i+1);
        assert_eq!(s.lots.len(),i+1);
        assert_eq!(s.lots[0].level,0);
        assert_eq!(s.anchor,Some(Decimal::from(30)));
        assert_eq!(s.time_add_clock_ms(),Some(completed));
        assert_eq!(s.time_adds_used,0);
        assert_eq!(s.next_grid_level(),Some(1)); // A manual fill cannot consume or skip a grid slot.
        assert_eq!(s.required_entry_spread(Decimal::ZERO,1),Decimal::from(35));
    }
    assert!(s.armed[1]); // Crossed by a manual fill, never booked as a grid order.
    assert_eq!(s.remaining_time_floor(),Some(Decimal::from(36)));
    trace
}

#[test]
fn manual_opens_and_adds_keep_the_clock_without_advancing_the_grid() {
    for dir in [Direction::LighterLong, Direction::LighterShort] {
        assert_eq!(trace(Mode::Live,dir),trace(Mode::Paper,dir));
    }
}

#[test]
fn confirmation_cannot_survive_pause_reprice_expiry_gap_restart_or_a_new_order() {
    let s = seed(Mode::Paper,Direction::LighterShort);
    let a = accounts(&s,NOW);
    let b = books(&s,"30",NOW);
    let q = preview(&s,&b,Some(&a),NOW).unwrap();
    let mut changed = s.clone();
    changed.sequence += 1;
    assert!(accept(&mut changed,&q,&b,Some(&a),NOW).is_err());
    for t in [NOW-1,q.expires_ms] {
        assert!(accept(&mut changed,&q,&b,Some(&a),t).is_err());
    }
    for case in ["pause","cancel","price","gap","restart","timeout","frozen","expiry"] {
        let mut next = s.clone();
        request(&mut next,"30",NOW);
        assert!(tick(&mut next,"30",NOW).is_none());
        match case {
            "pause" => { next.paused = true; expire(&mut next,NOW+1); }
            "cancel" => cancel(&mut next,NOW+1,"停止"),
            "price" => assert!(tick(&mut next,"29.99",NOW+1000).is_none()),
            "gap" => assert!(tick(&mut next,"30",NOW+2100).is_none()),
            "restart" => next = serde_json::from_value(serde_json::to_value(next).unwrap()).unwrap(),
            "timeout" => expire(&mut next,NOW+CONFIRM_TIMEOUT_MS),
            "frozen" => {
                for ms in [1000,2000,3000] {
                    let _ = strategy::evaluate(&mut next,&b,&a,NOW+ms);
                    assert!(next.pending.is_none() && next.sequence == s.sequence);
                }
                expire(&mut next,NOW+CONFIRM_TIMEOUT_MS);
            }
            "expiry" => expire(&mut next,NOW-1),
            _ => unreachable!(),
        }
        assert!(!next.manual.confirming(),"{case}");
        assert!(next.manual_entry_ids.is_empty());
    }
}

#[test]
fn manual_never_bypasses_protection_and_only_appears_on_the_target_profile() {
    let s = seed(Mode::Paper,Direction::LighterShort);
    for case in ["5gross","thin","stale","funding","side","unpaired","funds","open_orders",
        "stopped","paused","stop","limit","profile","rollback","unloaded","closing","loss"] {
        let mut x = s.clone();
        let mut b = books(&x,"30",NOW);
        let mut a = accounts(&x,NOW);
        match case {
            "5gross" => b=books(&x,"5",NOW),
            "thin" => b[0].bids[0].units=1,
            "stale" => b[0].received_ms=0,
            "funding" => x.funding_synced_ms=NOW-90_001,
            "side" => a[1].isolated=false,
            "unpaired" => a[1].position_units=10,
            "funds" => a[0].free_margin=Decimal::ZERO,
            "open_orders" => a[1].open_orders=1,
            "stopped" => x.status=Status::Stopped,
            "paused" => x.paused=true,
            "stop" => x.stop_requested=true,
            "profile" => { x.config.set_initial_capital(1).unwrap();assert!(panel(&x,&b,Some(&a),NOW).is_none()); }
            "rollback" => x.consecutive_rollbacks=3,
            "limit" => {
                let op=reserve(&mut x,"30",NOW,&mut vec![]);
                let n=op.requested_units;
                finish(&mut x,op,"30",n);
                x.lots.resize(20,x.lots[0].clone());
                assert!(admission(&x,NOW+3000).is_err());
            }
            "closing" => x.close_requested=true,
            "loss" => x.config.max_loss_usdc=Decimal::ZERO,
            "unloaded" => a[0].authenticated=false,
            _ => unreachable!(),
        }
        assert!(preview(&x,&b,Some(&a),NOW).is_err(),"{case}");
    }
}

#[tokio::test]
async fn unsent_orders_are_not_replayed_and_submitted_orders_finish_reconciliation() {
    for dir in [Direction::LighterLong,Direction::LighterShort] {
        let mut s = seed(Mode::Paper,dir);
        let op = reserve(&mut s,"30",NOW,&mut vec![]);
        let t = NOW+3100;
        let b = books(&s,"30",t);
        let a = accounts(&s,t);
        let shared = Arc::new(RwLock::new(b.clone()));
        let clock = Arc::new(AtomicU64::new(t));
        let workers = [Venue::Lighter,Venue::Entropy].map(|v| {
            let backend = venue::PaperBackend::new(v,s.config.clone(),Position::default(),shared.clone())
                .with_orderbook_matching();
            venue::AccountWorker::spawn_replay(v,backend,clock.clone()).unwrap()
        });
        let (mut db,_) = store::Store::offline_replay(&s.config).unwrap();
        s.pending=Some(op.clone());
        for scenario in ["restart","reprice","funding","stop","funds","timeout"] {
            let mut x=s.clone();
            let mut b=b.clone();
            let mut a=a.clone();
            match scenario {
                "restart" => x=serde_json::from_value(serde_json::to_value(x).unwrap()).unwrap(),
                "reprice" => b=books(&x,"29.99",t),
                "funding" => x.funding_synced_ms=t-90_001,
                "stop" => x.stop_requested=true,
                "funds" => a[0].free_margin=Decimal::ZERO,
                "timeout" => x.pending.as_mut().unwrap().created_ms=t-10_000,
                _ => unreachable!(),
            }
            execution::advance_with_hedge_evidence(&mut x,&mut db,&workers,&b,t,Some(&a)).await.unwrap();
            assert!(x.pending.is_none() && x.fills.is_empty() && x.manual_entry_ids.is_empty(),"{scenario}");
        }
        execution::advance_with_hedge_evidence(&mut s,&mut db,&workers,&b,t,Some(&a)).await.unwrap();
        assert_eq!(s.pending.as_ref().unwrap().first_filled,op.requested_units);
        assert!(s.manual_entry_ids.is_empty());
        s=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        execution::advance(&mut s,&mut db,&workers,&b,t).await.unwrap();
        execution::advance(&mut s,&mut db,&workers,&b,t).await.unwrap();
        assert_eq!(s.fills.len(),2);
        assert_eq!(s.paired_units(),op.requested_units);
        assert!(s.manual_entry_ids.contains(&op.id));
        assert!(s.pending.is_none());
    }
}

fn falling(s: &mut Snapshot) {
    for i in 0..=96 {
        let t=NOW-(97-i)*300_000;
        let b=books(s,&(40-i/12*2).to_string(),t);
        moving::observe(s,&b,t);
    }
}

#[test]
fn falling_market_panel_uses_the_same_closed_bars_no_breakout_and_trailing_exit_still_wins() {
    for dir in [Direction::LighterLong,Direction::LighterShort] {
        let mut s=seed(Mode::Paper,dir);
        falling(&mut s);
        let p=panel(&s,&books(&s,"30",NOW),Some(&accounts(&s,NOW)),NOW).unwrap();
        assert_eq!(p.trend,Some("falling"));
        assert_eq!((p.low,p.high,p.first_threshold),(Some(24.into()),Some(40.into()),Some(Decimal::new(368,1))));
        assert!(p.allowed && !p.adding);
        for i in 0..=4 { assert!(tick(&mut s,"30",NOW+i*1000).is_none()); }
        let op=reserve(&mut s,"30",NOW+5000,&mut vec![]);
        let units=op.requested_units;
        let id=op.id.clone();
        finish(&mut s,op,"30",units);
        // A falling trend blocks even the first grid level. The manual
        // button is still available, without borrowing any automatic timer.
        for i in 9..=13 { assert!(tick(&mut s,"36",NOW+i*1000).is_none()); }
        assert!(tick(&mut s,"20",NOW+14000).is_none());
        request(&mut s,"21",NOW+15000);
        assert!(tick(&mut s,"21",NOW+15000).is_none());
        assert!(!s.manual.confirming());
        let close=tick(&mut s,"21",NOW+16000).unwrap();
        assert_eq!(close.action,Action::Close);
        finish(&mut s,close,"21",units);
        assert!(s.lots.is_empty());
        let restored:Snapshot=serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
        assert_eq!(restored.manual_entry_ids,std::collections::BTreeSet::from([id]));
    }
}

#[test]
fn manual_confirmation_starts_from_zero_when_automatic_confirmation_was_already_underway() {
    let mut s=seed(Mode::Paper,Direction::LighterLong);
    falling(&mut s);
    for i in 0..3 { assert!(tick(&mut s,"39",NOW+i*1000).is_none()); }
    assert!(s.entry_confirmations.iter().any(Option::is_some));
    let op=reserve(&mut s,"39",NOW+3000,&mut vec![]);
    assert_eq!(s.sequence,1);
    finish(&mut s,op,"39",0);
    assert!(s.manual_entry_ids.is_empty() && s.lots.is_empty());
}
