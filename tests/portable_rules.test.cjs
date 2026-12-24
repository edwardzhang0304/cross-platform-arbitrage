const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const path=require('node:path');

test('minimum recovery progress uses confirmed fills and yields to emergency controls',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const m={original_units:70,added_units:0,exited_units:0,current:{units:80,reduce_only:false}};
  const s={status:'recovering_exposure',stop_requested:true,deferred_rules_recovery:true,lots:[],config:{market:'openai'},
    pending:{action:'close',minimum_recovery:m}};
  const ctx=vm.createContext({document:{getElementById:element,querySelectorAll:()=>[]},setInterval(){},
    fetch:async(url,opts)=>{assert.ok(!opts?.method);return {json:async()=>({ok:true,data:{view:{snapshot:s}}})}}});
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../frontend/glass-ui.js'),'utf8'),ctx);
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();
  assert.match(element('summary').textContent,/正在配平/);
  assert.match(element('control-status').textContent,/原差额 0\.007 份.*补入 0 份.*临时补单.*不会重发/);
  s.deferred_rules_recovery=false;
  m.lighter=true;
  assert.match(ctx.controlStateText(s),/Lighter 原差额/);
  delete m.lighter;
  m.current={units:150,reduce_only:true};m.added_units=80;m.exited_units=30;
  assert.match(ctx.controlStateText(s),/补入 0\.008 份.*已平 0\.003 份.*合并平仓.*不会重发/);
  m.current=null;s.status='needs_attention';s.reason='剩余金额不足';
  assert.match(ctx.controlStateText(s),/剩余金额不足/);
  s.config.market='anth';m.original_units=700;
  assert.match(ctx.controlStateText(s),/原差额 0\.007 份/);
  s.status='closing';s.close_requested=true;s.emergency_exit={remaining_units:[700,0]};
  assert.match(ctx.controlStateText(s),/紧急平仓.*5%/);
  assert.doesNotMatch(ctx.controlStateText(s),/临时补/);
});

test('stop and close receipts remain distinct from completed execution, even during slow commands',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const posts=[];let polls=0,tick;
  const payload={ok:true,data:{csrf:'synthetic',view:{snapshot:{status:'needs_attention',lots:[],closed_groups:0,
    paused:true,stop_requested:true,close_requested:true,pending:{action:'close'}}}}};
  const ctx=vm.createContext({document:{getElementById:element,querySelectorAll:()=>[]},
    crypto:{randomUUID:()=>`synthetic-${posts.length}`},confirm:()=>true,
    fetch:(url,opts)=>{if(opts?.method==='POST')return new Promise(resolve=>posts.push({body:JSON.parse(opts.body),resolve}));
      polls++;return Promise.resolve({json:async()=>payload});},setInterval:fn=>{tick=fn;}});
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();
  const stop=ctx.act('stop');
  assert.match(element('notice').textContent,/等待后台确认/);
  await ctx.act('stop');assert.equal(posts.length,1,'same pending command is not sent twice');
  const before=polls;await tick();assert.ok(polls>before,'status polls continue while a command waits');
  await ctx.refresh();assert.match(element('control-status').textContent,/已记录全部平仓请求.*未完成订单/);
  posts[0].resolve({json:async()=>({ok:true,data:{accepted:true}})});await stop;
  assert.match(element('notice').textContent,/停止新交易请求已记录/);
  const close=ctx.act('close_all');assert.equal(posts.length,2);
  posts[1].resolve({json:async()=>({ok:true,data:{accepted:true}})});await close;
  assert.match(element('notice').textContent,/不代表已全部成交/);
  assert.match(ctx.controlStateText({status:'stopped',stop_requested:true,pending:null}),/已有持仓不会/);
  assert.match(ctx.controlStateText({status:'needs_attention',close_requested:true,pending:null}),/异常尚需复核/);
});

