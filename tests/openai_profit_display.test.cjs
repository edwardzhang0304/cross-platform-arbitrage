const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const path=require('node:path');
const {quoteRows}=require('../frontend/openai-market-visuals.js');

function fixture(profile){
  const html=fs.readFileSync(path.join(__dirname,'../frontend/openai-live-monitor.html'),'utf8');
  const code=html.match(/<script>\s*([\s\S]*?)<\/script>/)[1];
  const elements=new Map();
  const element=id=>{if(!elements.has(id))elements.set(id,{});return elements.get(id)};
  const context=vm.createContext({document:{getElementById:element},
    window:{InventoryProfile:profile,OpenaiMarketVisuals:{renderCharts(){},displayDirection(){return 'shortL'},renderQuoteCards(){},quoteRows}},
    fetch:()=>new Promise(()=>{}),setInterval(){}});
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../frontend/glass-ui.js'),'utf8'),context);
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../frontend/inventory-components.js'),'utf8'),context);
  vm.runInContext(code,context);
  const payload={ok:true,live_build:true,process_dry_run:false,view:{
    snapshot:{config:{mode:'live',max_groups:20},direction:'lighter_short',lots:[
      {id:'a',level:0,opened_ms:1000,units:80,entry_spread:'7.61'},
      {id:'b',level:20,opened_ms:2000,units:90,entry_spread:'10.2'}],fills:{}},
    books:[100,95].map(price=>({connected:true,received_ms:Date.now(),bids:[{price,units:170}],asks:[{price:price+1,units:170}]})),
    net_pnl:'-0.28'}};
  return {render:()=>context.render(payload),payload,element};
}

test('held pairs show the original entry status even after earlier groups close',()=>{
  const f=fixture(),s=f.payload.view.snapshot;
  const statuses=()=>{
    f.render();
    return Array.from(f.element('lots').innerHTML.matchAll(/data-field="entry_status" data-label="状态"[^>]*>([^<]+)<\/td>/g),m=>m[1]);
  };
  s.lots.push({...s.lots[1],id:'c',level:1},{...s.lots[1],id:'d',level:1003});
  assert.deepEqual(statuses(),['首次开仓','同价加仓','阶梯加仓','回落加仓']);
  assert.match(f.element('inventory-tables').innerHTML,/data-field="entry_status"[^>]*>状态<\/th>/);
  assert.doesNotMatch(f.element('inventory-tables').innerHTML,/data-field="direction"|>方向<\/th>/);
  assert.doesNotMatch(f.element('lots').innerHTML,/Lighter|Entropy/);
  s.lots.shift();
  s.lots[0].units=20;
  s.time_add_lot_ids=[];
  assert.deepEqual(statuses(),['同价加仓','阶梯加仓','回落加仓']);
});

test('entry status respects the configured grid, manual and legacy levels and missing data',()=>{
  const f=fixture(),s=f.payload.view.snapshot;
  s.config.max_groups=8;
  s.manual_entry_ids=['0','1002'];
  s.lots=[0,7,8,12,1002,1003,1000,1001,null,undefined,-1,1004].map(level=>({level,id:String(level)}));
  f.render();
  const cells=Array.from(f.element('lots').innerHTML.matchAll(/data-field="entry_status"[^>]*>([^<]+)<\/td>/g),m=>m[1]);
  assert.deepEqual(cells,['首次开仓','阶梯加仓','同价加仓','同价加仓','手动加仓','回落加仓','区间加仓','区间加仓','—','—','—','—']);
  assert.ok(cells.every(label=>label==='—'||label.length===4));
});

