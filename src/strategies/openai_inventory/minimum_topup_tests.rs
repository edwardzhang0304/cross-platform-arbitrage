use super::*;
use std::sync::{Arc, Mutex};
use venue::{VenueBackend, BoxFuture};
const T:u64=100_000;

fn books(t:u64,bid:i64)->[Book;2]{
    [1410,bid].map(|p|Book{bids:vec![Level{price:p.into(),units:30_000}],
        asks:vec![Level{price:(p+1).into(),units:30_000}],received_ms:t,connected:true})
}
fn accounts(s:&Snapshot,t:u64)->[AccountEvidence;2]{
    [Venue::Lighter,E].map(|v|AccountEvidence{venue:v,
        account:if v==E {s.config.entropy_account.clone()}else{s.config.lighter_account.clone()},
        observed_ms:t,position_units:s.positions[v.index()].units,free_margin:350.into(),
        equity:1000.into(),leverage:3,isolated:true,authenticated:true,open_orders:0,
        liquidation_price:None,entry_margin:None})
}
fn result(r:&OrderRequest,units:i64,terminal:bool)->OrderResult{
    OrderResult{terminal,rejection:None,exchange_created_ms:None,reason:"test".into(),
        fills:if units==0 {vec![]}else{vec![Fill{id:format!("fill-{}",r.id),order_id:r.id.clone(),
            venue:E,side:r.side,units,price:r.limit,fee:Decimal::new(5,3),time_ms:r.created_ms}]}}
}
fn fixture()->(Store,Snapshot){
    let mut s=minimum_close_fixture(T);
    s.funding_synced_ms=T;
    (Store::offline_replay(&s.config).unwrap().0,s)
}
fn send(s:&mut Snapshot,db:&mut Store,t:u64)->OrderRequest{
    reserve(s,db,&accounts(s,t),&books(t,1354),t).unwrap()
}

#[test]
fn minimum_topup_gates_before_any_risk(){
    let (mut db,mut s)=fixture();
    let b=books(T,1354);
    assert!(candidate(&s,&b,T));
    let r=plan(&s,&b,T).unwrap();
    assert_eq!((r.side,r.units,r.reduce_only),(Side::Buy,80,false));
    let mut stale=s.clone();stale.funding_synced_ms=0;
    assert!(reserve(&mut stale,&mut db,&accounts(&s,T),&b,T).is_err());
    let mut multi=b.clone();
    multi[1].asks[0].units=10;
    multi[1].asks.push(Level{price:Decimal::new(13556,1),units:70});
    assert_eq!(plan(&s,&multi,T).unwrap().limit,Decimal::new(13556,1));
    multi[1].asks[1].price=1356.into();
    assert!(plan(&s,&multi,T).is_err());
    assert!(!candidate(&s,&books(T,1430),T));
    assert!(repair_ready(&s,&books(T,1430),T));
    for mutate in [
        (|a:&mut [AccountEvidence;2]|a[0].position_units-=1) as fn(&mut [AccountEvidence;2]),
        |a|a[1].authenticated=false, |a|a[0].observed_ms=1, |a|a[1].open_orders=1,
        |a|a[1].leverage=5,|a|a[1].isolated=false,|a|a[1].free_margin=0.into(),
        |a|a[1].account="wrong account".into(),|a|a[1].liquidation_price=Some(1349.into())]{
        let mut a=accounts(&s,T);mutate(&mut a);
        assert!(reserve(&mut s,&mut db,&a,&b,T).is_err());
        assert!(!active(&s));
    }
    for change in [
        (|x:&mut Snapshot|x.pending.as_mut().unwrap().hedge_terminal=false) as fn(&mut Snapshot),
        |x|x.pending.as_mut().unwrap().repair_terminal=false, |x|x.pending.as_mut().unwrap().first_terminal=false,
        |x|x.pending.as_mut().unwrap().first_value+=Decimal::ONE,
        |x|x.pending.as_mut().unwrap().close_allocations.clear(),|x|x.positions[0].units-=10,
        |x|x.pending.as_mut().unwrap().recovery_wait_reason="insufficient depth".into(),
        |x|x.stop_after_close=true,|x|x.close_requested=true,|x|x.config.auto_neutralize=false,
        |x|x.config.max_notional_per_venue=145.into(),|x|x.pending.as_mut().unwrap().action=Action::Open,
        |x|x.loss_stop=Some(LossStop{at_ms:T,net_pnl:(-33).into()})]{
        let mut x=s.clone();change(&mut x);
        assert!(plan(&x,&b,T).is_err());
    }
    let mut thin=b.clone();thin[1].bids[0].units=140;
    assert!(plan(&s,&thin,T).is_err());
    thin=b.clone();thin[1].asks[0].units=70;
    assert!(plan(&s,&thin,T).is_err());
    assert!(plan(&s,&b,T+60_000).is_err());
}

