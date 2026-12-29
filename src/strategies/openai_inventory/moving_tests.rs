use super::*;
use crate::openai_inventory::{profit_decay_tests::{accounts, books}, time_quota_tests::finish};

const NOW:u64=1_800_000_000;
const FLAT:[i32;9]=[30;9];
const WIDE:[i32;9]=[20,25,30,25,20,25,30,25,25];
const UP:[i32;9]=[30,31,32,33,34,35,36,35,35];
const DOWN:[i32;9]=[30,28,26,24,22,20,19,20,20];

#[path = "pullback_tests.rs"]
mod pullback_tests;

#[path = "pullback_diagnostics_tests.rs"]
mod pullback_diagnostics_tests;

fn history(s:&mut Snapshot, endpoints:[i32;9], now:u64) {
    for i in 0..=96 {
        let t=now-(97-i)*BAR;
        let b=books(s,&endpoints[(i/12) as usize].to_string(),t);
        assert!(strategy::observe_entry_mean(s,&b,t));
    }
}

fn fresh(dir:Direction, mode:Mode) -> Snapshot {
    let mut c=crate::profiles::paper_config(MarketPair::Openai).unwrap();
    c.set_initial_capital(10).unwrap();
    assert!(c.moving_spread);
    let mut s=Snapshot::new(c).unwrap();
    s.config.mode=mode;
    s.instance_id="fixture-50".into();
    s.direction=dir;
    s.status=Status::Running;
    s
}

fn tick(s:&mut Snapshot, p:&str,t:u64)->Option<Operation>{
    s.funding_synced_ms=t;
    let b=books(s,p,t);
    let a=accounts(s,t);
    strategy::evaluate(s,&b,&a,t).unwrap()
}

fn fill(s:&mut Snapshot, op:Operation,p:&str) {
    // The artificial 100 U price makes a full 150 U group >1 whole unit.
    // Use matched 0.2-unit openings for signal traces so 20 U rallies test
    // the grid without crossing the separate 10 U loss stop. Close in full.
    let qty=if op.action==Action::Open {op.requested_units.min(2_000)} else {op.requested_units};
    finish(s,op,p,qty);
}

fn confirm(s:&mut Snapshot,t:u64,p:&str)->Option<Operation>{
    for i in 0..3 { assert!(tick(s,p,t+i*1000).is_none()); }
    tick(s,p,t+3000)
}

fn holding(dir:Direction, endpoints:[i32;9])->Snapshot{
    let mut s=fresh(dir,Mode::Paper);
    let start=NOW-36_000_000;
    history(&mut s,WIDE,start);
    let op=confirm(&mut s,start,"30").expect("first");
    assert_eq!(op.level,0);
    fill(&mut s,op,"30");
    history(&mut s,endpoints,NOW);
    s
}

#[test]
fn mixed_vintages_only_stop_the_new_addition_after_restart() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        s.group_stops.clear(); // rc63 had no per-group stops.
        let old=s.lots[0].id.clone();
        let add=confirm(&mut s,NOW,"36").unwrap();
        let new=add.id.clone();
        fill(&mut s,add,"36");
        let mut s:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        // Both groups lose over 10 U at 0.2 units. Only the add may be closed.
        let close=tick(&mut s,"90",NOW+4000).unwrap();
        assert_eq!(close.action,Action::Close);
        assert_eq!(close.close_lot_id.as_ref(),Some(&new));
        assert_eq!(close.requested_units,2000);
        assert_eq!(close.close_allocations.len(),1);
        fill(&mut s,close,"90");
        assert_eq!(s.lots.len(),1);
        assert_eq!(s.lots[0].id,old);
        assert!(s.group_stops.is_empty());
    }
}

