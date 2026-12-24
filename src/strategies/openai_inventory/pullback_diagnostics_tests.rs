//! Synthetic service samples. The projection reads but cannot mutate a Snapshot.
use super::*;
use crate::openai_inventory::service::pullback_diagnostics::{observe,Report};
use serde_json::{Value,json};

fn inspect(r: &mut Option<Report>, s: &Snapshot, books: &[Book;2], t: u64) -> Value {
    let before=serde_json::to_value(s).unwrap();
    observe(r,s,books,t,None);
    assert_eq!(before,serde_json::to_value(s).unwrap());
    assert!(before.get("pullback_diagnostics").is_none());
    serde_json::to_value(r).unwrap()
}

fn step(r:&mut Option<Report>,s:&mut Snapshot,t:u64,p:&str) -> Value {
    let op=tick(s,p,t);
    s.pending=op;
    inspect(r,s,&books(s,p,t),t)
}

#[test]
fn actual_decision_clock_not_poll_time_and_recent_interruption() {
    for dir in DIRECTIONS {
        let mut r=None;
        let mut s=holding(dir,FLAT);
        s.last_open_completed=Some((NOW-1000,Decimal::from(30)));
        let initial=step(&mut r,&mut s,NOW,"30");
        assert_eq!(initial["current"]["reason_code"],"new_high");
        assert_eq!(initial["current"]["peak"],Value::Null);
        let first=step(&mut r,&mut s,NOW+1000,"34");
        assert_eq!(first["current"]["high_8h"],"34");
        assert_eq!(first["current"]["reason_code"],"drop_short");
        let started=step(&mut r,&mut s,NOW+2000,"33");
        let c=&started["current"];
        assert_eq!(c["peak"],"34");
        assert_eq!(c["peak_at_ms"],NOW+1000);
        assert_eq!(c["direction"],json!(dir));
        assert_eq!(c["trend"],"sideways");
        assert_eq!(c["spread"],"33");
        assert_eq!(c["pullback"],"1");
        assert_eq!(c["confirmation_started_ms"],NOW+2000);
        assert_eq!(c["confirmed_ms"],0);
        assert_eq!(c["required_ms"],3000);
        assert_eq!(c["reason_code"],"confirming");
        let second=step(&mut r,&mut s,NOW+3000,"33");
        assert_eq!(second["current"]["confirmed_ms"],1000);
        let cached=inspect(&mut r,&s,&books(&s,"33.9",NOW+3900),NOW+3900);
        assert_eq!(cached["current"]["reason_code"],"awaiting_sample");
        assert_eq!(cached["current"]["confirmed_ms"],1000);
        let lost=step(&mut r,&mut s,NOW+4000,"33.2");
        assert_eq!(lost["current"]["confirmed_ms"],0);
        assert_eq!(lost["last_interruption"]["reason_code"],"drop_short");
        assert_eq!(lost["last_interruption"]["pullback"],"0.8");
        assert_eq!(lost["last_interruption"]["confirmed_ms"],1000);
        assert_eq!(lost["last_interruption"]["at_ms"],NOW+4000);
        let next=step(&mut r,&mut s,NOW+5000,"33");
        assert_eq!(next["last_interruption"],lost["last_interruption"]);
        let reset=step(&mut r,&mut s,NOW+8000,"33");
        assert_eq!(reset["current"]["confirmed_ms"],0);
        assert_eq!(reset["last_interruption"]["reason_code"],"confirmation_gap");
        let replaced=step(&mut r,&mut s,NOW+9000,"34.5");
        assert_eq!(replaced["last_interruption"]["peak"],"34");
        assert_eq!(replaced["last_interruption"]["high_8h"],"34.5");
        assert_eq!(replaced["last_interruption"]["reason_code"],"peak_changed");
        assert_eq!(replaced["current"]["peak"],"34.5");
    }
}