test('parameter text describes the loaded rules, including unchanged legacy accounts',()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const script=html.match(/<script>\s*([\s\S]*?)<\/script>/)[1];
  const ctx=vm.createContext({document:{getElementById(){return {}}},
    fetch:()=>new Promise(()=>{}),setInterval(){}});
  vm.runInContext(script,ctx);
  const newer=JSON.parse(fs.readFileSync(path.join(__dirname,'../config/strategy.example.json'),'utf8'));
  const legacy=JSON.parse(fs.readFileSync(path.join(__dirname,'fixtures/inventory/live-strategy.json'),'utf8'));
  assert.match(ctx.entryRulesText(newer),/网格间隔 5、10、20，之后固定20U；同价加仓至少 240 分钟，当前阶梯最多同时持有 5 组同价加仓/);
  assert.match(ctx.entryRulesText({...newer,market:'openai'}),/本阶梯每平完一组同价加仓可再用一个名额/);
  assert.match(ctx.entryRulesText({...newer,market:'anth'}),/每个网格阶段最多 5 次（网格双腿成交配平后重置）/);
  assert.match(ctx.entryRulesText(legacy),/在24小时内线性降低至5/);
  const moving=ctx.entryRulesText(newer);
  assert.match(moving,/每 5 分钟更新最近 8 小时.*首仓要求振幅至少 8U.*最低价差加振幅的 80%，且至少 5U/);
  assert.match(moving,/上涨和震荡可阶梯加仓、回落加仓，震荡还可同价加仓，下跌不加仓.*开仓和加仓连续确认 3 秒/);
  assert.match(moving,/整组可成交价差创 8 小时新高后回落至少 1U。每个高点只加一组，成交后下次高点须比本次高点至少高 5U/);
  assert.doesNotMatch(ctx.entryRulesText(legacy),/回落加仓/);
  assert.match(moving,/每组收窄 5U 后跟踪低点.*最大收窄的 10%.*最低 1U，最高 3U.*仍收窄至少 5U.*手续费和滑点，计入该组已结算资金费收支后预计净收益为正/);
  assert.doesNotMatch(moving,/线性降低|MA5m|高点回落|等待 15 分钟|收窄 7U|满 8 小时|新区间/);
  assert.match(ctx.entryRulesText(legacy),/网格间隔 2U；同价加仓至少 15 分钟，整轮最多 5 次/);
  assert.equal(ctx.entryRulesText(null),'请先配置或导入账户');
  assert.match(ctx.entryRulesText({...newer,group_notional:'150',max_loss_usdc:'300'}),/每组每边保证金约 50U（持仓金额约 150U），逐仓 3 倍；亏损保护 300U/);
});

test('manual rollback acknowledgement is explicit, market-bound and never starts trading',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const posts=[];let accept=false;
  const snapshot={status:'stopped',stop_requested:true,paused:true,consecutive_rollbacks:3,lots:[],closed_groups:0};
  const ctx=vm.createContext({document:{getElementById:element,querySelectorAll:()=>[]},
    crypto:{randomUUID:()=>`manual-${posts.length}`},confirm:()=>accept,setInterval(){},
    fetch:async(url,opts)=>opts?.method==='POST'?(posts.push({url,body:JSON.parse(opts.body)}),{json:async()=>({ok:true,data:{message:'verified; still stopped'}})}):
      {json:async()=>({ok:true,data:{csrf:'synthetic',view:{snapshot}}})}});
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();assert.equal(element('rollback-recovery').hidden,false);
  const call=html.match(/onclick="(act\('confirm_rollback_recovery'[^\"]+)"/)[1];
  await vm.runInContext(call,ctx);assert.equal(posts.length,0,'cancelled confirmation sends nothing');
  accept=true;await vm.runInContext(call,ctx);
  assert.equal(posts.length,1);assert.equal(posts[0].body.command,'confirm_rollback_recovery');
  assert.equal(posts[0].body.confirmation,'CONFIRM_OPENAI_ROLLBACK_RECOVERY');
  assert.match(element('notice').textContent,/still stopped/);
  snapshot.consecutive_rollbacks=0;await ctx.refresh();assert.equal(element('rollback-recovery').hidden,true);
  snapshot.entry_margin_block={rejection:'margin_not_allowed'};await ctx.refresh();
  assert.equal(element('rollback-recovery').hidden,false);assert.match(element('control-status').textContent,/保证金拒单/);
  assert.equal(posts.length,1,'success must not send start or any order');
});

test('paper console renders both core identities without shadowing response data',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/paper.html'),'utf8');
  const elements=new Map();
  const element=()=>({children:[],append(x){this.children.push(x);if(x.id)elements.set(x.id,x)},replaceChildren(){this.children=[]}});
  elements.set('profiles',element());
  const config=JSON.parse(fs.readFileSync(path.join(__dirname,'../config/strategy.example.json'),'utf8'));
  const payload={ok:true,data:{paper_build:true,live_build:false,csrf:'synthetic',
    build:{version:'test',strategy_core_sha256:'a'.repeat(64)},rules_fingerprint:'b'.repeat(64),
    view:{snapshot:{config,status:'stopped',lots:[],closed_groups:0,time_adds_used:2}}}};
  const ctx=vm.createContext({document:{getElementById:id=>elements.get(id),createElement:element},
    fetch:async()=>({json:async()=>payload}),setInterval(){}});
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();
  for(const market of ['openai','anth']){
    const text=elements.get(market).children.map(e=>e.textContent||'').join('\n');
    assert.match(text,/核心 a{12} · 参数 b{12}/);
    if(market==='openai') assert.match(text,/当前阶梯最多同时持有 5 组同价加仓 · 已占用 2 个名额/);
    else assert.match(text,/每个网格阶段最多 5 次 · 已用 2 次/);
  }
  delete config.accumulation.quota_scope;
  await ctx.refresh();
  assert.match(elements.get('openai').children.map(e=>e.textContent||'').join('\n'),/整轮最多 5 次 · 已用 2 次/);
});