#[test]
fn hourly_trend_requires_six_of_eight_and_five_net_on_closed_bars() {
    for dir in DIRECTIONS {
        for (values,expected) in [(UP,Trend::Rising),(DOWN,Trend::Falling),
            ([30,31,32,33,34,35,36,34,34],Trend::Sideways),
            ([30,32,34,36,38,40,40,40,40],Trend::Sideways),
            ([36,35,34,33,32,31,30,31,31],Trend::Falling)] {
            let mut s=fresh(dir,Mode::Paper);
            history(&mut s,values,NOW);
            assert_eq!(s.moving.trend(NOW,dir),Some(expected));
            let b=books(&s,"80",NOW);
            strategy::observe_entry_mean(&mut s,&b,NOW);
            assert_eq!(s.moving.trend(NOW+BAR-1,dir),Some(expected));
            s.moving.bars.remove(7);
            assert!(s.moving.trend(NOW,dir).is_none());
        }
    }
}

#[test]
fn first_range_is_directional_closed_and_requires_eight_even_at_a_new_high() {
    for dir in DIRECTIONS {
        let mut s=fresh(dir,Mode::Paper);
        history(&mut s,FLAT,NOW);
        let earlier=NOW-2000;
        let b=books(&s,"22.01",earlier);
        observe(&mut s,&b,earlier);
        assert!(progress(&s,NOW).ready);
        assert!(required(&s,dir,NOW,0).is_none());
        let mut narrow=s.clone();
        assert!(confirm(&mut narrow,NOW,"50").is_none());
        assert!(required(&narrow,dir,NOW+BAR-1,0).is_none());
        assert!(required(&narrow,dir,NOW+BAR,0).is_some());
        let b=books(&s,"22",NOW-1500);
        observe(&mut s,&b,NOW-1500);
        assert_eq!(s.moving.range(NOW,dir).unwrap().low,Decimal::new(2201,2)); // One observation per second.
        let b=books(&s,"22",NOW-1000);
        observe(&mut s,&b,NOW-1000);
        assert_eq!(required(&s,dir,NOW,0),Some(Decimal::new(284,1)));
        assert!(confirm(&mut s,NOW,"28.4").is_none()); // Worst protected spread is lower.
        let op=confirm(&mut s,NOW+4000,"29").unwrap();
        assert_eq!(op.min_entry_spread,Some(Decimal::new(284,1)));
        assert_eq!(op.level,0);
    }
}

#[test]
fn five_floor_and_no_mixing_missing_directions_or_stale_buckets() {
    let mut s=fresh(Direction::LighterShort,Mode::Paper);
    history(&mut s,[-4,2,5,3,1,4,4,3,1],NOW);
    assert_eq!(required(&s,s.direction,NOW,0),Some(Decimal::from(5)));
    s.moving.ranges[3].1[0]=None;
    s.moving.ranges[4].1[1]=None;
    assert!(!progress(&s,NOW).ready);
    assert!(required(&s,s.direction,NOW,0).is_none());
    assert!(confirm(&mut s,NOW+86_400_000,"36").is_none());
    assert!(!progress(&s,NOW+86_403_000).ready);
}

#[test]
fn continuous_three_seconds_restart_on_gap_or_price_loss() {
    let mut s=fresh(Direction::LighterShort,Mode::Paper);
    history(&mut s,WIDE,NOW);
    for t in [0,1,2,6,7,8] { assert!(tick(&mut s,"33",NOW+t*1000).is_none()); }
    assert!(tick(&mut s,"27",NOW+9000).is_none());
    assert!(confirm(&mut s,NOW+10000,"33").is_some());
}

#[test]
fn no_range_gate_on_additions_and_grid_wins_without_pullback() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,UP);
        assert_eq!(confirm(&mut s,NOW,"37").unwrap().level,1);
        let mut s=holding(dir,UP);
        assert!(confirm(&mut s,NOW,"33").is_none());
        let mut s=holding(dir,DOWN);
        assert!(confirm(&mut s,NOW,"37").is_none());
        let mut s=holding(dir,FLAT);
        assert_eq!(confirm(&mut s.clone(),NOW,"37").unwrap().level,1);
        let mut limited=s.clone();
        limited.time_adds_used=5;
        assert!(confirm(&mut limited,NOW,"32").is_none());
        let mut early=s.clone();
        early.last_open_completed=Some((NOW-10_000,Decimal::from(30)));
        assert!(confirm(&mut early,NOW,"32").is_none());
        assert!(confirm(&mut s,NOW,"29").is_none());
        let op=confirm(&mut s,NOW+8000,"32").unwrap();
        assert_eq!(op.level,20);
        fill(&mut s,op,"32");
        assert_eq!(s.time_adds_used,1);
    }
}

