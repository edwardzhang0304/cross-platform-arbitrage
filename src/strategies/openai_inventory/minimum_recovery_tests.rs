use super::*;

pub(crate) fn minimum_close_fixture(now:u64)->Snapshot {
    let mut c=crate::profiles::paper_config(MarketPair::Openai).unwrap();
    c.grid_spacing=GridSpacing::Fixed;
    c.accumulation.as_mut().unwrap().interval_ms=3_600_000;
    let mut s=Snapshot::new(c).unwrap();
    s.direction=Direction::LighterShort;
    s.status=Status::NeedsAttention;
    s.reason=RESIDUAL_HALT.into();
    s.stop_requested=true;
    s.paused=true;
    s.consecutive_rollbacks=1;
    s.opened_groups=2;
    for (level,units) in [1000,70].into_iter().enumerate() {
        let id=format!("held-{level}");
        for (venue,price,leg) in [(Venue::Lighter,1455,"hedge"),(Venue::Entropy,1400,"first")] {
            s.record_fill(&Fill{id:format!("{id}-{leg}"),order_id:format!("{id}-v2-{leg}"),
                venue,side:s.direction.open_side(venue),units,price:Decimal::from(price),
                fee:Decimal::ZERO,time_ms:now-20_000},None).unwrap();
        }
        s.lots.push(Lot{id,level,units,entry_spread:Decimal::from(55),
            entry_net_spread:Some(Decimal::from(55)),opened_ms:now-20_000});
    }
    let mut p: Operation=serde_json::from_value(serde_json::json!({
        "id":"synthetic-exit","action":"close","level":1,"requested_units":70,
        "close_lot_id":"held-1","close_allocations":[{"lot_id":"held-1","units":70}],
        "created_ms":now-10_000,"first":null,"hedge":null,"repair":null,
        "first_terminal":true,"hedge_terminal":true,"repair_terminal":true,
        "first_filled":70,"hedge_filled":0,"repair_filled":0,"first_value":"101640",
        "hedge_value":"0","failed":true,"first_venue":"lighter","recovery_slippage_bps":2,
        "repair_retry_after_ms":now,"recovery_wait_reason":"Order must have minimum value of $10."
    })).unwrap();
    let request=|leg:&str,venue,price:i64| OrderRequest{
        id:format!("synthetic-exit-v2-{leg}"),venue,side:s.direction.side(venue,Action::Close),
        units:70,limit:Decimal::from(price),arrival_mid:None,reduce_only:true,
        created_ms:now-9_000,expires_ms:now-4000,signed_expires_ms:None};
    p.first=Some(request("first",Venue::Lighter,1453));
    p.hedge=Some(request("hedge",Venue::Entropy,1415));
    p.repair=Some(request("repair",Venue::Entropy,1415));
    s.record_fill(&Fill{id:"synthetic-close-fill".into(),order_id:p.first.as_ref().unwrap().id.clone(),
        venue:Venue::Lighter,side:Side::Buy,units:70,price:Decimal::from(1452),
        fee:Decimal::ZERO,time_ms:now-8500},None).unwrap();
    s.pending=Some(p);
    s
}

fn evidence(s:&Snapshot,now:u64)->[AccountEvidence;2] {
    [Venue::Lighter,Venue::Entropy].map(|venue|AccountEvidence {
        venue,account:if venue==Venue::Lighter {s.config.lighter_account.clone()} else {s.config.entropy_account.clone()},
        observed_ms:now,position_units:s.positions[venue.index()].units,free_margin:Decimal::from(50),
        equity:Decimal::from(100),leverage:3,isolated:true,open_orders:0,authenticated:true,
        entry_margin:None,liquidation_price:None})
}

fn quotes(now:u64,bid:i64)->[Book;2] {
    [1453,bid].map(|p|Book{bids:vec![Level{price:Decimal::from(p),units:2000}],
        asks:vec![Level{price:Decimal::from(p+1),units:2000}],received_ms:now,connected:true})
}

#[test]
fn old_close_waits_locally_then_completes_only_the_confirmed_gap() {
    let now=100_000;
    let mut s=minimum_close_fixture(now);
    assert!(minimum_close_resume_eligible(&s));
    s.deferred_rules_recovery=true;
    let a=evidence(&s,now);
    let before=serde_json::to_value(&s).unwrap();
    for bid in [1376,1415,1428] {
        let b=quotes(now,bid);
        assert!(!repair_ready(&s,&b,now));
        assert!(!resume_protected_repair(&mut s,&a,&b,now).unwrap());
    }
    // 1429 * .9997 rounds UP to 1428.6 on this protected sell.
    assert!(repair_ready(&s,&quotes(now,1429),now));
    let b=quotes(now,1430);
    let mut thin=b.clone();thin[1].bids[0].units=60;
    assert!(!repair_ready(&s,&thin,now));
    assert!(!repair_ready(&s,&b,now+10_000));
    assert_eq!(before,serde_json::to_value(&s).unwrap());
    assert!(resume_protected_repair(&mut s,&a,&b,now).unwrap());
    let r=request(&s,&b,Venue::Entropy,Side::Sell,70,true,"repair",now).unwrap();
    assert!(r.reduce_only && r.units==70 && r.id=="synthetic-exit-v2-repair-1");
    s.pending.as_mut().unwrap().repair=Some(r.clone());
    let result=||OrderResult{rejection:None,exchange_created_ms:None,terminal:true,reason:"matched".into(),
        fills:vec![Fill{id:"synthetic-entropy-sell".into(),order_id:r.id.clone(),venue:r.venue,side:r.side,
            units:r.units,price:Decimal::from(1430),fee:Decimal::ZERO,time_ms:now}]};
    apply(&mut s,2,&r,result()).unwrap();
    apply(&mut s,2,&r,result()).unwrap();
    s.finish_operation(now+1).unwrap();
    assert!(s.pending.is_none() && s.paused && s.stop_requested && s.status==Status::Stopped);
    assert_eq!(s.lots.len(),1);
    assert_eq!(s.lots[0].id,"held-0");
    assert_eq!((s.positions[0].units,s.positions[1].units),(-1000,1000));
}