test('emergency close has explicit 5 percent confirmation and physical progress, no cancel button',()=>{
 const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
 const paper=fs.readFileSync(path.join(__dirname,'../frontend/paper.html'),'utf8');
 assert.doesNotMatch(html,/cancel_close_all|取消全部平仓请求/);assert.doesNotMatch(paper,/cancel_close_all/);
 assert.match(html,/最大滑点 5%.*允许亏损/);
 const ctx=vm.createContext({document:{getElementById(){return {}}},fetch:()=>new Promise(()=>{}),setInterval(){}});
 vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
 const e={remaining_units:[-700,0],warnings:[],observed_ms:[1,1]};
 assert.doesNotMatch(ctx.controlStateText({status:'stopped',lots:[{units:70}],emergency_exit:{...e,completed_ms:1}}),/持仓为零/);
 assert.match(ctx.controlStateText({config:{market:'anth'},emergency_exit:e}),/剩余 Lighter 0\.007 \/ Entropy 0/);
 assert.match(ctx.controlStateText({emergency_exit:{...e,remaining_units:[0,0],flat_confirmed_ms:1}}),/原订单与成交记录仍在核对/);
 assert.equal(ctx.strategyStateText({status:'recovering',emergency_exit:{...e,remaining_units:[0,0],flat_confirmed_ms:1}}),'已清仓，正在核对账本');
 assert.equal(ctx.strategyStateText({status:'closing',emergency_exit:e}),'正在平仓');
 assert.match(ctx.controlStateText({status:'stopped',emergency_exit:{...e,completed_ms:1}}),/紧急全部平仓完成/);
});

test('same-market control page rejects a foreign profile payload before accepting its token',async()=>{
  let script=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8').match(/<script>\s*([\s\S]*?)<\/script>/)[1];
  script=script.replace('/*CONTROL_PROFILE*/','const controlProfile={id:"second",label:"OPENAI second"};');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const ctx=vm.createContext({document:{getElementById:element},setInterval(){},fetch:async()=>({json:async()=>({ok:true,data:{profile:{id:'openai',market:'openai'},csrf:'foreign-token'}})})});
  vm.runInContext(script,ctx);await ctx.refresh();assert.equal(vm.runInContext('token',ctx),'');
});

test('account management renders same-market accounts separately and retries creation with the same ID',async()=>{
  const script=fs.readFileSync(path.join(__dirname,'../frontend/accounts.html'),'utf8').match(/<script>\s*([\s\S]*?)<\/script>/)[1];
  const element=()=>({children:[],append(...xs){this.children.push(...xs)},replaceChildren(...xs){this.children=xs}});
  const elements=new Map(['accounts','notice','add','market','label','feed','capital','account-summary','migration-warning'].map(k=>[k,element()]));
  elements.get('market').value='openai';elements.get('label').value='OPENAI <second>';elements.get('capital').value='10';
  const profiles=['openai','second','anth'].map(id=>({profile:{id,label:id==='second'?'OPENAI <second>':id,market:id==='anth'?'anth':'openai',control_path:`/accounts/${id}`,monitor_path:`/accounts/${id}/monitor`},loaded:true,status:'running',held_groups:id==='second'?9:2}));
  const posts=[];let fail=true;let uuid=0;const location={};
  const ctx=vm.createContext({document:{getElementById:id=>elements.get(id),createElement:element},location,setInterval(){},crypto:{randomUUID:()=>`request-${++uuid}`},fetch:async(url,opts)=>{
    if(opts?.method==='POST'){posts.push(JSON.parse(opts.body));if(fail)throw Error('response lost');return {json:async()=>({ok:true,data:{profile:{control_path:'/accounts/second'}}})};}
    return {json:async()=>({ok:true,data:{csrf:'management-token',profiles,shared_market_feeds:[{market:'openai',consumers:2}]}})};
  }});
  vm.runInContext(script,ctx);await ctx.refresh();assert.equal(elements.get('accounts').children.length,3);
  assert.equal(elements.get('accounts').children[1].children[0].textContent,'OPENAI <second>');
  assert.match(elements.get('feed').textContent,/2 套账户/);
  await ctx.addAccount();fail=false;await ctx.addAccount();assert.equal(posts.length,2);assert.equal(posts[0].id,posts[1].id);
  assert.equal(posts[0].capital_multiplier,10);assert.equal(posts[0].confirmation,'CREATE_ACCOUNT_PROFILE');assert.equal(location.href,'/accounts/second');
  assert.equal(elements.get('add').disabled,false);assert.ok(posts.every(p=>!p.command),'creating a slot never loads or starts trading');
  ctx.renderProfiles({profiles,migration_warning:'旧账户需核对'});
  assert.equal(elements.get('migration-warning').textContent,'旧账户需核对');
  assert.equal(elements.get('migration-warning').hidden,false);
  const only={...profiles[1],profile:{...profiles[1].profile,label:'OPENAI 账户',capital_multiplier:10}};
  ctx.renderProfiles({profiles:[only],single_openai:true});
  const cards=elements.get('accounts').children;
  assert.equal(cards.length,1);assert.equal(cards[0].children[0].textContent,'OPENAI 账户');
  assert.match(cards[0].children[4].textContent,/50U/);
  assert.equal(cards[0].children.at(-1).children[0].href,'/accounts/second');
  assert.equal(elements.get('migration-warning').hidden,true);
  assert.equal(elements.get('feed').textContent,'');
});