#[test]
fn distinguish_priority_pending_pair_and_discarded_intent() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        let mut r=None;
        for i in 0..4 {
            let x=step(&mut r,&mut s,NOW+i*1000,if i==0 {"39"} else {"38"});
            assert_eq!(x["current"]["reason_code"],"grid_priority");
            assert_eq!(x["current"]["confirmed_ms"],0);
            assert!(x["last_confirmed"].is_null());
        }
        let grid=s.pending.take().unwrap();
        fill(&mut s,grid,"38");
        for i in 4..=7 {
            let x=step(&mut r,&mut s,NOW+i*1000,"38");
            assert_eq!(x["current"]["confirmed_ms"],(i-4)*1000);
            assert!(x["last_interruption"].is_null());
        }
        let mut discarded=s.clone();
        discarded.pending=None;
        discarded.reason="unsent entry expired; waiting for two fresh signals".into();
        let failed=inspect(&mut r.clone(),&discarded,&books(&s,"38",NOW+7100),NOW+7100);
        assert_eq!(failed["last_confirmed"]["reason_code"],"recheck_failed");
        let pending=inspect(&mut r,&s,&books(&s,"37",NOW+7200),NOW+7200);
        assert_eq!(pending["last_confirmed"]["reason_code"],"order_pending");
        assert_eq!(pending["last_confirmed"]["spread"],"38");
        assert_eq!(pending["last_confirmed"]["confirmation_started_ms"],NOW+4000);
        assert_eq!(pending["last_confirmed"]["confirmed_ms"],3000);
        let op=s.pending.take().unwrap();
        fill(&mut s,op,"38");
        let done=step(&mut r,&mut s,NOW+8000,"38");
        assert_eq!(done["last_confirmed"]["reason_code"],"matched");
        assert_eq!(done["current"]["last_filled_peak"],"39");
        assert_eq!(done["current"]["next_peak_min"],"44");
        assert_eq!(done["current"]["reason_code"],"next_peak");
        let mut cold=None;
        let loaded:Snapshot=serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        let x=inspect(&mut cold,&loaded,&books(&loaded,"38",NOW+9000),NOW+9000);
        assert_eq!(x["current"]["last_filled_peak"],"39");
        assert!(x["last_confirmed"].is_null());
    }
}

#[test]
fn one_group_depth_slippage_stale_and_safety_are_distinct_and_redacted() {
    let mut r=None;
    let mut s=holding(Direction::LighterShort,FLAT);
    for (i,p) in ["34","33","33"].into_iter().enumerate() {
        step(&mut r,&mut s,NOW+1000*i as u64,p);
    }
    let t=NOW+3000;
    let mut b=books(&s,"33",t);
    b[s.direction.long()].asks[0].units=10;
    s.funding_synced_ms=t;
    let a=accounts(&s,t);
    assert!(strategy::evaluate(&mut s,&b,&a,t).unwrap().is_none());
    let x=inspect(&mut r,&s,&b,t);
    assert_eq!(x["current"]["reason_code"],"depth");
    assert!(x["current"]["spread"].is_null());
    assert_eq!(x["last_interruption"]["confirmed_ms"],1000);
    assert_eq!(x["last_interruption"]["reason_code"],"depth");
    b[s.direction.long()].asks.push(Level{price:Decimal::from(102),units:1_000_000});
    assert_eq!(inspect(&mut r,&s,&b,t)["current"]["reason_code"],"slippage");
    assert_eq!(inspect(&mut r,&s,&b,t+5000)["current"]["reason_code"],"quote_invalid");
    let b=books(&s,"33",t);
    s.automatic_entry_pause=None;
    s.config.lighter_account="private-account".into();
    let err=anyhow::anyhow!("secret-verifier");
    observe(&mut r,&s,&b,t,Some(&err));
    let output=serde_json::to_string(&r).unwrap();
    assert!(output.contains("check_failed"));
    assert!(!output.contains("secret-verifier") && !output.contains("private-account"));
    s.funding_synced_ms=0;
    assert_eq!(inspect(&mut r,&s,&b,t)["current"]["reason_code"],"funding_stale");
    s.paused=true;
    assert_eq!(inspect(&mut r,&s,&b,t)["current"]["reason_code"],"paused");
    s.config.moving_spread=false;
    assert!(inspect(&mut r,&s,&b,t).is_null());
}

#[test]
fn only_open_orders_are_pullback_confirmations_and_downtrend_is_explicit() {
    let mut r=None;
    let mut s=holding(Direction::LighterShort,DOWN);
    let x=step(&mut r,&mut s,NOW,"32");
    assert_eq!(x["current"]["reason_code"],"falling");
    let mut s=holding(Direction::LighterShort,FLAT);
    let op=confirm(&mut s,NOW,"34").unwrap();
    assert_eq!(op.level,20);
    fill(&mut s,op,"34");
    let t=NOW+4000;
    let _=step(&mut r,&mut s,t,"26");
    let _=step(&mut r,&mut s,t+1000,"27");
    let mut close=tick(&mut s,"27",t+2000).unwrap();
    assert_eq!(close.action,Action::Close);
    close.level=pullback::LEVEL;
    s.pending=Some(close);
    let x=inspect(&mut r,&s,&books(&s,"27",t+2000),t+2000);
    assert_eq!(x["current"]["reason_code"],"exit_priority");
    assert!(x["last_confirmed"].is_null());
}