#[test]
fn minimum_zero_retry_is_paced_and_returns_to_direct_reduction_if_possible(){
    let (mut db,mut s)=fixture();
    for n in 1..=4 {
        let t=T+(n-1)*3000;
        let r=send(&mut s,&mut db,t);
        assert!(r.id.ends_with(&format!("min-add-{n}")));
        assert!(!repair_ready(&s,&books(t,1500),t));
        assert!(resume_terminal_repair(&mut s.clone(),Some(&accounts(&s,t)),t).is_err());
        apply_receipt(&mut s,result(&r,0,true),t).unwrap();
        assert!(plan(&s,&books(t+2999,1354),t+2999).is_err());
    }
    let t=T+12000;
    assert_eq!(plan(&s,&books(t,1354),t).unwrap_err().to_string(),BLOCKED);
    let a=accounts(&s,t);
    let exit=reserve(&mut s,&mut db,&a,&books(t,1430),t).unwrap();
    assert!(exit.reduce_only && exit.units==70);
    apply_receipt(&mut s,result(&exit,70,true),t).unwrap();
    let a=accounts(&s,t);finish(&mut s,&mut db,&a,t).unwrap();
    assert_eq!(s.paired_units(),1000);
}

#[test]
fn partial_positive_add_never_replenishes_and_partial_exit_retries_only_the_remaining_units(){
    let (mut db,mut s)=fixture();
    let add=send(&mut s,&mut db,T);
    let part=result(&add,40,false);
    apply_receipt(&mut s,part.clone(),T).unwrap();
    assert!(plan(&s,&books(T+3000,1354),T+3000).is_err());
    assert!(s.clone().finish_operation(T).is_err());
    assert!(apply_receipt(&mut s.clone(),result(&add,0,true),T).is_err());
    let mut corrupt=part.clone();corrupt.fills[0].units=50;
    assert!(apply_receipt(&mut s.clone(),corrupt,T).is_err());
    let mut wrong=part.clone();wrong.fills[0].side=Side::Sell;
    assert!(apply_receipt(&mut s.clone(),wrong,T).is_err());
    assert!(apply_receipt(&mut s.clone(),result(&add,90,true),T).is_err());
    apply_receipt(&mut s,result(&add,40,true),T+3000).unwrap();
    assert_eq!(prospective(&s).unwrap().added_units,40);
    let exit=send(&mut s,&mut db,T+3000);
    assert!(exit.reduce_only && exit.units==110);
    apply_receipt(&mut s,result(&exit,20,true),T+3000).unwrap();
    let retry=send(&mut s,&mut db,T+6000);
    assert!(retry.id!=exit.id && retry.reduce_only && retry.units==90);
    apply_receipt(&mut s,result(&retry,30,true),T+6000).unwrap();
    assert_eq!(plan(&s,&books(T+9000,1354),T+9000).unwrap_err().to_string(),DUST);
    assert!(plan(&s,&books(T+9000,1800),T+9000).unwrap().reduce_only);
    assert_eq!(prospective(&s).unwrap().add_attempts,1);
}

#[test]
fn fresh_local_minimum_failure_supports_reverse_side_and_preserves_stop_loss(){
    let (mut db,mut s)=fixture();
    s.direction=Direction::LighterLong;
    for pos in &mut s.positions {pos.units*=-1;}
    for f in s.fills.values_mut(){f.side=f.side.opposite();}
    let p=s.pending.as_mut().unwrap();
    p.first.as_mut().unwrap().side=Side::Sell;
    p.hedge=None;p.repair=None;p.recovery_wait_reason=minimum_close::WAIT.into();
    let add=send(&mut s,&mut db,T);
    assert!(!add.reduce_only && add.side==Side::Sell && add.units==80);
    apply_receipt(&mut s,result(&add,80,true),T).unwrap();
    s.loss_stop=Some(LossStop{at_ms:T,net_pnl:(-31).into()});
    let exit=send(&mut s,&mut db,T);
    assert!(exit.reduce_only && exit.side==Side::Buy && exit.units==150);
    apply_receipt(&mut s,result(&exit,150,true),T).unwrap();
    let a=accounts(&s,T);
    finish(&mut s,&mut db,&a,T).unwrap();
    assert!(s.loss_stop.is_some() && s.close_requested && s.stop_after_close && s.pending.is_none());
}

struct Interrupted {
    account:AccountEvidence,
    sent:Arc<Mutex<Vec<String>>>,
    lookups:Arc<Mutex<Vec<String>>>,
}
impl VenueBackend for Interrupted {
    fn submit(&mut self,r:OrderRequest)->BoxFuture<'_,OrderResult>{
        assert_eq!(r.venue,E);
        self.sent.lock().unwrap().push(r.id.clone());
        self.account.position_units+=r.units*r.side.sign();
        Box::pin(async{anyhow::bail!("lost response after exchange fill")})
    }
    fn lookup(&mut self,_:OrderRequest)->BoxFuture<'_,OrderResult>{panic!("must use reconciled lookup")}
    fn lookup_reconciled(&mut self,r:OrderRequest,e:venue::LookupEvidence)->BoxFuture<'_,OrderResult>{
        assert_eq!(e.request_id,r.id);
        self.lookups.lock().unwrap().push(r.id.clone());
        Box::pin(async move{Ok(result(&r,r.units,true))})
    }
    fn account(&mut self)->BoxFuture<'_,AccountEvidence>{
        let mut a=self.account.clone();a.observed_ms=crate::domain::now_ms();
        Box::pin(async move{Ok(a)})
    }
}