#[test]
fn a_higher_priority_level_must_earn_its_own_three_seconds() {
    let mut s=holding(Direction::LighterShort,FLAT);
    for i in 0..3 { assert!(tick(&mut s,"34",NOW+i*1000).is_none()); }
    assert_eq!(confirm(&mut s,NOW+3000,"36").unwrap().level,1);

    // A historical high above 36 isolates the original grid-to-timed transition.
    let mut s=holding(Direction::LighterShort,[40;9]);
    for i in 0..3 { assert!(tick(&mut s,"36",NOW+i*1000).is_none()); }
    assert_eq!(confirm(&mut s,NOW+3000,"34").unwrap().level,20);
}

#[test]
fn incomplete_trend_blocks_adds_but_not_a_protected_rebound_exit() {
    let mut s=holding(Direction::LighterShort,WIDE);
    s.moving.bars.clear();
    assert!(confirm(&mut s,NOW,"40").is_none());
    assert!(tick(&mut s,"20",NOW+4000).is_none());
    assert!(tick(&mut s,"21",NOW+5000).is_none());
    assert_eq!(tick(&mut s,"21",NOW+6000).unwrap().action,Action::Close);
}

#[test]
fn stale_funding_breaks_first_confirmation_and_does_not_warm_it_on_recovery() {
    let mut s=fresh(Direction::LighterShort,Mode::Paper);
    history(&mut s,WIDE,NOW);
    for i in 0..3 { assert!(tick(&mut s,"32",NOW+i*1000).is_none()); }
    let t=NOW+3000;
    s.funding_synced_ms=t-90_001;
    let b=books(&s,"32",t);
    let a=accounts(&s,t);
    assert!(strategy::evaluate(&mut s,&b,&a,t).unwrap().is_none());
    assert_eq!(s.entry_confirmations,[None;2]);
    assert_eq!(confirm(&mut s,t+1000,"32").unwrap().level,0);
}

#[test]
fn no_range_replacement_even_when_old_zone_would_qualify() {
    let mut s=holding(Direction::LighterShort,WIDE);
    for (level,px) in [(1,"36"),(2,"46")] {
        let op=confirm(&mut s,NOW+(level-1)*4000,px).unwrap();
        assert_eq!(op.level,level as usize);
        fill(&mut s,op,px);
    }
    assert_eq!(s.next_grid_level(),Some(3));
    s.time_adds_used=3;
    assert!(confirm(&mut s,NOW+8000,"54").is_none());
    assert_eq!(s.time_adds_used,3);
}

// Start a round, cross the first grid, then actually take profit on it.
// The original group remains open. A partial exit must not release a slot.
fn closed_grid(dir: Direction, mode: Mode, partial: bool) -> Snapshot {
    let mut s=holding(dir,FLAT);
    s.config.mode=mode;
    let first=confirm(&mut s,NOW,"36").unwrap();
    assert_eq!((first.level,first.min_entry_spread),(1,Some(Decimal::from(35))));
    // A paired size within a single exit slice in either direction.
    finish(&mut s,first,"36",10_000);
    assert!(tick(&mut s,"29",NOW+4000).is_none());
    assert!(tick(&mut s,"30",NOW+5000).is_none());
    let exit=tick(&mut s,"30",NOW+6000).unwrap();
    assert_eq!(exit.action,Action::Close);
    assert_eq!(exit.requested_units,s.lots[1].units);
    let size=if partial { exit.requested_units-1000 } else { exit.requested_units };
    finish(&mut s,exit,"30",size);
    assert_eq!(s.lots.len(),if partial { 2 } else { 1 });
    assert_eq!(s.next_grid_level(),Some(if partial { 2 } else { 1 }));
    s
}