test('an unloaded account retains its safe bootstrap cause across refresh without starting trading',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  let failure={at_ms:100,operation:'launch',issue:{stage:'entropy_contract',code:'margin_mode_unsupported',message:'Entropy ANTH 保证金模式不受支持'}};
  const ctx=vm.createContext({document:{getElementById:element,querySelectorAll:()=>[]},setInterval(){},
    fetch:async(url,opts)=>{assert.ok(!opts?.method,'status refresh never posts a trading control');return {json:async()=>({ok:true,data:{view:null,startup_failure:failure}})}}});
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();assert.match(element('summary').textContent,/未加载/);
  assert.match(element('control-status').textContent,/entropy_contract.*margin_mode_unsupported/);
  failure=null;await ctx.refresh();assert.equal(element('control-status').textContent,'');
});

test('protected exits button preserves the latch and distinguishes stopped, active and faulty states',async()=>{
  const html=fs.readFileSync(path.join(__dirname,'../frontend/portable.html'),'utf8');
  const elements=new Map();const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const snapshot={status:'stopped',paused:true,stop_requested:true,entry_margin_block:{rejection:'preflight_funding'},lots:[{}],closed_groups:0};
  const posts=[];let accept=false;
  const ctx=vm.createContext({document:{getElementById:element,querySelectorAll:()=>[]},
    crypto:{randomUUID:()=>`exit-${posts.length}`},confirm:()=>accept,setInterval(){},
    fetch:async(url,opts)=>{
      if(opts?.method==='POST'){
        posts.push(JSON.parse(opts.body));snapshot.status='paused_entries';snapshot.stop_requested=false;
        return {json:async()=>({ok:true,data:{message:'仅平仓和止损已启用；保证金保护保留'}})};
      }
      return {json:async()=>({ok:true,data:{csrf:'synthetic',view:{snapshot}}})};
    }});
  vm.runInContext(html.match(/<script>\s*([\s\S]*?)<\/script>/)[1],ctx);
  await ctx.refresh();assert.equal(element('protected-exits').hidden,false);
  assert.match(element('control-status').textContent,/已停止，普通自动平仓未启用/);
  assert.match(element('rollback-count').textContent,/普通自动平仓未启用/);
  const call=html.match(/onclick="(act\('resume_protected_exits'[^\"]+)"/)[1];
  await vm.runInContext(call,ctx);assert.equal(posts.length,0);
  accept=true;await vm.runInContext(call,ctx);
  assert.equal(posts.length,1);assert.equal(posts[0].command,'resume_protected_exits');
  assert.equal(posts[0].confirmation,'RESUME_OPENAI_PROTECTED_EXITS');
  assert.match(element('summary').textContent,/仅平仓和止损/);
  assert.match(element('control-status').textContent,/保证金拒单保护保留，禁止开仓和加仓/);
  assert.ok(snapshot.entry_margin_block);assert.equal(snapshot.paused,true);
  snapshot.status='needs_attention';await ctx.refresh();
  assert.doesNotMatch(element('rollback-count').textContent,/仅平仓和止损已启用/);
  snapshot.status='stopped';snapshot.stop_requested=true;await ctx.refresh();
  assert.match(element('control-status').textContent,/普通自动平仓未启用/);
  delete snapshot.entry_margin_block;await ctx.refresh();assert.equal(element('protected-exits').hidden,true);
  assert.equal(posts.length,1,'polling and mode changes must not submit additional controls');
});