test('net profit marks only a shallow-book valuation and returns to normal when depth recovers',()=>{
  const f=fixture(),v=f.payload.view;
  v.profit_accounting={closed_net_profit:'4.25'};
  v.net_pnl=null;
  v.books[1].bids[0].units=140;
  v.risk_valuation={depth_complete:false,unseen_exit_units:[0,30]};
  for(const [value,text,color] of [
    ['-7.541','≈ -7.54 U','badtext'],['12.3456','≈ 12.35 U','good'],[0,'≈ 0.00 U',''],
    [null,'—',''],['invalid','—','']
  ]){
    v.risk_valuation.estimated_total_pnl=value;
    f.render();
    assert.equal(f.element('pnl').textContent,text);
    assert.equal(f.element('pnl').className,color);
    assert.equal(f.element('closed-pnl').textContent,'4.25 U');
  }
  v.books[1].bids[0].units=170;
  v.risk_valuation={depth_complete:true,estimated_total_pnl:'12.3456'};
  f.render();assert.equal(f.element('pnl').textContent,'—');
  v.net_pnl='12.3456';
  f.render();assert.equal(f.element('pnl').textContent,'12.35 U');
});

test('either book going stale, disconnecting or losing a quote clears both kinds of net profit',()=>{
  for(const net of ['1.23',null])for(const side of [0,1]){
    const f=fixture(),v=f.payload.view,book=v.books[side];
    v.snapshot.config.book_max_age_ms=500;
    v.net_pnl=net;
    v.risk_valuation={depth_complete:net!=null,estimated_total_pnl:'1.23'};
    v.profit_accounting={closed_net_profit:'4.25'};
    for(const change of [{received_ms:Date.now()-1000},{connected:false},{asks:[]}]){
      const original={...book};
      f.render();assert.equal(f.element('pnl').textContent,net==null?'≈ 1.23 U':'1.23 U');
      Object.assign(book,change);f.render();
      assert.equal(f.element('pnl').textContent,'—');
      assert.equal(f.element('pnl').className,'');
      assert.equal(f.element('closed-pnl').textContent,'4.25 U');
      Object.assign(book,original);
    }
  }
});

test('a risk estimate never overrides withheld net profit during recovery or emergency exit',()=>{
  const f=fixture(),v=f.payload.view;
  v.net_pnl=null;
  f.render();assert.equal(f.element('pnl').textContent,'—');
  v.risk_valuation={depth_complete:false,estimated_total_pnl:'-1'};
  v.snapshot.live_orphan={};
  f.render();assert.equal(f.element('pnl').textContent,'—');
  v.snapshot.live_orphan=null;
  v.snapshot.emergency_exit={completed_ms:null};
  f.render();assert.equal(f.element('pnl').textContent,'—');
  v.snapshot.emergency_exit.completed_ms=1;
  f.render();assert.equal(f.element('pnl').textContent,'≈ -1.00 U');
});

test('a completed emergency from an older round cannot label a held account flat',()=>{
  const f=fixture();
  Object.assign(f.payload.view.snapshot,{status:'stopped',emergency_exit:{completed_ms:1}});
  f.render();
  assert.equal(f.element('emergency-progress').hidden,true);
  assert.equal(f.element('emergency-progress').textContent,'');
});

test('old/incomplete accounting shows unknown group profit, not zero or a guessed total',()=>{
  const f=fixture();f.render();
  assert.equal((f.element('lots').innerHTML.match(/>—<\/td>/g)||[]).length,6);
  assert.equal(f.element('pnl').textContent,'-0.28 U');
  assert.match(f.element('pnl').title,/已结算资金费/);
  assert.equal(f.element('closed-pnl').textContent,'—');
  f.payload.view.profit_accounting={lots:[{lot_id:'a',remaining_funding:null,estimated_exit_net:null}]};
  f.render();
  assert.equal((f.element('lots').innerHTML.match(/>—<\/td>/g)||[]).length,6);
});

test('closed net profit displays independently with signed colors, zero and missing data',()=>{
  const f=fixture();
  for(const [value,text,color] of [
    ['0.47610838','0.48 U','good'],['-0.1234','-0.12 U','badtext'],
    ['0','0.00 U',''],['-0.001','-0.001 U','badtext'],['0.00300','0.003 U','good'],['0.120','0.12 U','good'],[null,'—',''],[undefined,'—',''],['invalid','—','']
  ]){
    f.payload.view.profit_accounting={closed_net_profit:value,lots:[]};
    f.render();
    assert.equal(f.element('closed-pnl').textContent,text);
    assert.equal(f.element('closed-pnl').className,color);
    assert.match(f.element('closed-pnl').title,/不含未平仓浮动盈亏/);
    assert.equal(f.element('pnl').textContent,'-0.28 U');
  }
});