fn higher_time_lot(dir: Direction, mode: Mode) -> (Snapshot,u64) {
    let mut old=closed_grid(dir,mode,false);
    let t=NOW+36_000_000;
    history(&mut old,FLAT,t);
    // Seed a legacy timed fill above the vacated grid. Only the fill and
    // occupancy survive deserialization, not any in-session signal.
    let timed=confirm(&mut old,t,"33").unwrap();
    assert_eq!(timed.level,20);
    fill(&mut old,timed,"41");
    let s:Snapshot=serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(s.time_adds_used,1);
    assert_eq!(s.next_grid_level(),Some(1));
    (s,t+4000)
}

fn recycled_trace(dir: Direction, mode: Mode) -> Vec<serde_json::Value> {
    let (mut s,t)=higher_time_lot(dir,mode);
    let owners=s.time_add_lot_ids.clone();
    let mut trace=Vec::new();
    for (i,px) in ["41","41","35.01","37","37","37","37","37","47","47","47","47"].iter().enumerate() {
        let op=tick(&mut s,px,t+i as u64*1000);
        let decision=op.as_ref().map(|o| (o.action,o.level,o.min_entry_spread));
        assert_eq!(decision,match i {
            6=>Some((Action::Open,1,Some(Decimal::from(35)))),
            11=>Some((Action::Open,2,Some(Decimal::from(45)))),
            _=>None,
        });
        if let Some(op)=op { fill(&mut s,op,px); }
        if i<11 {
            assert_eq!(s.time_adds_used,1);
            assert_eq!(s.time_add_lot_ids,owners);
            assert_eq!(s.remaining_time_floor(),Some(Decimal::from(41)));
        } else {
            assert_eq!(s.time_adds_used,0);
            assert!(s.time_add_lot_ids.as_ref().unwrap().is_empty());
        }
        trace.push(serde_json::json!({"reusable_grid":dir,"tick":i,"decision":decision,
            "next":s.next_grid_level(),"timed":s.time_adds_used,"held":s.paired_units()}));
    }
    trace
}

#[test]
fn reused_grid_is_independent_of_higher_time_lot_and_only_new_steps_refresh_quota() {
    for dir in DIRECTIONS {
        assert_eq!(recycled_trace(dir,Mode::Live),recycled_trace(dir,Mode::Paper));
    }
}

#[test]
fn five_active_timed_adds_stay_full_across_a_reused_grid_until_a_new_stage() {
    for dir in DIRECTIONS {
        let mut s=closed_grid(dir,Mode::Paper,false);
        let mut t=NOW;
        for (i,px) in ["31","31.5","32","32.5","33"].iter().enumerate() {
            t+=36_000_000;
            history(&mut s,FLAT,t);
            let op=confirm(&mut s,t,px).unwrap();
            assert_eq!(op.level,20+i);
            fill(&mut s,op,px);
        }
        let owners=s.time_add_lot_ids.clone();
        assert_eq!(owners.as_ref().unwrap().len(),5);
        let old=confirm(&mut s,t+4000,"37").unwrap();
        assert_eq!(old.level,1);
        fill(&mut s,old,"37");
        assert_eq!(s.time_adds_used,5);
        assert_eq!(s.time_add_lot_ids,owners);
        t+=36_000_000;
        history(&mut s,FLAT,t);
        assert!(confirm(&mut s,t,"39").is_none());
        let new=confirm(&mut s,t+4000,"47").unwrap();
        assert_eq!(new.level,2);
        fill(&mut s,new,"47");
        assert_eq!(s.time_adds_used,0);
        assert!(!s.time_add_ready(t+8000));
        assert!(s.time_add_ready(t+7000+14_400_000));
    }
}

