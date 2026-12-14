const {test}=require('node:test');
const assert=require('node:assert/strict');
const ui=require('../frontend/control-center.js');
test('a verified zero balance is shown while stale or failed evidence stays unknown',()=>{
 const shared=require('../frontend/glass-ui.js');
 const fresh={equity:'0',free_margin:'0',authenticated:true,observed_ms:10000};
 assert.equal(ui.entryAvailable(shared.accountForDisplay(fresh,10001)).text,'0.00 U');
 for(const a of [{...fresh,observed_ms:1},{...fresh,authenticated:false},{...fresh,observed_ms:20000}]){
   a.equity='197.57';a.free_margin='197.57';
   const display=shared.accountForDisplay(a,10001);
   assert.equal(display.equity,null);assert.equal(ui.entryAvailable(display).text,'—');
   assert.equal(a.equity,'197.57');
 }
 const deposited={...fresh,equity:'100',free_margin:'100'};
 assert.equal(ui.entryAvailable(shared.accountForDisplay(deposited,10001)).text,'100.00 U');
});
test('display never treats isolated floating profit as funding for a new entry',()=>{
 const a={free_margin:'28.60',entry_margin:{isolated_only:true,collateral:'0.10',reported_available:'28.60'}};
 assert.equal(ui.entryAvailable(a).text,'0.10 U');
 a.entry_margin.collateral=null;assert.equal(ui.entryAvailable(a).text,'待核对');
 a.entry_margin.isolated_only=false;assert.equal(ui.entryAvailable(a).text,'待核对');
 a.entry_margin=null;assert.equal(ui.entryAvailable(a).text,'28.60 U');
 assert.equal(ui.entryAvailable({}).text,'—');
});
test('paired status requires fresh authenticated real evidence and both ledger legs',()=>{
 const v={snapshot:{config:{account_max_age_ms:3000},positions:[{units:-700},{units:700}]},accounts:[{venue:'lighter',position_units:-700,authenticated:true,observed_ms:9000},{venue:'entropy',position_units:700,authenticated:true,observed_ms:9000}]};
 assert.equal(ui.paired(v,10000).ok,true);assert.equal(ui.paired(v,13000).ok,false);
 v.accounts[0].authenticated=false;assert.equal(ui.paired(v,10000).ok,false);v.accounts[0].authenticated=true;
 v.snapshot.pending={};assert.equal(ui.paired(v,10000).ok,false);v.snapshot.pending=null;
 v.snapshot.positions[1].units=0;assert.equal(ui.paired(v,10000).ok,false);v.snapshot.positions[1].units=700;
 v.accounts[1].position_units=null;assert.equal(ui.paired(v,10000).ok,false);v.accounts[1].position_units=700;
 v.snapshot.emergency_exit={flat_confirmed_ms:1};assert.equal(ui.paired(v,10000).ok,false);
});
test('states distinguish protected exits, warmup and flat-but-unreconciled exit',()=>{
 assert.equal(ui.state({status:'paused_entries'}).text,'仅平仓和止损');
 assert.equal(ui.state({status:'warming'}).text,'行情预热中');
 assert.equal(ui.state({status:'running',emergency_exit:{flat_confirmed_ms:1}}).text,'已清仓，账本核对中');
 assert.equal(ui.state(null).text,'未加载');assert.equal(ui.state({status:'needs_attention'}).tone,'bad');
});
test('shared account navigation preserves account scope on both screens and escapes labels',()=>{
 const fs=require('node:fs'),vm=require('node:vm');
 const ctx=vm.createContext({document:{createElement:()=>({setAttribute(k,v){this[k]=v}})}});
 vm.runInContext(fs.readFileSync(require('node:path').join(__dirname,'../frontend/glass-ui.js'),'utf8'),ctx);
 const items=[{profile:{id:'first',label:'OPENAI 账号1',control_path:'/',monitor_path:'/openai-inventory'},loaded:true,status:'running'},{profile:{id:'second',label:'<img onerror=bad()>',control_path:'/accounts/second',monitor_path:'/accounts/second/monitor'},loaded:true,status:'paused_entries'}];
 for(const monitor of [false,true]){
  const element={children:[],replaceChildren(){this.children=[]},append(a){this.children.push(a)},querySelector(){return null}};
  ctx.GlassUI.createAccountNavigation(element,'second',monitor).render(items);
  assert.equal(element.children[0].href,monitor?'/openai-inventory':'/');
  assert.equal(element.children[1].href,monitor?'/accounts/second/monitor':'/accounts/second');
  assert.equal(element.children[1]['aria-current'],'page');
  assert.match(element.children[1].innerHTML,/&lt;img/);
  assert.match(element.children[1].innerHTML,/仅平仓和止损/);
 }
});
test('styled confirmation cancels without a request and submits exactly once only after acceptance',async()=>{
 const fs=require('node:fs'),vm=require('node:vm');const elements=new Map();
 const get=id=>{if(!elements.has(id))elements.set(id,{textContent:'',value:'',open:false,attrs:{},dataset:{},classList:{add(){},remove(){}},setAttribute(k,v){this.attrs[k]=v},addEventListener(){},focus(){this.focused=true},showModal(){this.open=true},close(){this.open=false}});return elements.get(id)};
 const posts=[];const ctx=vm.createContext({document:{getElementById:get,createElement:()=>({setAttribute(){}}),querySelectorAll:()=>[],body:{classList:{add(){},remove(){}}}},MutationObserver:class{observe(){}},setInterval(){},crypto:{randomUUID:()=> 'synthetic-confirm-id'},fetch:async(url,opts)=>{if(opts?.method==='POST')posts.push(JSON.parse(opts.body));return {json:async()=>({ok:true,data:{csrf:'synthetic',profile:{id:'second'},message:'accepted'}})}}});
 vm.runInContext(fs.readFileSync(require('node:path').join(__dirname,'../frontend/glass-ui.js'),'utf8'),ctx);
 vm.runInContext(fs.readFileSync(require('node:path').join(__dirname,'../frontend/control-center.js'),'utf8'),ctx);ctx.ControlCenter.render=()=>{};
 let script=fs.readFileSync(require('node:path').join(__dirname,'../frontend/portable.html'),'utf8').match(/<script>\s*([\s\S]*?)<\/script>/)[1].replace('/*CONTROL_PROFILE*/','const controlProfile={id:"second",label:"OPENAI 账号2"};');
 vm.runInContext(script,ctx);await ctx.refresh();
 const cancelled=ctx.act('close_all','CLOSE_ALL_POSITIONS','最大滑点 5%，允许亏损');
 assert.equal(get('confirmation-dialog').open,true);assert.equal(get('confirmation-cancel').focused,true);
 assert.match(get('confirmation-question').textContent,/OPENAI 账号2.*5%/);assert.equal(posts.length,0);
 ctx.ControlCenter.resolveConfirmation(false);await cancelled;assert.equal(posts.length,0);
 const accepted=ctx.act('close_all','CLOSE_ALL_POSITIONS','最大滑点 5%，允许亏损');
 ctx.ControlCenter.resolveConfirmation(true);ctx.ControlCenter.resolveConfirmation(true);await accepted;
 assert.equal(posts.length,1);assert.equal(posts[0].command,'close_all');assert.equal(posts[0].confirmation,'CLOSE_ALL_POSITIONS');
 assert.equal(get('confirmation-dialog').open,false);
});
test('automatic funding/depth pause is distinct from manual stop and protection',()=>{
 const shared=require('../frontend/glass-ui.js');
 const s={status:'paused_entries',paused:false,stop_requested:false,automatic_entry_pause:{active:true,cause:'funding'}};
 assert.equal(shared.automaticPause(s),true);
 assert.match(shared.entryPauseDescription(s),/资金或保证金不足.*自动解除/);
 s.automatic_entry_pause.cause='depth';assert.match(shared.entryPauseDescription(s),/本组盘口/);
 s.paused=true;assert.equal(shared.automaticPause(s),false);assert.equal(shared.entryPauseDescription(s),'');
 s.paused=false;s.status='stopped';assert.equal(shared.automaticPause(s),false);
 s.status='needs_attention';assert.equal(shared.entryPauseDescription(s),'');
});
test('automatic pause keeps manual hold available without a misleading resume button',()=>{
 const fs=require('node:fs'),vm=require('node:vm');const elements=new Map();
 const get=id=>{if(!elements.has(id))elements.set(id,{textContent:'',innerHTML:'',hidden:false,style:{},classList:{add(){},remove(){}},setAttribute(){},addEventListener(){},replaceChildren(){},append(){},querySelector(){return null}});return elements.get(id)};
 const ctx=vm.createContext({document:{getElementById:get,createElement:()=>({setAttribute(){}}),querySelectorAll:()=>[],body:{classList:{add(){},remove(){}}}},fetch:()=>new Promise(()=>{}),setInterval(){},MutationObserver:class{observe(){}}});
 for(const f of ['glass-ui.js','control-center.js'])vm.runInContext(fs.readFileSync(require('node:path').join(__dirname,'../frontend',f),'utf8'),ctx);
 const s={status:'paused_entries',paused:false,automatic_entry_pause:{active:true,cause:'funding'},lots:[],config:{}};
 const d={view:{snapshot:s,accounts:[],books:[]}};
 ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.equal(get('pause-control').hidden,false);assert.equal(get('start-control').hidden,true);assert.equal(get('stop-control').hidden,false);
 assert.match(get('status-description').textContent,/自动暂停/);assert.equal(get('pause-title').textContent,'保持暂停');
 s.paused=true;ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.equal(get('pause-control').hidden,true);assert.equal(get('start-control').hidden,false);
 assert.doesNotMatch(get('status-description').textContent,/自动解除/);
 s.status='needs_attention';s.deferred_rules_recovery=true;s.pending={action:'close'};
 ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.match(get('status-description').textContent,/仅接续旧平仓/);
 s.status='recovering_exposure';s.stop_requested=true;s.pending.minimum_recovery={original_units:70,added_units:0,exited_units:0};
 ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.equal(get('strategy-badge').textContent,'正在配平');
 assert.match(get('status-description').textContent,/停止常规交易后.*临时补足.*合并平仓/);
 assert.equal(get('start-control').hidden,true);
 s.status='needs_attention';s.pending.minimum_recovery.added_units=80;
 ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.equal(get('strategy-badge').textContent,'需要处理');
 assert.match(get('status-description').textContent,/后续只减仓/);
 s.status='stopped';s.pending=null;
 ctx.ControlCenter.render(d,{id:'synthetic',label:'测试',market:'openai'},[]);
 assert.equal(get('start-control').hidden,true);
 assert.match(get('status-description').textContent,/锁定此账户/);
});