test('group rows bind by ID, use signed funding and never subtract it again from total',()=>{
  const f=fixture();
  f.payload.view.profit_accounting={lots:[
    {lot_id:'b',remaining_funding:'0.012',estimated_exit_net:'0.025'},
    {lot_id:'a',remaining_funding:'-0.031629',estimated_exit_net:'-0.056'}]};
  f.render();
  const rows=f.element('lots').innerHTML.split('</tr>');
  assert.match(rows[0],/class="numeric badtext" title="-0\.03 U">-0\.03 U/);
  assert.match(rows[0],/class="numeric badtext" title="-0\.06 U">-0\.06 U/);
  assert.match(rows[1],/class="numeric good" title="0\.01 U">0\.01 U/);
  assert.equal(f.element('pnl').textContent,'-0.28 U');
  assert.equal(f.element('pnl').className,'badtext');
});


test('live monitor keeps its update timestamp without the read-only or MA badge',()=>{
  const f=fixture();f.render();
  assert.equal(f.element('mode-tag').hidden,true);
  assert.equal(f.element('mode-tag').textContent,'');
  assert.match(f.element('updated').textContent,/更新于/);
  const html=fs.readFileSync(path.join(__dirname,'../frontend/openai-live-monitor.html'),'utf8');
  assert.doesNotMatch(html,/真实账户 · 只读|MA5m|directional_means/);
  assert.match(html,/id="comparison-chart-note"[^]*?id="comparison-direction"[^]*?id="comparison-spread-label"[^]*?id="comparison-spread"[^]*?class="chart-toolbar"/);
});

test('ANTH paper page checks market/mode and keeps five decimal quantities',()=>{
  const f=fixture({market:'anth',mode:'paper',quantityDecimals:5,api:'/api/anth-inventory',symbols:['ANTHROPIC','io:ANTH']});
  assert.throws(()=>f.render(),/不匹配/);
  Object.assign(f.payload,{live_build:false,paper_build:true,process_dry_run:true});
  f.payload.view.snapshot.config={market:'anth',mode:'paper'};
  f.payload.view.snapshot.lots[0].units=637;
  f.render();assert.match(f.element('lots').innerHTML,/0\.00637/);
  assert.equal(f.element('mode-tag').textContent,'模拟账户 · 虚拟资金');
  assert.equal(f.element('mode-tag').hidden,false);
  f.payload.view.snapshot.config.market='openai';assert.throws(()=>f.render(),/不匹配/);
  f.payload.view.snapshot.config.market='anth';f.payload.view.snapshot.config.mode='live';assert.throws(()=>f.render(),/不匹配/);
});

test('daily profit replaces recent fills and uses the server Beijing calendar across year-end',()=>{
  const f=fixture(),view=f.payload.view;
  const shell=f.element('inventory-tables').innerHTML;
  assert.match(shell,/data-module="daily-profit"/);
  assert.doesNotMatch(shell,/最近成交|data-module="fills"/);
  const today=Date.UTC(2026,0,1)/86400000;
  view.profit_accounting={closed_net_profit:'12.34',daily_profit:{
    today, values:['1.2','-0.33','0','0','0','0','2.5'],total:'3.37'}};
  view.books=[]; // Realized profit is independent of order book freshness.
  f.render();
  const chart=f.element('daily-profit').innerHTML;
  assert.equal(f.element('closed-pnl').textContent,'12.34 U');
  assert.match(chart,/3\.37 U/);
  assert.equal((chart.match(/<time /g)||[]).length,7);
  assert.match(chart,/datetime="2025-12-26">12\/26</);
  assert.match(chart,/datetime="2026-01-01">今天</);
  assert.match(chart,/class="gain".*1\.20 U/);
  assert.match(chart,/class="loss".*-0\.33 U/);
  assert.match(chart,/class="flat"/);
  view.profit_accounting.daily_profit.today++;
  f.render();
  assert.match(f.element('daily-profit').innerHTML,/datetime="2026-01-02">今天</);
  assert.doesNotMatch(f.element('daily-profit').innerHTML,/2025-12-26/);
});