#[test]
fn minimum_retry_rejects_unverified_accounts_and_unknown_requests() {
    let now=100_000;
    let s=minimum_close_fixture(now);
    let b=quotes(now,1430);
    for i in 0..2 {
        for case in 0..6 {
            let mut a=evidence(&s,now);
            match case {
                0=>a[i].open_orders=1,1=>a[i].authenticated=false,2=>a[i].position_units+=10,
                3=>a[i].observed_ms=1,4=>a[i].observed_ms=now+1,_=>a[i].account.push('x'),
            }
            let mut copy=s.clone();
            assert!(resume_protected_repair(&mut copy,&a,&b,now).is_err());
            assert_eq!(serde_json::to_value(copy).unwrap(),serde_json::to_value(&s).unwrap());
        }
    }
    let mut unknown=s.clone();unknown.pending.as_mut().unwrap().repair_terminal=false;
    assert!(!repair_ready(&unknown,&b,now) && !minimum_close_resume_eligible(&unknown));
    let mut unexplained=s.clone();
    unexplained.pending.as_mut().unwrap().repair.as_mut().unwrap().limit=Decimal::from(1500);
    assert!(!repair_ready(&unexplained,&b,now) && !minimum_close_resume_eligible(&unexplained));
    let mut unrelated=s.clone();
    unrelated.pending.as_mut().unwrap().first_value+=Decimal::ONE;
    assert!(!minimum_close_resume_eligible(&unrelated));
}

#[test]
fn close_repair_never_rounds_up_or_splits_off_untradeable_tail() {
    let s=minimum_close_fixture(100_000);
    let slice=|qty,depth|minimum_close::close_slice(&s,Side::Sell,qty,depth,Decimal::from(1400));
    assert_eq!(slice(70,70).unwrap_err().to_string(),minimum_close::WAIT);
    assert!(slice(140,90).is_err());
    assert_eq!(slice(180,150).unwrap(),100);
    assert_eq!(slice(1070,1050).unwrap(),1050);
}

#[tokio::test]
async fn deferred_order_reopens_original_ledger_and_sends_only_verified_reduction() {
    use std::sync::{Arc,RwLock,atomic::AtomicU64};
    let now=100_000;
    let s=minimum_close_fixture(now);
    let dir=std::env::temp_dir().join(format!("minimum-replay-{}",uuid::Uuid::new_v4()));
    let path=dir.join("ledger.sqlite");
    let (mut db,_)=Store::open(&path,&s.config).unwrap();
    db.commit(&s,now,"synthetic-stop").unwrap();
    drop(db);
    let cfg=rules_upgrade::prepare_for_load(&path,&s.config).unwrap();
    assert_eq!(cfg,s.config);
    let (mut db,mut s)=Store::open(&path,&cfg).unwrap();
    let b=quotes(now,1430);
    let clock=Arc::new(AtomicU64::new(now));
    let shared=Arc::new(RwLock::new(b.clone()));
    let workers=[Venue::Lighter,Venue::Entropy].map(|v|{
        let backend=venue::PaperBackend::new(v,cfg.clone(),s.positions[v.index()].clone(),shared.clone());
        venue::AccountWorker::spawn_replay(v,backend,clock.clone()).unwrap()
    });
    assert!(s.deferred_rules_recovery && s.status==Status::Recovering);
    advance(&mut s,&mut db,&workers,&b,now).await.unwrap();
    assert!(s.status==Status::NeedsAttention && repair_ready(&s,&b,now));
    let accounts=[workers[0].account().await.unwrap(),workers[1].account().await.unwrap()];
    assert!(resume_protected_repair(&mut s,&accounts,&b,now).unwrap());
    let mut interrupted=s.clone();
    let (mut scratch,_)=Store::offline_replay(&cfg).unwrap();
    advance(&mut interrupted,&mut scratch,&workers,&b,now).await.unwrap();
    assert!(interrupted.pending.as_ref().unwrap().repair.is_none());
    assert_eq!(workers[1].account().await.unwrap().position_units,1070);
    advance_with_hedge_evidence(&mut s,&mut db,&workers,&b,now,Some(&accounts)).await.unwrap();
    assert_eq!(s.pending.as_ref().unwrap().repair_filled,70);
    drop(db);
    assert_eq!(rules_upgrade::prepare_for_load(&path,&cfg).unwrap(),cfg);
    let (mut db,mut s)=Store::open(&path,&cfg).unwrap();
    advance(&mut s,&mut db,&workers,&b,now).await.unwrap();
    assert!(s.status==Status::Stopped && s.pending.is_none() && s.paused);
    assert_eq!(s.paired_units(),1000);
    assert_eq!(workers[0].account().await.unwrap().position_units,-1000);
    assert_eq!(workers[1].account().await.unwrap().position_units,1000);
    drop(db);
    let desired=rules_upgrade::prepare_for_load(&path,&cfg).unwrap();
    assert_eq!(desired.grid_spacing,GridSpacing::CappedDoubling);
    assert_eq!(desired.accumulation.unwrap().interval_ms,14_400_000);
    std::fs::remove_dir_all(dir).unwrap();
}