#[tokio::test]
async fn inherited_minimum_round_trip_survives_loss_of_both_replies_and_restarts(){
    let now=crate::domain::now_ms();
    let mut s=minimum_close_fixture(now);
    s.config.set_initial_capital(10).unwrap();
    s.funding_synced_ms=now;
    // Include the second capital tier and a Lighter funding pause. This
    // exception spends only independently verified Entropy margin.
    s.automatic_entry_pause=Some(serde_json::from_value(serde_json::json!({
        "cause":"funding","active":true,"since_ms":now-60000,"reason":"synthetic"
    })).unwrap());
    for level in 2..15 {
        let mut lot=s.lots[0].clone();
        lot.id=format!("synthetic-{level}");
        lot.level=level;
        for (venue,leg,price) in [(Venue::Lighter,"hedge",1455),(E,"first",1400)] {
            s.record_fill(&Fill{id:format!("{}-{leg}",lot.id),order_id:format!("{}-v2-{leg}",lot.id),
                venue,side:s.direction.open_side(venue),units:lot.units,price:price.into(),
                fee:Decimal::ZERO,time_ms:now-20_000},None).unwrap();
        }
        s.lots.push(lot);s.opened_groups+=1;
    }
    let cfg=s.config.clone();
    let dir=std::env::temp_dir().join(format!("minimum-bridge-{}",uuid::Uuid::new_v4()));
    let path=dir.join("ledger.sqlite");
    let (mut db,_)=Store::open(&path,&cfg).unwrap();
    db.commit(&s,now,"synthetic-stop").unwrap();drop(db);
    assert_eq!(rules_upgrade::prepare_for_load(&path,&cfg).unwrap(),cfg);
    let (mut db,mut s)=Store::open(&path,&cfg).unwrap();
    let sent=Arc::new(Mutex::new(vec![]));
    let lookups=Arc::new(Mutex::new(vec![]));
    let workers=accounts(&s,now).map(|a|AccountWorker::spawn(a.venue,Mode::Paper,true,
        Box::new(Interrupted{account:a,sent:sent.clone(),lookups:lookups.clone()})).unwrap());
    let b=RwLock::new(books(now,1354));
    let mut a=None;let mut note=String::new();
    assert!(s.deferred_rules_recovery);
    super::super::advance(&mut s,&mut db,&workers,&books(now,1354),now).await.unwrap();
    for (n,phase) in ["min-add-1","min-exit-1"].into_iter().enumerate(){
        *b.write().unwrap()=books(crate::domain::now_ms(),1354);
        assert!(!advance(&mut s,&mut db,&workers,&b,&mut a,&mut note).await.unwrap());
        let m=prospective(&s).unwrap();
        assert!(m.current.as_ref().unwrap().id.ends_with(phase));
        assert_eq!(sent.lock().unwrap().len(),n+1);
        drop(db);
        assert_eq!(rules_upgrade::prepare_for_load(&path,&cfg).unwrap(),cfg);
        (db,s)=Store::open(&path,&cfg).unwrap();
        s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap().retry_after_ms=0;
        b.write().unwrap()[1].connected=false;
        assert!(advance(&mut s,&mut db,&workers,&b,&mut a,&mut note).await.unwrap());
        assert_eq!(sent.lock().unwrap().len(),n+1);
        assert_eq!(*sent.lock().unwrap(),*lookups.lock().unwrap());
    }
    assert!(s.pending.is_some() && s.lots.len()==15);
    let mut stale=accounts(&s,crate::domain::now_ms());stale[1].position_units+=10;
    assert!(finish(&mut s,&mut db,&stale,crate::domain::now_ms()).is_err());
    assert!(advance(&mut s,&mut db,&workers,&b,&mut a,&mut note).await.unwrap());
    assert!(s.status==Status::Stopped && s.pending.is_none() && s.stop_requested && s.paused);
    assert_eq!((s.positions[0].units,s.positions[1].units),(-14_000,14_000));
    assert_eq!(s.lots.len(),14);
    assert!(entry_availability::active(&s));
    assert_eq!(s.closed_groups,1);
    assert_eq!(s.lots[0].id,"held-0");
    drop(db);
    let migrated=rules_upgrade::prepare_for_load(&path,&cfg).unwrap();
    assert_eq!(migrated.grid_spacing,GridSpacing::CappedDoubling);
    let standard=rules_upgrade::current_config(&minimum_close_fixture(now).config).unwrap();
    assert_eq!(migrated.accumulation,standard.accumulation);
    assert_eq!(migrated.accumulation.as_ref().unwrap().interval_ms,14_400_000);
    assert_eq!(migrated.group_notional,Decimal::from(150));
    assert_eq!(migrated.leverage,3);
    assert_eq!(migrated.max_loss_usdc,Decimal::from(300));
    assert_eq!(migrated.grid_spacing,standard.grid_spacing);
    assert_eq!(migrated.entry_slippage(),standard.entry_slippage());
    std::fs::remove_dir_all(dir).unwrap();
}
