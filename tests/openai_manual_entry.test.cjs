const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const vm=require('node:vm');
const ui=require('../frontend/glass-ui.js');
const file=name=>fs.readFileSync(path.join(__dirname,'../frontend',name),'utf8');
const html=file('openai-live-monitor.html');
const script=file('monitor-shell.js');

// All state, requests and clocks are local to this test. No live session or socket.
function fixture(adding=false,overrides={}){
  const id='p-'+'2'.repeat(32),base='/api/accounts/'+id;
  const profile={id,mode:'live',market:'openai',capital_multiplier:10,api:base+'/inventory',
    control_api:base+'/control',label:'测试 OPENAI',...overrides};
  let now=1797552000000;
  const direction=adding?'lighter_long':'lighter_short';
  const snapshot={config:{mode:'live'},status:'running',instance_id:'only-this-profile',sequence:14,
    lots:adding?[{id:'lot-1',units:980}]:[],positions:[{units:adding?980:0},{units:adding?-980:0}]};
  const accounts=['lighter','entropy'].map((venue,i)=>({venue,authenticated:true,
    position_units:snapshot.positions[i].units,observed_ms:now}));
  const info={trend:'falling',spread:'34.6',
    allowed:true,adding,confirming:false,reason:'',direction,outcome:''};
  const payload={profile:{...profile},live_build:true,vault_unlocked:true,process_dry_run:false,csrf:'mock',
    view:{snapshot,accounts,manual_entry:info}};
  const quote={adding,direction,quantity:'0.0970',spread:'34.6',protected_spread:'33.95',minimum_spread:'32.95',margin:'50',
    leverage:3,slippage_bps:3,estimated_fee:'0.01349',expires_ms:now+15000};
  const posts=[],timers=[];
  const mock={preview:()=>({ok:true,data:{ticket:'single-use',quote}}),
    submit:()=>({ok:true,data:{accepted:true,message:'请求已受理'}})};
  const fetch=async(url,options)=>{
    const body=JSON.parse(options.body);
    posts.push({url,options,body});
    return {ok:true,json:body.command==='manual_preview'?mock.preview:mock.submit};
  };
  function element(){
    const handlers={};
    return {open:false,disabled:true,dataset:{},textContent:'',hidden:false,
      classList:{add(){},remove(){}},addEventListener:(e,fn)=>handlers[e]=fn,emit:e=>handlers[e]?.(),
      showModal(){assert.equal(this.open,false);this.open=true;},close(){this.open=false;}};
  }
  const elements=new Map(Array.from(html.matchAll(/id="([^"]+)"/g),m=>[m[1],element()]));
  const $=id=>elements.get(id);
  $('manual-panel').hidden=true;
  const document=Object.assign(element(),{getElementById:$,body:element(),querySelector:element});
  const window=Object.assign(element(),{navigator:{onLine:true},crypto:{randomUUID:()=>'request-'+posts.length},
    OpenaiMarketVisuals:{renderQuoteCards(){},quoteRows(){return []}},
    GlassUI:{...ui,createAccountNavigation:()=>({refresh(){}})}});
  vm.runInNewContext(script,{window,document,fetch,Date:{now:()=>now},setInterval:fn=>timers.push(fn)});
  window.MonitorUI.mount(profile,[]);
  const render=(fresh=true)=>window.MonitorUI.render(payload,fresh);
  const tick=ms=>{now+=ms;timers.forEach(t=>t())};
  render();
  return {$,render,tick,window,document,info,profile,payload,snapshot,accounts,posts,quote,mock,
    button:$('manual-entry'),dialog:$('manual-dialog'),status:$('manual-status'),
    preview:()=>$('manual-entry').emit('click'),submit:()=>$('manual-confirm').emit('click')};
}

test('only the supported live OPENAI profile exposes the panel, with both URLs bound to its ID',async()=>{
  for(const changes of [{mode:'paper'},{market:'anth'},{capital_multiplier:1},{id:'openai'},
    {api:'/api/other'},{control_api:'https://example.invalid/control'}]){
    const f=fixture(false,changes);
    assert(f.$('manual-panel').hidden);
    await f.preview();assert.equal(f.posts.length,0);
  }
  const f=fixture();
  assert.equal(f.$('manual-panel').hidden,false);
  for(const [trend,text] of [['falling','单边下跌'],['sideways','震荡'],['rising','单边上涨'],[null,'数据积累中']]){
    f.info.trend=trend;f.render();assert.equal(f.$('entry-trend').textContent,text);
  }
  const header=html.slice(html.indexOf('id="comparison-chart-panel"'),html.indexOf('class="chart-toolbar"'));
  assert.match(header,/id="entry-trend"/);
  assert.match(header,/id="manual-entry"/);
  assert.doesNotMatch(header,/manual-status/);
  assert.doesNotMatch(html+script,/entry-(high|low|spread|threshold)/);
  assert.doesNotMatch(header,/comparison-chart-caption|盘口第一档|8 小时最高|8 小时最低|当前整组价差|自动首仓门槛/);
  assert.equal(f.button.disabled,false);
  f.payload.view.manual_entry=null;f.render();
  assert(f.$('manual-panel').hidden);await f.preview();assert.equal(f.posts.length,0);
});

test('manual entry silently disables and recovers across passive quote and account changes',async()=>{
  for(const adding of [false,true]){
    const f=fixture(adding),label=f.button.textContent;
    const check=disabled=>{
      assert.equal(f.button.disabled,disabled);
      assert.equal(f.button.textContent,label);
      assert.equal(f.status.textContent,'');
    };
    check(false);
    f.info.allowed=false;f.info.reason='等待两边有效报价';f.render(false);check(true);
    assert.equal(f.button.title,f.info.reason);
    f.info.allowed=true;f.info.reason='';f.render(false);check(true);
    await f.preview();assert.equal(f.posts.length,0);
    f.render();check(false);
    f.accounts[0].position_units++;f.render();check(true);
    f.accounts[0].position_units--;f.render();check(false);
    f.tick(4500);check(true);
    f.window.MonitorUI.disconnected('network');check(true);
    f.accounts.forEach(a=>a.observed_ms+=4500);f.render();check(false);
  }
});

test('preview is not a trade and only explicit confirmation posts one scoped ticket',async()=>{
  for(const adding of [false,true]){
    const f=fixture(adding);
    assert.equal(f.button.textContent,adding?'手动加仓 1 组':'手动开仓 1 组');
    assert.equal(f.posts.length,0);
    await Promise.all([f.preview(),f.preview()]);
    assert.equal(f.posts.length,1);
    assert.deepEqual(f.posts[0].body,{command:'manual_preview',id:'request-0'});
    assert(f.dialog.open&&f.button.disabled);
    assert.equal(f.$('manual-size').textContent,'50.00 U · 3×');
    assert.equal(f.$('manual-direction').textContent,adding?'多 Lighter / 空 Entropy':'空 Lighter / 多 Entropy');
    assert.equal(f.$('manual-quantity').textContent,'0.0970 份');
    assert.equal(f.$('manual-price').textContent,'34.60 U');
    assert.equal(f.$('manual-floor').textContent,'32.95 U');
    assert.match(f.$('manual-terms').textContent,/按预览份数立即复核.*1 U.*5 U/);
    assert.equal(f.$('manual-confirm').disabled,false);
    assert.equal(f.$('manual-fee').textContent,'0.01 U');
    assert.equal(f.$('manual-slip').textContent,'0.03%');
    await Promise.all([f.submit(),f.submit(),f.preview()]);
    assert.equal(f.posts.length,2);assert(!f.dialog.open&&f.button.disabled);
    for(const {url,options} of f.posts){
      assert.equal(url,f.profile.control_api);assert.equal(options.method,'POST');
      assert.equal(options.headers['x-inventory-token'],'mock');
    }
    assert.deepEqual(f.posts[1].body,{command:'manual_entry',id:'single-use',
      confirmation:adding?'MANUAL_ADD_ONE':'MANUAL_OPEN_ONE'});
    assert.equal(f.status.textContent,'请求已受理');
    f.info.confirming=true;f.info.allowed=false;f.info.outcome='手动订单正在核对';f.render();
    assert(f.button.disabled);assert.equal(f.status.textContent,f.info.outcome);
    f.info.confirming=false;f.info.allowed=true;f.info.outcome='手动订单已配对成交';f.render();
    assert.equal(f.status.textContent,f.info.outcome);
    assert.equal(f.button.disabled,false);
  }
});

for(const adding of [false,true]){
test(`manual ${adding?'add':'open'} pauses on stale or insufficient quotes without extending or auto-confirming`,async()=>{
  const f=fixture(adding);await f.preview();
  f.tick(2000);f.render(false);
  assert(f.dialog.open&&f.$('manual-confirm').disabled);
  assert.equal(f.$('manual-terms').textContent,'等待两边有效报价');
  await f.submit();assert.equal(f.posts.length,1);
  f.info.allowed=false;f.info.reason='整组盘口深度不足';f.render();
  assert(f.dialog.open&&f.$('manual-confirm').disabled);
  assert.equal(f.$('manual-terms').textContent,'整组盘口深度不足');
  f.info.allowed=true;f.info.reason='';f.info.spread='32.94';f.render();
  await f.submit();assert.equal(f.posts.length,1);
  assert(f.dialog.open&&f.$('manual-confirm').disabled);
  f.info.spread='32.95';f.render();
  assert(f.dialog.open&&!f.$('manual-confirm').disabled);
  assert.match(f.$('manual-confirm').textContent,/13s/);
  assert.equal(f.posts.length,1);
  await Promise.all([f.submit(),f.submit()]);assert.equal(f.posts.length,2);
});

test(`manual ${adding?'add':'open'} applies the preview floor and reports a rejected request`,async()=>{
  for(const minimum_spread of [undefined,'4.99','5','33.96','32.94','33.95']){
    const f=fixture(adding);f.quote.minimum_spread=minimum_spread;
    await f.preview();assert(!f.dialog.open);assert.equal(f.posts.length,1);
  }
  const f=fixture(adding);Object.assign(f.quote,{spread:'6.01',protected_spread:'5.94',minimum_spread:'5'});
  await f.preview();assert.equal(f.$('manual-floor').textContent,'5.00 U');
  f.mock.submit=()=>({ok:false,error:'保护价差低于预览底线'});
  await f.submit();assert.match(f.status.textContent,/未获确认.*保护价差低于预览底线/);
  assert.equal(f.button.title,f.status.textContent);
  await f.submit();assert.equal(f.posts.length,2);
});
}

test('a stale flat direction cannot close, replace or confirm a first-entry ticket',async()=>{
  for(const changed of [false,true]){
    const f=fixture();await f.preview();
    f.info.direction='lighter_long';f.info.allowed=false;f.info.spread=null;f.render(false);
    assert(f.dialog.open&&f.$('manual-confirm').disabled);
    assert.equal(f.$('manual-direction').textContent,'空 Lighter / 多 Entropy');
    await f.submit();assert.equal(f.posts.length,1);
    f.info.allowed=true;f.info.spread='33.2';
    if(!changed)f.info.direction='lighter_short';
    f.render();assert.equal(f.dialog.open,!changed);
    if(changed)assert.match(f.status.textContent,/交易方向已变化/);
    await f.submit();assert.equal(f.posts.length,changed?1:2);
  }
});

test('fresh first-entry preview supersedes the earlier monitor quote and needs one explicit confirmation',async()=>{
  const f=fixture();f.info.spread='30';f.render();
  await f.preview();assert(f.dialog.open&&!f.$('manual-confirm').disabled);
  await f.submit();
  assert.equal(f.posts.length,2);assert.equal(f.posts[1].body.confirmation,'MANUAL_OPEN_ONE');
  f.info.outcome='手动订单未形成新持仓，请核对账户状态';f.render();
  assert.equal(f.status.textContent,f.info.outcome);
  f.tick(4000);assert.equal(f.posts.length,2);
});

test('cancel, Escape, disconnect, stale or changed account, quote expiry all invalidate the preview',async()=>{
  for(const invalidate of [
    f=>f.$('manual-cancel').emit('click'), f=>f.dialog.emit('cancel'), f=>f.window.emit('offline'),
    f=>f.window.MonitorUI.disconnected('network'),f=>{f.snapshot.pending={};f.render()},
    f=>{f.payload.vault_unlocked=false;f.render()},f=>{f.payload.csrf='new-session';f.render()},f=>{f.payload.profile.id='other';f.render()},
    f=>{f.snapshot.sequence++;f.render()},f=>{f.accounts[0].observed_ms-=3001;f.render()},
    f=>{f.accounts[0].position_units++;f.render()},f=>{f.snapshot.status='paused_entries';f.render()},
    f=>{f.info.direction='lighter_short';f.render()},f=>{f.info.confirming=true;f.render()},
    f=>{f.document.hidden=true;f.document.emit('visibilitychange')},f=>f.tick(4500),
    f=>{for(let i=0;i<7;i++){f.tick(2000);f.accounts.forEach(a=>a.observed_ms+=2000);f.render()}
      assert.match(f.$('manual-confirm').textContent,/1s/);f.tick(1000)}
  ]){
    const f=fixture(true);await f.preview();assert(f.dialog.open);
    invalidate(f);assert(!f.dialog.open);await f.submit();assert.equal(f.posts.length,1);
  }
});

test('rejects inconsistent quotes and previews arriving after the ledger changed',async()=>{
  for(const changes of [{direction:'lighter_long'},{adding:true},{quantity:null},{spread:'oops'},
    {protected_spread:'4.8'},{slippage_bps:6},{margin:500},{leverage:5},{expires_ms:0},{estimated_fee:null}]){
    const f=fixture();Object.assign(f.quote,changes);await f.preview();assert(!f.dialog.open);
    await f.submit();assert.equal(f.posts.length,1);
  }
  const f=fixture();const preview=f.preview();f.snapshot.sequence++;f.render();await preview;
  assert(!f.dialog.open);await f.submit();assert.equal(f.posts.length,1);
});

test('blocked admission never posts and ambiguous submission never retries',async()=>{
  const f=fixture();f.info.allowed=false;f.info.reason='持仓已满';f.render();
  assert(f.button.disabled);assert.equal(f.status.textContent,'');
  await f.preview();assert.equal(f.posts.length,0);
  f.info.allowed=true;f.info.reason='';f.render();
  f.mock.submit=()=>{throw new Error('连接中断')};
  await f.preview();await f.submit();
  assert.match(f.status.textContent,/勿重复提交/);assert(f.button.disabled);
  await f.preview();f.tick(9000);f.render();assert.equal(f.posts.length,2);
});

test('identical rejections before reservation remain visible even when polling misses confirmation',async()=>{
  for(const adding of [false,true]){
    const f=fixture(adding);
    f.info.request_no=7;f.info.outcome='行情已变，未下单';f.render();
    await f.preview();await f.submit();f.render();
    assert.equal(f.status.textContent,'请求已受理');
    f.info.request_no=8;f.render();
    assert.equal(f.status.textContent,'行情已变，未下单');
    assert.equal(f.posts.length,2);
  }
});

test('a previous fill cannot masquerade as the outcome of another manual request',async()=>{
  const f=fixture(true);
  f.info.outcome='手动订单已配对成交';f.render();
  f.mock.submit=()=>{throw new Error('连接中断')};
  await f.preview();await f.submit();f.render();
  assert.match(f.status.textContent,/未获确认/);
  f.tick(8500);f.render();
  assert.doesNotMatch(f.status.textContent,/已配对成交/);
  f.info.outcome='本次手动请求已超时，未下单';f.render();
  assert.equal(f.status.textContent,f.info.outcome);
  assert.equal(f.posts.length,2);
});