test('daily chart handles one-sided and flat periods and clears unverified data',()=>{
  const f=fixture(),view=f.payload.view;
  for(const [value,zero] of [[0,50],[1,100],[-1,0]]){
    view.profit_accounting={daily_profit:{today:20454,values:Array(7).fill(value),total:value*7}};
    f.render();
    const chart=f.element('daily-profit').innerHTML;
    assert(chart.includes('--zero:'+zero+'%'));
    assert.doesNotMatch(chart,/NaN|Infinity/);
  }
  for (const bad of [null,{today:20454,values:[],total:0},
    {today:20454,values:[1,2,3,4,5,6,null],total:21}]){
    view.profit_accounting.daily_profit=bad;
    f.render();
    assert.doesNotMatch(f.element('daily-profit').innerHTML,/daily-bar/);
    assert.match(f.element('daily-profit').innerHTML,/—/);
  }
});

test('live K-line opportunities align with the seven Beijing profit dates and preserve pending counts',()=>{
  const f=fixture(),view=f.payload.view,today=Date.UTC(2027,0,1)/86400000;
  const shell=f.element('inventory-tables').innerHTML;
  assert.match(shell,/每日收益[\s\S]*K 线机会[\s\S]*8 U \/ 份/);
  assert.match(shell,/盘口第一档不保证成交/);
  assert.equal(f.element('daily-opportunities').hidden,true);
  view.profit_accounting={daily_profit:{today,values:Array(7).fill(1),total:7}};
  const zero={total:0,captured:0,missed:0,pending:0};
  view.opportunities={days:[
    {day:today,total:6,captured:2,missed:3,pending:1},
    {day:today-6,...zero},{day:today-7,...zero},{day:today+2,...zero},
    {day:today-4,...zero,captured:'<img src=x>'}
  ]};
  view.books=[];
  f.render();
  assert.equal(f.element('daily-opportunities').hidden,false);
  const dates=id=>Array.from(f.element(id).innerHTML.matchAll(/datetime="([^"]+)"/g),m=>m[1]);
  assert.deepEqual(dates('daily-profit'),dates('opportunity-days'));
  const body=f.element('opportunity-days').innerHTML;
  const counts=Array.from(body.matchAll(/<tr>(.*?)<\/tr>/g),row=>Array.from(row[1].matchAll(/<td [^>]*>(.*?)<\/td>/g),m=>m[1]));
  assert.equal(counts.length,7);
  assert.deepEqual(counts[0],['0','0','0','0']);
  assert.deepEqual(counts[1],['—','—','—','—']);
  assert.deepEqual(counts[6],['6','2','3','1']);
  assert.doesNotMatch(body,/<img/);
  assert.match(body,/datetime="2027-01-01">今天</);
  view.profit_accounting.daily_profit.today++;
  f.render();
  assert.match(f.element('opportunity-days').innerHTML,/datetime="2027-01-01">01\/01<.*?data-field="pending">1</);
  assert.match(f.element('opportunity-days').innerHTML,/datetime="2027-01-02">今天<\/time><\/th><td [^>]*>—</);
  view.opportunities.days=[];
  f.render();
  assert.equal(f.element('daily-opportunities').hidden,true);
  assert.equal(f.element('opportunity-days').innerHTML,'');
  assert.match(f.element('daily-profit').innerHTML,/7\.00 U/);
  assert.doesNotMatch(fixture({market:'openai',mode:'paper'}).element('inventory-tables').innerHTML,/daily-opportunities/);
});

