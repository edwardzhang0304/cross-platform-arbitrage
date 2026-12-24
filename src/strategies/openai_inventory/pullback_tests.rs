use super::*;
use pullback::LEVEL;

#[test]
fn warm_start_expires_known_peak_to_the_second_but_respects_unmatched_ledger_highs() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        let first=NOW-96*BAR;
        let mut h=Preload::default();
        for i in 0..96 {
            let t=first+i*BAR+1000;
            h.seconds.push((t,books(&s,if i==0 {"48"} else {"30"},t)));
        }
        let prepared=h.prepare(s.config.clone(),NOW).unwrap();
        let mut old:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        old.moving.ranges.iter_mut().find(|v|v.0==first/BAR).unwrap().1[dir.long()]
            .as_mut().unwrap().high=Decimal::from(50);
        let mut archive=Preload::default();
        archive.seconds.push((first+1000,books(&s,"48",first+1000)));
        archive.prepare(old.config.clone(),NOW).unwrap().apply(&mut old,NOW);
        assert!(tick(&mut old,"49",NOW+2000).is_none());
        assert!(old.pullback_peak.is_none());
        prepared.apply(&mut s,NOW);
        assert!(tick(&mut s,"42",NOW).is_none());
        assert!(s.pullback_peak.is_none());
        assert!(tick(&mut s,"43",NOW+1000).is_none());
        assert_eq!(s.pullback_peak.unwrap().spread,Decimal::from(43));
        assert!(!pullback::eligible(&s,NOW+1000+96*BAR,Decimal::from(42)));
    }
}

#[test]
fn a_closed_pullback_stays_consumed_until_the_last_lot_exits() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        assert!(tick(&mut s,"34",NOW).is_none());
        let op=confirm(&mut s,NOW+1000,"33").unwrap();
        assert_eq!(op.level,LEVEL);
        finish(&mut s,op,"33",10_000);
        for (i,p) in ["26","20"].into_iter().enumerate() {
            let t=NOW+5000+i as u64*3000;
            let rebound=if i==0 {"27"} else {"21"};
            assert!(tick(&mut s,p,t).is_none());
            assert!(tick(&mut s,rebound,t+1000).is_none());
            let close=tick(&mut s,rebound,t+2000).unwrap();
            assert_eq!(close.action,Action::Close);
            fill(&mut s,close,rebound);
            assert_eq!(s.lots.len(),1-i);
            assert_eq!(s.last_pullback_high,(i==0).then(||Decimal::from(34)));
        }
        assert!(s.pullback_peak.is_none());
    }
}

pub(super) fn trace(dir: Direction, mode: Mode) -> Vec<serde_json::Value> {
    let mut s = holding(dir, FLAT);
    s.config.mode = mode;
    let mut events = Vec::new();
    for (i, p) in [
        "36","36","36","36","46","46","46","46","45","45","45","45",
        "48","47","47","47","47","50","49","49","49","49",
        "51","50","50","50","50","50","50","50","50",
    ].into_iter().enumerate() {
        let op = tick(&mut s,p,NOW+i as u64*1000);
        let decision = op.as_ref().map(|op| (op.action,op.level,op.pullback_peak,op.requested_units));
        assert_eq!(decision.map(|d| d.1),match i {
            3 => Some(1), 7 => Some(2), 11 | 26 => Some(LEVEL), _ => None
        }, "tick {i}");
        if let Some(op) = op {
            assert_eq!(op.action,Action::Open);
            if op.level == LEVEL {
                assert_eq!(op.min_entry_spread,Some(Decimal::from(5)));
                assert_eq!(op.pullback_peak.unwrap().spread,Decimal::from(if i==11 {46} else {51}));
            }
            fill(&mut s,op,p);
        }
        assert_eq!(s.last_pullback_high,match i {
            0..=10 => None, 11..=25 => Some(Decimal::from(46)), _ => Some(Decimal::from(51))
        });
        assert_eq!(s.time_adds_used,0);
        events.push(serde_json::json!({"pullback":dir,"tick":i,"decision":decision,
            "last":s.last_pullback_high,"held":s.paired_units(),"grid":s.next_grid_level()}));
    }
    assert_eq!(s.next_grid_level(),Some(3));
    assert_eq!(s.lots.iter().filter(|l| l.level==LEVEL).count(),2);
    events
}

#[test]
fn later_high_requires_five_above_matched_peak_in_both_runtimes() {
    for dir in DIRECTIONS {
        assert_eq!(trace(dir,Mode::Live),trace(dir,Mode::Paper));
    }
}