#[test]
fn only_a_full_close_frees_the_slot_and_simultaneous_levels_confirm_separately() {
    for dir in DIRECTIONS {
        let mut s=closed_grid(dir,Mode::Paper,true);
        assert_eq!(s.lots[1].units,1000);
        assert!(tick(&mut s,"34",NOW+7000).is_none());
        assert!(confirm(&mut s,NOW+8000,"37").is_none());
        let mut s=closed_grid(dir,Mode::Paper,false);
        let old=confirm(&mut s,NOW+7000,"46").unwrap();
        assert_eq!(old.level,1);
        fill(&mut s,old,"46");
        assert_eq!(confirm(&mut s,NOW+11000,"46").unwrap().level,2);
    }
}

#[tokio::test]
async fn reused_grid_and_pullback_survive_worker_recheck_but_not_a_reprice_or_unsent_restart() {
    use std::sync::{Arc,RwLock,atomic::AtomicU64};
    for (dir, level) in DIRECTIONS.into_iter().flat_map(|dir| [1, pullback::LEVEL].map(|level| (dir,level))) {
        let (mut s,t)=higher_time_lot(dir,Mode::Paper);
        assert!(tick(&mut s,"35.01",t).is_none());
        let op=confirm(&mut s,t+1000,"37").unwrap();
        let (op, now, moved)=if level==1 {
            (op, t+4100, "35.01")
        } else {
            fill(&mut s,op,"37");
            assert!(tick(&mut s,"38",t+5000).is_none());
            (confirm(&mut s,t+6000,"37").unwrap(),t+9100,"37.01")
        };
        assert_eq!(op.level,level);
        let b=books(&s,"37",now);
        let a=accounts(&s,now);
        let shared=Arc::new(RwLock::new(b.clone()));
        let clock=Arc::new(AtomicU64::new(now));
        let workers=[Venue::Lighter,Venue::Entropy].map(|v| {
            let backend=venue::PaperBackend::new(v,s.config.clone(),s.positions[v.index()].clone(),shared.clone())
                .with_orderbook_matching();
            venue::AccountWorker::spawn_replay(v,backend,clock.clone()).unwrap()
        });
        let (mut db,_)=store::Store::offline_replay(&s.config).unwrap();
        let held=s.paired_units();
        let owners=s.time_add_lot_ids.clone();
        s.pending=Some(op.clone());
        strategy::observe_while_halted(&mut s,&b,now).unwrap();
        for restart in [true,false] {
            let mut x:Snapshot=if restart {
                serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap()
            } else {s.clone()};
            let quote=if restart { b.clone() } else { books(&x,moved,now) };
            execution::advance_with_hedge_evidence(&mut x,&mut db,&workers,&quote,now,Some(&a)).await.unwrap();
            assert!(x.pending.is_none() && x.paired_units()==held && x.fills.len()==s.fills.len());
            assert_eq!(x.time_add_lot_ids,owners);
            assert_eq!(x.last_pullback_high,None);
        }
        execution::advance_with_hedge_evidence(&mut s,&mut db,&workers,&b,now,Some(&a)).await.unwrap();
        assert_eq!(s.pending.as_ref().unwrap().first_filled,op.requested_units);
        // Once submitted, reconciliation must finish even if the session ends.
        s=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        execution::advance(&mut s,&mut db,&workers,&b,now).await.unwrap();
        execution::advance(&mut s,&mut db,&workers,&b,now).await.unwrap();
        assert!(s.pending.is_none());
        assert_eq!(s.paired_units(),held+op.requested_units);
        assert_eq!(s.lots.iter().filter(|l|l.level==level).count(),1);
        assert_eq!(s.last_pullback_high,(level==pullback::LEVEL).then(||Decimal::from(38)));
        assert_eq!(s.time_add_lot_ids,owners);
        assert_eq!(s.next_grid_level(),Some(2));
    }
}