test('K-line opportunities remain independent of missing daily profit and clear after disconnection',()=>{
  const {create}=require('../frontend/inventory-components.js');
  const elements={},get=id=>elements[id]??={};
  const components=create({mode:'live',quantityDecimals:4},get);
  components.mount();
  const day=Math.floor((Date.now()+28800000)/86400000)-1;
  components.render({snapshot:{},opportunities:{days:[{day,total:1,captured:1,missed:0,pending:0}]}},false);
  assert.equal(get('daily-opportunities').hidden,false);
  assert.match(get('opportunity-days').innerHTML,/data-field="captured" class="good">1</);
  assert.doesNotMatch(get('daily-profit').innerHTML,/daily-bars/);
  components.clearDaily();
  assert.equal(get('daily-opportunities').hidden,true);
  assert.equal(get('opportunity-days').innerHTML,'');
});

test('shared account and lot components preserve each market precision and escape display values',()=>{
  for(const market of ['openai','anth'])for(const mode of ['live','paper']){
    const decimals=market==='anth'?5:4;
    const f=fixture({market,mode,quantityDecimals:decimals});
    Object.assign(f.payload,{live_build:mode==='live',paper_build:mode==='paper',process_dry_run:mode==='paper'});
    f.payload.view.snapshot.config={market,mode};
    f.payload.view.accounts=[
      {venue:'entropy',equity:null,free_margin:'10.25',position_units:637,isolated:true,leverage:'<img src=x onerror=alert(1)>',open_orders:0},
      {venue:'lighter',equity:'100.01',free_margin:'90.2',position_units:-637,isolated:true,leverage:3,open_orders:0}
    ];
    f.payload.view.snapshot.lots[0].units=637;
    f.render();
    const accounts=f.element('accounts').innerHTML,lots=f.element('lots').innerHTML;
    assert(!accounts.includes('data-field="open_orders"'));
    assert(!f.element('inventory-tables').innerHTML.includes('挂单'));
    for(const label of ['权益','可用于加仓','持仓数量','保证金模式'])assert(accounts.includes(`data-label="${label}"`));
    const quantity=(637/(10**decimals)).toFixed(decimals);
    assert.match(accounts,new RegExp(`>${quantity.replace('.','\\.')}<`));
    assert(lots.includes('>'+quantity+'<'));
    assert(accounts.indexOf('Lighter RH')<accounts.indexOf('Entropy'));
    assert.match(accounts,/data-field="equity"[^>]*>—<\/td>/);
    assert(!accounts.includes('<img'));
    assert.match(accounts,/&lt;img/);
    assert.match(f.element('inventory-tables').innerHTML,mode==='paper'?/两平台虚拟账户/:/两平台真实账户/);
  }
});

test('isolated entry funds distinguish valuation, transferable collateral and unknown evidence',()=>{
  const f=fixture();
  const row={venue:'lighter',equity:'110',free_margin:'28',position_units:-1600,isolated:true,leverage:3,authenticated:true,observed_ms:Date.now(),
    entry_margin:{reported_available:'28',collateral:'0.1',isolated_only:true}};
  f.payload.view.accounts=[row];f.render();
  assert.match(f.element('accounts').innerHTML,/平台显示可用 28.00 U/);
  assert.match(f.element('accounts').innerHTML,/>0.10 U<\/td>/);
  row.entry_margin.collateral=null;f.render();assert.match(f.element('accounts').innerHTML,/>待核对<\/td>/);
  row.entry_margin.collateral='100';row.entry_margin.isolated_only=false;
  f.render();assert.match(f.element('accounts').innerHTML,/>待核对<\/td>/);
  row.entry_margin=null;f.render();assert.match(f.element('accounts').innerHTML,/>28.00 U<\/td>/);
});

