use super::*;
use crate::openai_inventory::{profit_decay_tests::{accounts, books}, time_quota_tests::finish};

const NOW:u64=1_800_000_000;
const FLAT:[i32;5]=[30;5];
const UP:[i32;5]=[30,33,34,36,35];
const DOWN:[i32;5]=[40,38,36,34,35];

fn history(s:&mut Snapshot, endpoints:[i32;5], now:u64) {
    for i in 0..=48 {
        let t=now-(49-i)*BAR;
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
    s.instance_id="fixture-48".into();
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
    let qty=op.requested_units;
    finish(s,op,p,qty);
}

fn pullback(s:&mut Snapshot,t:u64,peak:&str,p:&str)->Option<Operation>{
    assert!(tick(s,peak,t).is_none());
    for i in 1..=5 { assert!(tick(s,p,t+i*1000).is_none()); }
    tick(s,p,t+6000)
}

fn holding(dir:Direction, endpoints:[i32;5])->Snapshot{
    let mut s=fresh(dir,Mode::Paper);
    let start=NOW-18_000_000;
    history(&mut s,FLAT,start);
    let op=pullback(&mut s,start,"31","30").expect("first");
    assert_eq!(op.level,0);
    fill(&mut s,op,"30");
    history(&mut s,endpoints,NOW);
    s
}

#[test]
fn hourly_trend_is_directional_and_needs_closed_candles() {
    for dir in [Direction::LighterLong,Direction::LighterShort] {
        for (values,expected) in [(UP,Trend::Rising),(DOWN,Trend::Falling),
            ([30,31,32,33,34],Trend::Sideways),([32,38,37,39,38],Trend::Sideways)] {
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
fn pullback_needs_five_seconds_and_fresh_evidence_after_a_gap() {
    let mut s=fresh(Direction::LighterShort,Mode::Paper);
    history(&mut s,FLAT,NOW);
    for t in 0..10 { assert!(tick(&mut s,"33",NOW+t*1000).is_none()); }
    for t in [10,11,12,16,17,18,19,20] {assert!(tick(&mut s,"32",NOW+t*1000).is_none());}
    assert!(tick(&mut s,"32",NOW+21_000).is_some());
    let mut s=fresh(Direction::LighterShort,Mode::Paper);
    history(&mut s,FLAT,NOW);
    assert!(pullback(&mut s,NOW+86_400_000,"36","34").is_none());
    assert!(!progress(&s,NOW+86_406_000).ready);
    assert!(s.moving.trend(NOW+86_406_000,s.direction).is_none());
}

#[test]
fn directional_priority_timed_floor_and_quota() {
    for dir in [Direction::LighterLong,Direction::LighterShort] {
        let mut s=holding(dir,UP);
        assert_eq!(pullback(&mut s,NOW,"38","37").unwrap().level,1);
        let mut s=holding(dir,UP);
        assert!(pullback(&mut s,NOW,"35","33").is_none());
        let mut s=holding(dir,DOWN);
        assert!(pullback(&mut s,NOW,"38","37").is_none());
        let mut s=holding(dir,FLAT);
        let mut limited=s.clone();
        limited.time_adds_used=5;
        assert!(pullback(&mut limited,NOW,"33","32").is_none());
        let mut early=s.clone();
        early.last_open_completed=Some((NOW-10_000,Decimal::from(30)));
        assert!(pullback(&mut early,NOW,"33","32").is_none());
        assert!(pullback(&mut s,NOW,"32","29").is_none());
        let op=pullback(&mut s,NOW+8000,"33","32").unwrap();
        assert_eq!(op.level,20);
        fill(&mut s,op,"32");
        assert_eq!(s.time_adds_used,1);
    }
}

#[test]
fn independent_range_respects_room_and_does_not_spend_time_quota() {
    let mut s=holding(Direction::LighterShort,FLAT);
    s.entry_high_water=Some(Decimal::from(54));
    s.time_adds_used=3;
    s.last_open_completed=Some((NOW-10000,Decimal::from(54)));
    let mut no_room=s.clone();
    no_room.moving.windows[s.direction.long()].lows.clear();
    assert!(pullback(&mut no_room,NOW,"55","54").is_none());
    let op=pullback(&mut s,NOW,"55","54").unwrap();
    assert_eq!(op.level,ZONE);
    fill(&mut s,op,"54");
    assert_eq!(s.time_adds_used,3);
    assert_eq!(s.lots.len(),2);
    assert!(s.moving.windows.iter().all(|w|w.highs.is_empty()));
    assert!(tick(&mut s,"44",NOW+7000).is_none());
    assert!(tick(&mut s,"45",NOW+8000).is_none());
    let op=tick(&mut s,"45",NOW+9000).unwrap();
    assert_eq!(op.action,Action::Close);
    fill(&mut s,op,"45");
    // The first legal 150U slice leaves a tradable remainder at these prices.
    assert_eq!(s.lots.len(),2);
    assert!(s.moving.replacements.is_empty());
    assert!(tick(&mut s,"45",NOW+10000).is_none());
    let op=tick(&mut s,"45",NOW+11000).unwrap();
    fill(&mut s,op,"45");
    assert_eq!(s.lots.len(),1);
    assert_eq!(s.moving.flat_until_ms,0);
    assert_eq!(s.moving.replacements,vec![Decimal::from(54)]);
    let op=pullback(&mut s,NOW+12000,"56","55").unwrap();
    assert_eq!(op.level,REOPEN);
    fill(&mut s,op,"55");
    assert!(s.moving.replacements.is_empty());
}

#[test]
fn a_normal_grid_close_does_not_issue_a_range_ticket() {
    let mut s=holding(Direction::LighterShort,FLAT);
    let op=pullback(&mut s,NOW,"39","38").unwrap();
    assert_eq!(op.level,1);
    fill(&mut s,op,"38");
    assert!(tick(&mut s,"28",NOW+7000).is_none());
    assert!(tick(&mut s,"29",NOW+8000).is_none());
    let op=tick(&mut s,"29",NOW+9000).unwrap();
    fill(&mut s,op,"29");
    assert_eq!(s.lots.len(),1);
    assert!(s.moving.replacements.is_empty());
    assert!(pullback(&mut s,NOW+10000,"34","33").is_none());
}

pub(crate) fn trace(mode:Mode,dir:Direction)->Vec<serde_json::Value>{
    let mut s=fresh(dir,mode);
    history(&mut s,DOWN,NOW);
    let mut result=Vec::new();
    for (i,p) in ["38","37","37","37","37","37","37","26","27","27"].into_iter().enumerate(){
        let op=tick(&mut s,p,NOW+i as u64*1000);
        assert_eq!(op.as_ref().map(|o|o.action),match i {6=>Some(Action::Open),9=>Some(Action::Close),_=>None});
        let decision=op.as_ref().map(|o|(o.action,o.level,o.requested_units,o.min_entry_spread,o.profit_slippage_bps));
        if let Some(op)=op {fill(&mut s,op,p);}
        if i == 9 {
            assert!(s.lots.is_empty());
            assert_eq!(s.moving.flat_until_ms,NOW+9000+FLAT_WAIT);
        }
        result.push(serde_json::json!({"direction":dir,"tick":i,"decision":decision,
            "low":s.trailing_lows.values().next(),"flat_until":s.moving.flat_until_ms,"held":s.paired_units()}));
    }
    result
}

#[test]
fn cooldown_survives_restart_and_starts_only_after_last_paired_fill(){
    let mut s=holding(Direction::LighterShort,FLAT);
    assert!(tick(&mut s,"20",NOW).is_none());
    assert!(tick(&mut s,"21",NOW+1000).is_none());
    let op=tick(&mut s,"21",NOW+2000).unwrap();
    assert_eq!(s.moving.flat_until_ms,0);
    fill(&mut s,op,"21");
    let mut s:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    let flat=NOW+2000;
    assert_eq!(s.moving.flat_until_ms,flat+FLAT_WAIT);
    for delta in [BAR,2*BAR,FLAT_WAIT-10_000] {assert!(tick(&mut s,"33",flat+delta).is_none());}
    for i in 1..=9 {assert!(tick(&mut s,"32",flat+FLAT_WAIT-10_000+i*1000).is_none());}
    for i in 0..5 {assert!(tick(&mut s,"32",flat+FLAT_WAIT+i*1000).is_none());}
    assert_eq!(tick(&mut s,"32",flat+FLAT_WAIT+5000).unwrap().level,0);
}