#[test]
fn grid_wins_then_pullback_confirms_from_scratch_after_reconciliation() {
    for dir in DIRECTIONS {
        for status in [Status::Running,Status::Recovering,Status::RecoveringExposure] {
            let mut s=holding(dir,UP);
            assert!(tick(&mut s,"39",NOW).is_none());
            assert!(tick(&mut s,"38",NOW+1000).is_none());
            assert!(tick(&mut s,"38",NOW+2000).is_none());
            let grid=tick(&mut s,"38",NOW+3000).unwrap();
            assert_eq!(grid.level,1);
            s.pending=Some(grid.clone());
            s.status=status;
            for i in 4..=7 {
                let t=NOW+i*1000;
                let b=books(&s,"38",t);
                strategy::observe_while_halted(&mut s,&b,t).unwrap();
                assert_eq!(s.entry_confirmations,[None;2]);
                assert_eq!(s.pullback_peak.unwrap().spread,Decimal::from(39));
            }
            fill(&mut s,grid,"38");
            assert!(!s.time_add_ready(NOW+8000));
            let op=confirm(&mut s,NOW+8000,"38").unwrap();
            assert_eq!(op.level,LEVEL);
            finish(&mut s,op,"38",10_000);
            assert_eq!(s.last_pullback_high,Some(Decimal::from(39)));
            assert_eq!(s.next_grid_level(),Some(2));
            assert_eq!(s.time_adds_used,0);
        }
    }
}

#[test]
fn full_time_quota_and_highest_lot_do_not_block_drop_or_consume_slots() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        s.time_adds_used=5;
        let owners=s.time_add_lot_ids.clone();
        assert!(tick(&mut s,"34",NOW).is_none());
        for (i,px) in ["33","33","33.01","33.5","33","33","34.5","33.5","31","30"].iter().enumerate() {
            assert!(tick(&mut s,px,NOW+1000+i as u64*1000).is_none());
        }
        let op=tick(&mut s,"28",NOW+11000).unwrap();
        assert_eq!(op.level,LEVEL);
        assert_eq!(op.pullback_peak.unwrap().spread,Decimal::new(345,1));
        assert_eq!(s.remaining_time_floor(),Some(Decimal::from(30)));
        finish(&mut s,op,"28",0);
        assert_eq!(s.last_pullback_high,None);
        let retry=confirm(&mut s,NOW+12000,"28").unwrap();
        assert_eq!(retry.level,LEVEL);
        fill(&mut s,retry,"28");
        assert_eq!(s.time_adds_used,5);
        assert_eq!(s.time_add_lot_ids,owners);
        assert_eq!(s.next_grid_level(),Some(1));
        assert_eq!(s.last_pullback_high,Some(Decimal::new(345,1)));
    }
}

#[test]
fn restart_never_replays_old_high_or_forgets_a_paired_fill() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,FLAT);
        s.last_open_completed=Some((NOW-10_000,Decimal::from(30)));
        assert!(tick(&mut s,"33",NOW).is_none());
        let mut cold:Snapshot=serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(cold.pullback_peak.is_none());
        assert!(confirm(&mut cold,NOW+1000,"32").is_none());
        assert!(tick(&mut cold,"34",NOW+5000).is_none());
        let op=confirm(&mut cold,NOW+6000,"33").unwrap();
        assert_eq!(op.level,LEVEL);
        fill(&mut cold,op,"33");
        let mut warm:Snapshot=serde_json::from_slice(&serde_json::to_vec(&cold).unwrap()).unwrap();
        assert_eq!(warm.last_pullback_high,Some(Decimal::from(34)));
        assert!(tick(&mut warm,"38.99",NOW+10000).is_none());
        assert!(warm.pullback_peak.is_none());
        assert!(tick(&mut warm,"39",NOW+11000).is_none());
        assert_eq!(warm.pullback_peak.unwrap().spread,Decimal::from(39));
    }
}

#[test]
fn downtrend_pause_incomplete_history_and_protected_floor_block_pullbacks() {
    for dir in DIRECTIONS {
        let mut s=holding(dir,DOWN);
        assert!(tick(&mut s,"38",NOW).is_none());
        assert!(confirm(&mut s,NOW+1000,"37").is_none());
        assert!(s.pullback_peak.is_none());
        let mut s=holding(dir,FLAT);
        assert!(tick(&mut s,"34",NOW).is_none());
        assert!(s.pullback_peak.is_some());
        assert_eq!(candidate(&s,NOW+1000,dir,Decimal::from(6),Decimal::new(499,2)),None);
        let mut paused=s.clone();
        paused.paused=true;
        assert!(confirm(&mut paused,NOW+1000,"32").is_none());
        s.moving.ranges.clear();
        s.last_open_completed=Some((NOW,Decimal::from(30)));
        assert!(confirm(&mut s,NOW+1000,"32").is_none());
        assert!(s.pullback_peak.is_none());
    }
}