#[test]
fn reused_slot_needs_no_dip_but_still_respects_guard_trend_and_three_seconds() {
    for dir in DIRECTIONS {
        let mut s=closed_grid(dir,Mode::Paper,false);
        let t=NOW+7000;
        // The 0.99 decline below also keeps the pullback signal inactive.
        for i in 0..3 { assert!(tick(&mut s,"36",t+i*1000).is_none()); }
        assert!(tick(&mut s,"35.01",t+3000).is_none()); // Guarded spread falls below 35.
        assert_eq!(s.entry_confirmations,[None;2]);
        assert_eq!(s.next_grid_level(),Some(1));
        for i in 4..7 { assert!(tick(&mut s,"37",t+i*1000).is_none()); }
        let mut restarted:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        strategy::clear_decision_confirmation(&mut restarted);
        assert_eq!(confirm(&mut restarted,t+7000,"37").unwrap().level,1);
        let later=t+36_000_000;
        history(&mut s,DOWN,later);
        assert!(confirm(&mut s,later,"37").is_none());
        history(&mut s,UP,later+36_000_000);
        assert_eq!(confirm(&mut s,later+36_000_000,"37").unwrap().level,1);
    }
}

#[test]
fn start_above_closed_step_with_higher_timed_position_no_pullback_or_four_hour_wait() {
    for dir in DIRECTIONS {
        let (mut s,t)=higher_time_lot(dir,Mode::Paper);
        strategy::clear_decision_confirmation(&mut s);
        assert!(!s.time_add_ready(t));
        assert_eq!(s.remaining_time_floor(),Some(Decimal::from(41)));
        let op=confirm(&mut s,t,"37").unwrap();
        assert_eq!((op.level,op.min_entry_spread),(1,Some(Decimal::from(35))));
        fill(&mut s,op,"37");
        assert_eq!(s.time_adds_used,1);
        assert_eq!(s.next_grid_level(),Some(2));
        assert!(confirm(&mut s,t+4000,"37").is_none());
    }
}

pub(crate) fn trace(mode:Mode,dir:Direction)->Vec<serde_json::Value>{
    let mut s=fresh(dir,mode);
    history(&mut s,DOWN,NOW);
    let mut result=Vec::new();
    for (i,p) in ["27","30","30","30","30","21","18","19","19.3","19.3"].into_iter().enumerate(){
        let op=tick(&mut s,p,NOW+i as u64*1000);
        assert_eq!(op.as_ref().map(|o|o.action),match i {4=>Some(Action::Open),9=>Some(Action::Close),_=>None});
        let decision=op.as_ref().map(|o|(o.action,o.level,o.requested_units,o.min_entry_spread,o.profit_slippage_bps));
        if let Some(op)=op {fill(&mut s,op,p);}
        if i == 9 { assert!(s.lots.is_empty()); }
        result.push(serde_json::json!({"direction":dir,"tick":i,"decision":decision,
            "low":s.trailing_lows.values().next(),"held":s.paired_units()}));
    }
    result.extend(recycled_trace(dir,mode));
    result.extend(pullback_tests::trace(dir,mode));
    result
}

#[test]
fn normal_flat_has_no_cooldown_but_requires_new_confirmation_after_restart(){
    let mut s=holding(Direction::LighterShort,WIDE);
    assert!(tick(&mut s,"20",NOW).is_none());
    assert!(tick(&mut s,"21",NOW+1000).is_none());
    let op=tick(&mut s,"21",NOW+2000).unwrap();
    fill(&mut s,op,"21");
    assert!(s.lots.is_empty());
    let mut s:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert_eq!(confirm(&mut s,NOW+3000,"30").unwrap().level,0);
}

#[test]
fn full_new_group_crossing_loss_limit_preempts_grid_in_both_runtimes() {
    for mode in [Mode::Paper, Mode::Live] {
        for dir in DIRECTIONS {
            let mut s = fresh(dir, mode);
            history(&mut s, WIDE, NOW);
            let open = confirm(&mut s, NOW, "30").unwrap();
            let qty = open.requested_units;
            let id = open.id.clone();
            finish(&mut s,open,"30",qty);
            assert_eq!(s.group_stops.get(&id), Some(&false));
            let op = tick(&mut s,"40",NOW+4000).unwrap();
            assert_eq!(op.action, Action::Close);
            assert_eq!(op.close_lot_id, Some(id.clone()));
            assert_eq!(s.group_stops.get(&id), Some(&true));
            assert!(s.loss_stop.is_none() && !s.close_requested);
        }
    }
}
