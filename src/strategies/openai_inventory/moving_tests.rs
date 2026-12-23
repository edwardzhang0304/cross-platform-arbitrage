use super::*;
use crate::openai_inventory::{profit_decay_tests::{accounts, books}, time_quota_tests::finish};

const NOW:u64=1_800_000_000;
const FLAT:[i32;9]=[30;9];
const WIDE:[i32;9]=[20,25,30,25,20,25,30,25,25];
const UP:[i32;9]=[30,31,32,33,34,35,36,35,35];
const DOWN:[i32;9]=[30,28,26,24,22,20,19,20,20];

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
    let qty=op.requested_units;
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

    let mut s=holding(Direction::LighterShort,FLAT);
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
    s.entry_high_water=Some(Decimal::from(54));
    s.time_adds_used=3;
    s.last_open_completed=Some((NOW-10000,Decimal::from(54)));
    assert!(confirm(&mut s,NOW,"54").is_none());
    assert_eq!(s.time_adds_used,3);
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