test('per-lot decay targets come from backend and bind by lot ID',()=>{
  const f=fixture();f.payload.view.profit_accounting={lots:[
    {lot_id:'b',take_profit_contraction:'15',exit_spread_ceiling:'35'},
    {lot_id:'a',take_profit_contraction:'5',exit_spread_ceiling:'2.61'}]};
  f.render();const rows=f.element('lots').innerHTML.split('</tr>');
  assert.match(rows[0],/平仓价差上限 2.61 U/);
  assert.match(rows[1],/平仓价差上限 35.00 U/);
  assert.match(f.element('inventory-tables').innerHTML,/当前需收窄/);
});
test('monitor shows the loaded entry confirmation without changing legacy values',()=>{
  const f=fixture();
  f.render();
  assert.doesNotMatch(f.element('status-line').textContent,/确认/);
  for (const seconds of [3,5]) {
    f.payload.view.snapshot.config.entry_confirmation_ms=seconds*1000;
    f.render();
    assert.ok(f.element('status-line').textContent.includes('开仓和加仓确认 '+seconds+' 秒'));
  }
});
test('moving-spread lot tooltips distinguish activation from tracking',()=>{
  const f=fixture(),v=f.payload.view;
  v.snapshot.config.moving_spread=true;
  v.profit_accounting={lots:[
    {lot_id:'b',take_profit_contraction:'5',exit_spread_ceiling:'5.2',trailing_rebound_spread:'3.21'},
    {lot_id:'a',take_profit_contraction:'5',exit_spread_ceiling:'2.61',trailing_rebound_spread:null}
  ]};
  f.render();
  const rows=f.element('lots').innerHTML.split('</tr>');
  assert.match(rows[0],/降至 2.61 U 时启动移动止盈/);
  assert.match(rows[1],/反弹到 3.21 U 且收窄至少 5.00 U/);
  v.profit_accounting.lots[0].trailing_rebound_spread=null;
  f.render();
  assert.match(f.element('lots').innerHTML,/降至 5.20 U 时启动移动止盈/);
  assert.doesNotMatch(f.element('inventory-tables').innerHTML,/线性降低/);
});

test('per-lot break-even replaces the rebound hint, with a stop only for protected groups',()=>{
  const f=fixture(),v=f.payload.view;
  v.snapshot.config.moving_spread=true;
  v.profit_accounting={lots:[
    {lot_id:'b',take_profit_contraction:'5',exit_spread_ceiling:'5.2',breakeven_exit:false,group_loss_limit:'10'},
    {lot_id:'a',take_profit_contraction:'6.8409',exit_spread_ceiling:'0.7691',trailing_rebound_spread:'1.25',breakeven_exit:true}
  ]};
  f.render();
  const rows=f.element('lots').innerHTML.split('</tr>');
  assert.match(rows[0],/保本退出.*0.77 U.*不等反弹.*>6.84 U<\/td>/);
  assert.doesNotMatch(rows[0],/反弹到|触发止损/);
  assert.match(rows[1],/移动止盈.*10.00 U 时触发止损/);
  assert.doesNotMatch(rows[1],/保本退出/);
});

test('U amounts round to cents, preserve small fees and keep their sign across cards and bars',()=>{
  const {amount,amountNumber}=require('../frontend/glass-ui.js');
  for(const [value,label] of [[0,'0.00'],[-0,'0.00'],['0.120','0.12'],['0.126','0.13'],['0.00300','0.003'],
    ['-0.00790','-0.0079'],['0.0000000001','0.0000000001'],[1.005,'1.01'],[1000,'1000.00']]){
    assert.equal(amountNumber(value),label);
  }
  assert.equal(amount('1000.004'),'1,000.00 U');
  assert.equal(amount('not a quote'),'—');
  const f=fixture();
  f.payload.view.profit_accounting={daily_profit:{today:20454,values:['0.003','-0.00102',0,0,0,'0.12','0.127'],total:'0.24898'}};
  f.render();
  const html=f.element('daily-profit').innerHTML;
  for(const label of ['0.003','-0.00102','0.00','0.12','0.13'])assert.ok(html.includes('<b>'+label+'</b>'));
  assert.match(html,/0\.25 U/);
});
