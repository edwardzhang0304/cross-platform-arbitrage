"""Synthetic private-shaped inputs; never reads accounts or user data."""
import json
import pathlib
import sqlite3
import sys
import time

root = pathlib.Path(sys.argv[1])
extra_id = 'p-'+'1'*32
profiles = [dict(id='openai',market='openai',label='OPENAI first'), dict(id='anth',market='anth',label='ANTH first'), dict(id=extra_id,market='openai',label='OPENAI second',capital_multiplier=10)]
def ledger_path(profile):
    return root/('runtime/openai-inventory/live.sqlite' if profile['id']=='openai' else f"profiles/{profile['id']}-live/runtime/inventory.sqlite")
if len(sys.argv)>2 and sys.argv[2]=='--serve':
    from http.server import BaseHTTPRequestHandler, HTTPServer
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass
        def do_GET(self):
            if self.path=='/health':
                value=dict(application='openai-paired-trader',version='synthetic',data_dir=str(root),build=dict(source_commit='synthetic'),profiles=profiles,shared_market_feeds=[dict(market='openai',consumers=2,public_connections=2,received_ms=[1,1])],entropy_info=dict(available=True,limit=900,routine_limit=300,used_weight=432,routine_weight=300,local_deferrals=7,market_recovery_limit=120,market_recovery_weight=100,market_recovery_deferrals=3,server_cooldown_remaining_ms=0,unexpected_secret='synthetic-credential-NOT-FOR-EXPORT'))
                if (root/'single-profile').exists():
                    value['single_openai']=True
                    value['profiles']=[dict(profiles[2],label='OPENAI 账户')]
                    value['shared_market_feeds'][0]['consumers']=1
            else:
                profile=next(p for p in profiles if self.path == (f"/api/accounts/{p['id']}/inventory" if p['id']==extra_id else f"/api/{p['id']}-inventory"))
                path=ledger_path(profile)
                with sqlite3.connect(path) as db:
                    state=json.loads(db.execute('SELECT body FROM state').fetchone()[0])
                    transport=json.loads(db.execute('SELECT body FROM market_transport_state').fetchone()[0])
                stamp=int(time.time()*1000)
                state['config'].update(account_max_age_ms=3000,book_max_age_ms=3000)
                accounts=[dict(venue=v,position_units=n,open_orders=0,authenticated=True,observed_ms=stamp,account='synthetic-credential-NOT-FOR-EXPORT') for v,n in zip(['lighter','entropy'],[p['units'] for p in state['positions']])]
                books=[dict(connected=True,received_ms=stamp,bids=[dict(price='2100',units=100)],asks=[dict(price='2100.1',units=200)]) for _ in range(2)]
                risk=dict(estimated_total_pnl='-12.5',depth_complete=False,unseen_exit_units=[300,400],unexpected_secret='synthetic-credential-NOT-FOR-EXPORT')
                accounts[0]['entry_margin']=dict(reported_available='28',collateral='0.1',allocated_margin='90',unrealized_pnl='18',position_value='240',initial_margin_fraction='0.3333',mark_price='1500',isolated_only=True,unexpected_secret='synthetic-credential-NOT-FOR-EXPORT')
                value=dict(ok=True,data=dict(profile=profile,csrf='synthetic-credential-NOT-FOR-EXPORT',view=dict(snapshot=state,accounts=accounts,books=books,risk_valuation=risk,market_transport=transport,profit_accounting=dict(funding_complete=False,lots=[dict(lot_id="synthetic-lot",remaining_funding="-0.01",estimated_exit_net="0.2",take_profit_contraction="5",exit_spread_ceiling="45",unexpected_secret="synthetic-credential-NOT-FOR-EXPORT")])),notifications=dict(saved=True,unlocked=True,delivery=dict(enabled=True,pending=0,error=None))))
                if profile['id']=='anth':
                    value['data']['view']=None
                    value['data']['startup_failure']=dict(at_ms=stamp,operation='launch',issue=dict(stage='entropy_contract',code='margin_mode_unsupported',message='Entropy margin mode unsupported https://private.invalid/?key=synthetic-credential-NOT-FOR-EXPORT',unexpected_secret='synthetic-credential-NOT-FOR-EXPORT'),unexpected_secret='synthetic-credential-NOT-FOR-EXPORT')
                if profile['id']==extra_id:
                    secret='synthetic-credential-NOT-FOR-EXPORT'
                    value['data']['manual_diagnostic']=dict(at_ms=stamp,stage='submit',accepted=False,reason='reprice',unexpected_secret=secret)
                    value['data']['view']['profit_accounting']['lots'][0].update(group_loss_limit='10',breakeven_exit=True)
                    value['data']['recovery_policy']=dict(openai_entry=dict(
                        dispatch='parallel_ioc',completion_attempts=1,original_window_ms=5000,
                        completion_window_ms=3000,total_window_ms=10000,
                        completion_slippage_bps=5,spread_concession='1',spread_floor='5',unexpected_secret=secret))
                    sample=dict(at_ms=stamp,direction='lighter_short',trend='sideways',high_8h='46.01',
                        peak='46.01',peak_at_ms=stamp-7000,last_filled_peak='41',next_peak_min='46',
                        spread='44.88888888888888888888888888',protected_spread='44.58',
                        pullback='1.12111111111111111111111112',required_pullback='1',
                        confirmation_started_ms=stamp-1500,confirmed_ms=1500,required_ms=3000,
                        reason_code='confirming',reason='回落达标，正在连续确认',unexpected_secret=secret)
                    interruption=dict(sample,at_ms=stamp-2500,confirmation_started_ms=stamp-4500,
                        confirmed_ms=2000,spread=None,protected_spread=None,pullback=None,
                        reason_code='depth',reason='本组可成交深度不足')
                    confirmed=dict(sample,at_ms=stamp-15000,peak='41',peak_at_ms=stamp-22000,
                        high_8h='41',last_filled_peak=None,next_peak_min=None,spread='40',
                        protected_spread='39.80',pullback='1',confirmation_started_ms=stamp-18000,
                        confirmed_ms=3000,reason_code='confirmed',reason='已完成确认')
                    if (root/'single-profile').exists():
                        # Reject arbitrary nested or malformed input, even under known field names.
                        sample.update(peak=None,peak_at_ms=None,pullback={'secret':secret},
                            confirmation_started_ms=None,confirmed_ms=0,spread=secret,
                            protected_spread=None,reason_code='waiting_for_new_eight_hour_high',
                            reason='等待新高',direction=secret,trend=secret)
                        interruption=confirmed=None
                    value['data']['view']['pullback_diagnostics']=dict(current=sample,
                        last_interruption=interruption,last_confirmed=confirmed,unexpected_secret=secret)
            data=json.dumps(value).encode()
            self.send_response(200)
            self.send_header('Content-Type','application/json')
            self.send_header('Content-Length',str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    server=HTTPServer(('127.0.0.1',19998),Handler)
    (root/'server-ready').touch()
    server.serve_forever()
    sys.exit(0)
if len(sys.argv)>2 and sys.argv[2]=='--hold-lock':
    locks=[]
    for p in root.rglob('*.sqlite'):
        db=sqlite3.connect(p)
        db.execute('BEGIN EXCLUSIVE')
        locks.append(db)
    (root/'lock-ready').touch()
    try:
        time.sleep(90)
    finally:
        for db in locks:
            db.rollback()
            db.close()
    sys.exit(0)
now = int(time.time() * 1000)
secret = "synthetic-credential-MUST-NOT-BE-EXPORTED-0123456789"
(root/'profiles').mkdir(exist_ok=True,parents=True)
(root/'profiles/accounts.json').write_text(json.dumps(dict(schema=1,profiles=profiles)))
for profile in profiles:
    market=profile['market']
    path=ledger_path(profile)
    path.parent.mkdir(parents=True, exist_ok=True)
    start = now - 4 * 3600_000
    request = dict(id="synthetic-order", venue="entropy", side="buy", units=700,
                   limit="2100.10", reduce_only=False, created_ms=start, expires_ms=start+5000)
    pending = dict(id="synthetic-operation", action="open", requested_units=700,
                   created_ms=start, first_venue="entropy", first=request,
                   first_filled=700, hedge_filled=0, repair_filled=0,
                   first_terminal=True, hedge_terminal=True, repair_terminal=False,
                   repair_attempt=2, recovery_slippage_bps=3,
                   entry_hedge_retry=dict(attempt=2,after_ms=now+3000,abandoned=False,reason=f"hedge retry waiting Bearer {secret}",unexpected_secret=secret),
                   recovery_wait_reason=f"depth exceeds protected execution price Bearer {secret}", failed=True)
    state = dict(status="needs_attention", stop_requested=True, paused=True,
                 reason=f"account worker request deadline exceeded https://private.invalid/?key={secret} Bearer {secret}",
                 config=dict(market=market, mode="live", entropy_address="0x"+"a"*40,
                             private_key=secret, grid="5", grid_spacing="capped_doubling", capital_multiplier=profile.get("capital_multiplier",1), group_notional="150" if profile["id"]==extra_id else "15", leverage=3, max_loss_usdc="300" if profile["id"]==extra_id else "30", accumulation=dict(interval_ms=14400000,max_time_adds=5,quota_scope="grid_stage",unexpected_secret=secret)),
                 pending=pending, positions=[dict(units=-4900),dict(units=5600)],
                 lots=[dict(level=i,units=700,opened_ms=start-10000*(i+1),entry_spread="28.4",private_field=secret) for i in range(7)],
                 fills={"fill-key":dict(id="fill-key",order_id="synthetic-order",venue="entropy",side="buy",units=700,price="2100",fee="0.001",time_ms=start+1000,private_key=secret)},
                 closed_groups=1, direction="lighter_short", anchor="28", entry_high_water="45", time_adds_used=1)
    state['resume_after_recovery']=True
    state['automatic_entry_pause']=dict(cause='funding',active=True,since_ms=now,reason='synthetic entry pause',unexpected_secret=secret)
    state['entry_funding_wait']=dict(retry_after_ms=now+30000,reason='synthetic funding wait',unexpected_secret=secret)
    state['entry_margin_block']=dict(venue='lighter',at_ms=now,order_id='synthetic-margin-order',rejection='margin_not_allowed',unexpected_secret=secret)
    state['emergency_exit']=dict(id='synthetic-emergency',requested_ms=start,completed_ms=None,flat_confirmed_ms=None,
        remaining_units=[-4900,5600],observed_ms=[now,now],next_attempt_ms=[now,now],next_sequence=1,
        warnings=[f'query failed https://private.invalid/?key={secret}', ''],accounting_error='',
        prior=[dict(request=request,terminal=False)],orders=[dict(request=request,terminal=False)],
        fills=state['fills'],unexpected_secret=secret)
    state['emergency_exit']['account_retry']=[dict(attempts=0,after_ms=now+15000,unexpected_secret=secret)]*2
    for item in state['emergency_exit']['prior']+state['emergency_exit']['orders']:
        item['lookup_retry']=dict(attempts=5,after_ms=now+30000,unexpected_secret=secret)
        item['lookup_note']='Entropy order status=filled requested=700 remaining=500 expected=200 observed=200 rows=1'
    if profile['id']==extra_id:
        state['closed_groups']=99
        state['anchor']='41'
    with sqlite3.connect(path) as db:
        db.executescript("CREATE TABLE state(id INTEGER PRIMARY KEY,body TEXT); CREATE TABLE events(seq INTEGER PRIMARY KEY,at_ms INTEGER,kind TEXT,body TEXT);")
        db.execute("INSERT INTO state VALUES(1,?)", (json.dumps(state),))
        db.execute("CREATE TABLE market_transport_state(id INTEGER PRIMARY KEY,body TEXT)")
        transport=[dict(source='rest',ws_connected=False,reconnect_count=9,ws_books=2,rest_books=60,rest_failures=1,
            last_ws_book_ms=now-9000,last_rest_book_ms=now,last_error_ms=now-1000,
            last_ws_message_ms=now,last_ws_source_ms=now-5000,last_ws_source_age_ms=5000,
            last_rest_response_ms=now,last_rest_source_ms=now-6000,last_rest_source_age_ms=6000,
            delayed_ws_books=50,delayed_rest_books=3,rest_unusable_streak=3,rest_retry_after_ms=now+8000,
            last_error=f'websocket connect/TLS failed https://private.invalid/?key={secret} Bearer {secret}',
            history=[dict(at_ms=now,kind='ws_reconnect',detail=f'websocket L2 silent for 3000ms Bearer {secret}',unexpected_secret=secret)],
            unexpected_secret=secret) for _ in range(2)]
        transport[0].update(source='venue_feed',last_error='Lighter public websocket closed code=Some(1000) lifetime_ms= 120115 pings= 4 pongs= 4 cause= read_timeout')
        transport[0]['history']=[dict(at_ms=now,kind='ws_reconnect',detail=transport[0]['last_error'])]
        db.execute("INSERT INTO market_transport_state VALUES(1,?)",(json.dumps(transport),))
        db.executescript("CREATE TABLE market_notification_state(id INTEGER PRIMARY KEY,body TEXT); CREATE TABLE market_notification_history(seq INTEGER PRIMARY KEY,body TEXT);")
        evidence=dict(at_ms=now,window_ms=60000,observed_ms=60000,unavailable_ms=[50000,0],current_bad=[True,False],eligible=[True,False],received_ms=[now-2000,now],reasons=['stale','healthy'],unexpected_secret=secret)
        db.execute("INSERT INTO market_notification_state VALUES(1,?)", (json.dumps(dict(schema=2,last_sent_ms=now,outbox_id=None,evidence=evidence,unexpected_secret=secret)),))
        db.execute("INSERT INTO market_notification_history VALUES(1,?)", (json.dumps(dict(kind='delivered',at_ms=now,evidence=evidence,unexpected_secret=secret)),))
        db.executescript("CREATE TABLE notification_once(incident_key TEXT PRIMARY KEY,outbox_id TEXT,delivered_ms INTEGER); CREATE TABLE notification_outbox(id TEXT PRIMARY KEY);")
        db.execute("INSERT INTO notification_once VALUES(?,?,?)",(secret,'synthetic-notice',now))
        if profile['id']==extra_id:
            def record(sequence,at,phase,op=None,timing=None):
                event=dict(sequence=sequence,pending=op,entry_timing=timing,private_key=secret)
                db.execute("INSERT INTO events VALUES(?,?,?,?)",
                           (None,at,'parallel_entry_'+phase,json.dumps(event)))
            # More than the old 30-event limit. These terminal-only rows have
            # insufficient evidence to infer a window or a first response.
            for n in range(10,40):
                record(n,start-600000+n*1000,'reconciled')
            old=start-400000
            record(40,old+6100,'observed',dict(pending,parallel_entry=dict(
                started_ms=old,observed_ms=old+6100,completion=None,rollback=False)))
            record(40,old+6700,'reconciled')

            earlier=start-300000
            late=dict(started_ms=earlier,reserved_ms=181,originals_confirmed_ms=9760,
                      accounts_verified_ms=10010,completion_window_ms=0,
                      lighter=dict(lookup_count=3,lookup_ms=5350,send_ms=-1,orders_ms=secret),
                      entropy=dict(lookup_count=0,lookup_ms=0,preflight_ms={'secret':secret}))
            for offset,phase in [(0,'started'),(3100,'observed'),(9760,'observed'),(10010,'rollback')]:
                pair=dict(started_ms=earlier,observed_ms=earlier+offset,
                          completion=None,rollback=phase=='rollback')
                if phase=='rollback':
                    pair.update(timing=late,reason=f'补差时间已过 Bearer {secret}')
                record(41,earlier+offset,phase,dict(pending,parallel_entry=pair))
            pair.update(timing=dict(late,rollback_submit_ms=440),observed_ms=earlier+10450)
            record(41,earlier+10450,'observed',dict(pending,parallel_entry=pair))
            record(41,earlier+12000,'reconciled')

            timing=dict(started_ms=start,reserved_ms=126,originals_confirmed_ms=750,
                        accounts_verified_ms=1000,completion_window_ms=3000,
                        lighter=dict(submit_ms=601,lookup_count=1,lookup_ms=139,preflight_ms=10,send_ms=52,
                                     orders_ms=179,fills_ms=82,accounts_ms=250,unexpected_secret=secret),
                        entropy=dict(submit_ms=310,lookup_count=0,lookup_ms=0,preflight_ms=5,send_ms=51,
                                     orders_ms=110,fills_ms=75,accounts_ms=217,unexpected_secret=secret),
                        unexpected_secret=secret)
        for seq, at, kind in [(1,start,"operation_reserved"),(2,start+1000,"order_observed"),(3,now,"reconciliation_blocked")]:
            event_pending=pending
            if seq==2 and profile['id']==extra_id:
                kind='parallel_entry_completion'
                event_pending=dict(pending,entry_hedge_retry=None,parallel_entry=dict(
                    started_ms=start,observed_ms=at,completion_cutoff_ms=start+10000,
                    completion_terminal=False,rollback=False,timing=timing,
                    completion=dict(request,id=secret,venue='lighter',side='sell',created_ms=at,
                                    expires_ms=at+3000,unexpected_secret=secret),
                    reason=f'checking completion Bearer {secret}',unexpected_secret=secret))
            if seq==3:
                minimum=dict(original_units=30,added_units=0,exited_units=0,unexpected_secret=secret)
                if profile['id']==extra_id:
                    minimum['lighter']=True
                event_pending=dict(id='synthetic-close',action='close',minimum_recovery=minimum)
            db.execute("INSERT INTO events VALUES(?,?,?,?)",(None,at,kind,json.dumps(dict(status=state['status'],sequence=42 if seq<3 else 43,reason=state['reason'],pending=event_pending,private_key=secret,groups=7))))
            if kind=='parallel_entry_completion':
                record(42,at+1000,'reconciled',timing=dict(timing,completion_submit_ms=430,total_ms=2000))
        recovery=dict(command='"confirm_rollback_recovery"',id=secret,evidence=dict(previous_rollbacks=3,unexpected_secret=secret,
            accounts=[dict(venue=v,position_units=n,open_orders=0,authenticated=True,observed_ms=now,account=secret) for v,n in [('lighter',-4900),('entropy',4900)]]))
        db.execute("INSERT INTO events VALUES(?,?,?,?)",(None,now+1,'command',json.dumps(recovery)))
(root / "vault-secret-MUST-NOT-BE-READ.txt").write_text(secret)
(root / "profile-secret-MUST-NOT-BE-READ.json").write_text(json.dumps(dict(private_key=secret)))
