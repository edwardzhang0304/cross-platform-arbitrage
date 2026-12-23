const {test}=require('node:test');
const assert=require('node:assert/strict');
const {chartModel,renderCharts,renderQuoteCards,quoteRows,displayDirection}=require('../frontend/openai-market-visuals.js');
const FIVE=300000,HOUR=3600000,END=Date.UTC(2026,10,6,8,5),NOW=END-180000,START=END-8*HOUR;
const periods={'5m':FIVE,'1h':HOUR,'4h':4*HOUR,'1d':24*HOUR};
const midnight=Date.UTC(2026,11,17,16); // December 18, 00:00 Beijing
const point=(time_ms,spread=7)=>({time_ms,lighter_bid:100+spread,lighter_ask:101+spread,entropy_bid:99,entropy_ask:100});

// Offline SVG harness includes letterboxing, page scaling and the compact view.
function fixture({width=1300,height=245,zoom=1,left=40,top=20}={}) {
  const viewport={width,height,zoom,left,top};
  const matrix=()=>{
    const vb=viewport.width<580?480:1000,s=Math.min(viewport.width/vb,viewport.height/255)*viewport.zoom;
    return {s,tx:viewport.left+(viewport.width*viewport.zoom-vb*s)/2,
      ty:viewport.top+(viewport.height*viewport.zoom-255*s)/2};
  };
  class Element {
    constructor(tag){this.tag=tag;this.attrs={};this.children=[];this.events={};this.textContent='';}
    setAttribute(k,v){this.attrs[k]=String(v);}
    append(...children){this.children.push(...children);}
    replaceChildren(...children){this.children=children;}
    addEventListener(name,fn){(this.events[name]??=[]).push(fn);}
    dispatch(name,event={}){for(const fn of this.events[name]||[])fn(event);}
    getScreenCTM(){return {inverse:()=>{
      const {s,tx,ty}=matrix();return {a:1/s,d:1/s,e:-tx/s,f:-ty/s};
    }};}
    createSVGPoint(){return {x:0,y:0,matrixTransform(m){return {x:this.x*m.a+m.e,y:this.y*m.d+m.f};}};}
  }
  global.document={createElementNS:(_,tag)=>new Element(tag)};
  const root=new Element('div'),status=new Element('p'),hover=new Element('p'),entry=new Element('button'),exit=new Element('button');
  const caption=new Element('p'),buttons=Object.fromEntries(Object.keys(periods).map(k=>[k,new Element('button')]));
  const direction=new Element('span'),label=new Element('span'),spread=new Element('strong');
  Object.defineProperty(root,'clientWidth',{get:()=>viewport.width});
  Object.defineProperty(root,'clientHeight',{get:()=>viewport.height});
  const get=id=>id.startsWith('comparison-period-')?buttons[id.split('-').pop()]:({'comparison-candles':root,'comparison-chart-status':status,'comparison-chart-hover':hover,'comparison-chart-caption':caption,
    'comparison-direction':direction,'comparison-spread-label':label,'comparison-spread':spread,
    'comparison-chart-entry':entry,'comparison-chart-exit':exit})[id];
  const start=START+48*FIVE;
  const payload={status:{started_ms:START,observed_ms:NOW},chart_points:[point(start+1000,7),point(start+150000,9),point(start+299000,8),point(NOW,10)]};
  const render=()=>renderCharts(payload,get);
  const cursor=()=>root.children[0].children.find(n=>n.attrs['pointer-events']==='none');
  const move=(x,y=120)=>{const {s,tx,ty}=matrix();root.dispatch('pointermove',{clientX:x*s+tx,clientY:y*s+ty});};
  const candleNodes=()=>root.children[0].children.filter(n=>n.attrs['data-candle']);
  return {root,status,hover,entry,exit,payload,render,cursor,move,viewport,candleNodes,buttons,caption,direction,label,spread};
}
const near=(actual,expected)=>assert.ok(Math.abs(Number(actual)-expected)<1e-8,`${actual} != ${expected}`);

test('96 aligned five-minute slots cover eight hours, including the forming bar',()=>{
  const f=fixture();f.payload.chart_points=Array.from({length:28803},(_,i)=>point(NOW-(28802-i)*1000));
  const model=chartModel(f.payload.chart_points,NOW);
  assert.equal(model.candles.length,96);assert.equal(model.start,START);assert.equal(model.end,END);
  assert.equal(model.end-model.start,8*HOUR);assert.equal(model.rows[0].time_ms,START);
  assert.equal(model.candles.filter(c=>c.forming).length,1);
  assert.equal(model.candles[0].shortL.samples,300);assert.equal(model.candles[0].shortL.incomplete,false);
  assert.equal(model.candles.at(-1).shortL.samples,121);assert.equal(model.candles.at(-1).shortL.incomplete,false);
  assert.doesNotThrow(()=>f.render());assert.equal(f.candleNodes().length,96);
});

test('OHLC aggregates simultaneous spreads, sorts observations and keeps boundary samples in the next candle',()=>{
  const rows=[point(START+FIVE,12),point(START+299000,8),point(START+2000,11),point(START,7),point(START+3000,5)];
  // Independent platform extrema must never be subtracted to synthesize spread extrema.
  rows.push({time_ms:START+4000,lighter_bid:210,lighter_ask:211,entropy_bid:199,entropy_ask:200});
  const model=chartModel(rows,NOW),bar=model.candles[0].shortL;
  assert.deepEqual([bar.open,bar.high,bar.low,bar.close],[7,11,5,8]);
  assert.deepEqual(['open','high','low','close'].map(k=>model.candles[0].closeL[k]),[9,13,7,10]);
  assert.equal(model.candles[1].shortL.open,12);assert.equal(model.candles[1].shortL.samples,1);
  assert.equal(model.candles[0].shortL.incomplete,true);
});

test('sparse, invalid and future observations never invent candles or backfill gaps',()=>{
  const rows=[point(START-1),point(START),point(START+6*FIVE,9),point(NOW+1,100),point(END+FIVE,200)];
  const model=chartModel(rows,NOW);
  assert.equal(model.start,START);assert.equal(model.rows.length,2);
  assert.equal(model.candles.filter(c=>c.shortL).length,2);assert.equal(model.candles[1].shortL,null);
  assert.equal(model.candles.at(-1).shortL,null);
  assert.equal(chartModel([point(START-1)],NOW),null);
  assert.equal(chartModel([point(NOW+1)],NOW),null);
  const f=fixture();f.payload.chart_points=rows;f.render();f.move(519);
  assert.match(f.hover.textContent,/无有效报价$/);assert.equal(f.candleNodes().length,2);
  const invalid={time_ms:START+1000,lighter_bid:110,lighter_ask:109,entropy_bid:99,entropy_ask:100};
  const partial=chartModel([point(START),invalid,point(START+2000)],NOW).candles[0];
  assert.equal(partial.shortL.samples,2);assert.equal(partial.shortL.incomplete,true);
  assert.equal(partial.closeL.incomplete,true);
  const absent=chartModel([invalid],NOW);assert.equal(absent.candles[0].shortL,null);
});

test('forming bar updates within its slot and rolls once at the exact five-minute boundary',()=>{
  const before=chartModel([point(NOW),point(END-1,11)],END-1);
  const after=chartModel([point(NOW),point(END-1,11),point(END,12)],END);
  assert.equal(before.candles.at(-1).shortL.close,11);
  assert.equal(after.start,before.start+FIVE);assert.equal(after.candles.length,96);
  assert.equal(after.candles.at(-2).forming,false);assert.equal(after.candles.at(-2).shortL.close,11);
  assert.equal(after.candles.at(-1).forming,true);assert.equal(after.candles.at(-1).shortL.open,12);
});

test('all periods use Beijing clock boundaries, fixed rolling windows and simultaneous spread OHLC',()=>{
  for(const [period,ms] of Object.entries(periods)){
    const slots=period==='1d'?90:96;
    const rows=[point(midnight-ms,12),point(midnight-1000,13),point(midnight,4),point(midnight+1000,2),point(midnight+2000,9),point(midnight+3000,5)];
    const before=chartModel(rows,midnight-1,period),model=chartModel(rows,midnight+3000,period);
    assert.equal(model.candles.length,slots);
    assert.equal(model.candleMs,ms);
    assert.equal(model.start,midnight-(slots-1)*ms);
    assert.equal(model.start,before.start+ms);
    assert.equal(model.end,midnight+ms);
    assert.equal(model.candles.at(-2).shortL.close,13);
    assert.equal(model.candles.at(-2).forming,false);
    const last=model.candles.at(-1);
    assert.equal(last.forming,true);
    assert.equal(last.time_ms,midnight);
    assert.deepEqual([last.shortL.open,last.shortL.high,last.shortL.low,last.shortL.close],[4,9,2,5]);
    assert.deepEqual([last.closeL.open,last.closeL.high,last.closeL.low,last.closeL.close],[6,11,4,7]);
    assert.deepEqual([last.shortE.open,last.shortE.high,last.shortE.low,last.shortE.close],[-6,-4,-11,-7]);
    assert.deepEqual([last.closeE.open,last.closeE.high,last.closeE.low,last.closeE.close],[-4,-2,-9,-5]);
  }
});

const storedBar=(t,v=31)=>({open:v,high:v+4,low:v-4,close:v+1,first_ms:t,last_ms:t+1000,samples:2,incomplete:false});

test('archive wins within overlapping seconds while older and newer live points extend the edges only once',()=>{
  for(const period of Object.keys(periods)){
    const history={[period]:[{time_ms:midnight,shortL:storedBar(midnight+1250)}]};
    const original=JSON.stringify(history);
    const raw=[point(midnight,10),point(midnight+1100,999),point(midnight+2700,-999),point(midnight+3000,16)];
    const bar=chartModel(raw,midnight+3300,period,history).candles.at(-1).shortL;
    assert.deepEqual(bar,{open:10,high:35,low:10,close:16,first_ms:midnight,last_ms:midnight+3000,samples:4,incomplete:false});
    const restored=chartModel([point(midnight+2000,99)],midnight+3300,period,history);
    assert.equal(restored.candles.at(-1).shortL.high,35);
    assert.equal(restored.candles.at(-1).shortL.close,32);
    assert.equal(restored.candles.at(-1).shortL.samples,2);
    assert.equal(JSON.stringify(history),original);
  }
});

test('history without recent samples survives refresh and bad or misaligned archive bars fall back safely',()=>{
  const f=fixture(),day=24*HOUR,t=midnight-42*day;
  f.payload.status.observed_ms=midnight+3000;
  f.payload.chart_points=[];
  f.payload.research_candles={'1d':[
    {time_ms:t,shortL:storedBar(t),closeL:storedBar(t,35)},
    {time_ms:t+1,shortL:storedBar(t+1,99)},
    {time_ms:t-60*day,shortL:storedBar(t-60*day,99)},
    {time_ms:midnight,shortL:storedBar(midnight+4000,100)}
  ]};
  f.render();assert.equal(f.root.children.length,0);
  f.buttons['1d'].dispatch('click');f.render();
  assert.deepEqual(f.candleNodes().map(c=>Number(c.attrs['data-candle'])),[t]);
  assert.equal(f.candleNodes()[0].attrs['data-incomplete'],'true');
  f.exit.dispatch('click');assert.equal(f.candleNodes()[0].attrs['data-series'],'closeL');
  f.payload.chart_points=[point(midnight+2000,12)];
  for(const invalid of [undefined,{}, {'1d':'oops'}, {'1d':[{time_ms:midnight,shortL:{...storedBar(midnight),low:100}}]},f.payload.research_candles]){
    const model=chartModel(f.payload.chart_points,f.payload.status.observed_ms,'1d',invalid);
    assert.equal(model.candles.at(-1).shortL.open,12);
  }
});

test('period controls retain the selected series, restore historical candles, and use Beijing dates in tooltips and axes',()=>{
  const f=fixture(),spans=['8 小时','4 天','16 天','90 天'];
  f.payload.status.observed_ms=midnight+3000;
  f.payload.chart_points=[];
  f.payload.research_candles=Object.fromEntries(Object.entries(periods).map(([period,ms],i)=>[
    period,[{time_ms:midnight,shortL:storedBar(midnight,10+i),closeL:storedBar(midnight,20+i)}]
  ]));
  f.render();f.exit.dispatch('click');
  for(const [i,period] of Object.keys(periods).entries()){
    f.buttons[period].dispatch('click');f.render();f.move(961);
    assert.equal(f.exit.attrs['aria-pressed'],'true');
    assert.equal(f.buttons[period].attrs['aria-pressed'],'true');
    assert.equal(Object.values(f.buttons).filter(b=>b.attrs['aria-pressed']==='true').length,1);
    assert.ok(f.caption.textContent.includes(spans[i]));
    assert.equal(f.buttons[period].events.click.length,1);
    assert.equal(f.candleNodes()[0].attrs['data-series'],'closeL');
    // A conflicting parent snapshot must never overwrite its available 5m data.
    assert.ok(f.hover.textContent.includes('开 20.00'));
    assert.match(f.hover.textContent,/2026\/12\/18 00:00:00/);
    const ticks=f.root.children[0].children.filter(n=>n.attrs['data-axis']==='x').map(n=>n.textContent);
    assert.equal(ticks.at(-1),['00:05','12/18 01:00','12/18 04:00','12/18'][i]);
  }
});

test('stale Entropy remains visible while fresh Lighter is labeled independently',()=>{
  const now=1700000000000;
  const payload={available:true,symbols:['ANTHROPIC','io:ANTH'],status:{running:true,observed_ms:now,
    books:[now,now-15000].map(received_ms=>({bid:{price:2000},ask:{price:2001},received_ms,connected:true}))}};
  const quotes=quoteRows(payload,now,true);
  assert.deepEqual(quotes.map(q=>q.state),['行情有效','报价过期']);
  const element=()=>({children:[],textContent:'',append(...children){this.children.push(...children)},replaceChildren(){this.children=[]}});
  global.document={createElement:element}; const root=element();
  renderQuoteCards(quotes,'shortL',()=>root);
  assert.deepEqual(root.children.map(r=>r.children[3].textContent),['行情有效','报价过期']);
  assert.equal(root.children[1].children[3].className,'quote-state quote-stale');
  assert.match(root.children[1].children[3].title,/最近盘口/);
  assert(quoteRows(payload,now,false).every(q=>!q.fresh));
});

test('platform prices group thousands, round to cents and retain nonzero sub-cent prices',()=>{
  const payload={available:true,status:{running:true,observed_ms:NOW,
    books:[['1525.1234','1525.1289'],['0.00004','0.0075']].map(([bid,ask])=>({
      connected:true,received_ms:NOW,bid:{price:bid},ask:{price:ask}}))}};
  const quotes=quoteRows(payload,NOW,true);
  assert.deepEqual(quotes.map(q=>[q.sell,q.buy]),[['1,525.12','1,525.13'],['0.00004','0.0075']]);
  assert(quotes.every(q=>q.fresh));
  payload.status.books[0].ask.price='0';
  const invalid=quoteRows(payload,NOW,true)[0];
  assert.equal(invalid.buy,'—');assert.equal(invalid.fresh,false);
});

test('signed sub-cent spreads survive display rounding in all periods without rounding OHLC data',()=>{
  const f=fixture();
  f.payload.available=true;
  f.payload.snapshot={lots:[{units:1}],direction:'lighter_short'};
  f.payload.status.running=true;
  f.payload.status.books=[['99.9997','100.0012'],['100','100']].map(([bid,ask])=>({
    connected:true,received_ms:NOW,bid:{price:bid},ask:{price:ask}}));
  f.payload.chart_points=[{time_ms:NOW,lighter_bid:99.9997,lighter_ask:100.0012,entropy_bid:100,entropy_ask:100}];
  f.render();
  for(const period of Object.keys(periods)){
    f.buttons[period].dispatch('click');
    const latest=chartModel(f.payload.chart_points,NOW,period).candles.at(-1);
    assert.equal(latest.shortL.close,99.9997-100);
    assert.equal(latest.closeL.close,100.0012-100);
    for(const [button,expected] of [[f.entry,'-0.0003'],[f.exit,'0.0012']]){
      button.dispatch('click');f.move(961);
      assert.equal(f.spread.textContent,expected);
      const labels=f.root.children[0].children.filter(n=>n.attrs['data-extreme']).map(n=>n.attrs['aria-label']);
      assert.deepEqual(labels,['最高 '+expected,'最低 '+expected]);
      assert(f.hover.textContent.includes(['开','高','低','收'].map(label=>label+' '+expected).join('  ')));
      assert.match(f.candleNodes()[0].children.find(n=>n.tag==='title').textContent,/ · 开 /);
      assert(f.candleNodes()[0].children.find(n=>n.tag==='title').textContent.includes('收 '+expected));
    }
  }
});

test('the chart header follows fresh top quotes, direction and the selected spread across all periods',()=>{
  for(const reverse of [false,true]){
    const f=fixture();
    f.payload.available=true;
    f.payload.status.running=true;
    const books=f.payload.status.books=[1525.01,1492.23].map(price=>({
      connected:true,received_ms:NOW,bid:{price:String(price)},ask:{price:String(price+.2)}}));
    if(reverse)books.reverse();
    f.render();
    for(const period of Object.keys(periods)){
      f.buttons[period].dispatch('click');
      assert.equal(f.direction.textContent,reverse?'空 Entropy / 多 Lighter':'空 Lighter / 多 Entropy');
      f.entry.dispatch('click');
      assert.equal(f.label.textContent,'开仓价差 · Bid−Ask');
      assert.equal(f.spread.textContent,'32.58');
      f.exit.dispatch('click');
      assert.equal(f.label.textContent,'平仓价差 · Ask−Bid');
      assert.equal(f.spread.textContent,'32.98');
      assert(!f.root.children[0].children.some(n=>n.tag==='text'&&/空 |开仓价差|平仓价差/.test(n.textContent)));
    }
    books[0].connected=false;f.render();assert.equal(f.spread.textContent,'—');
    books[0].connected=true;books[0].received_ms-=5000;
    f.render();assert.equal(f.spread.textContent,'—');
    books[0].received_ms=NOW;books[0].ask.price='1';
    f.render();assert.equal(f.spread.textContent,'—');
    f.payload.status.books=[];f.render();assert.equal(f.spread.textContent,'—');
  }
});

test('a market crossover preserves both signed spreads for the held direction, then switches when flat',()=>{
  for(const reverse of [false,true]){
    const f=fixture();
    const s=f.payload.snapshot={lots:[{units:1}],direction:reverse?'lighter_short':'lighter_long'};
    f.payload.available=true;
    f.payload.status.running=true;
    const books=f.payload.status.books=[110,100].map(price=>({
      connected:true,received_ms:NOW,bid:{price},ask:{price:price+1}}));
    if(reverse)books.reverse();
    f.render();
    assert.equal(f.direction.textContent,reverse?'空 Lighter / 多 Entropy':'空 Entropy / 多 Lighter');
    assert.equal(f.candleNodes()[0].attrs['data-series'],reverse?'shortL':'shortE');
    assert.equal(f.spread.textContent,'-11.00');
    f.exit.dispatch('click');
    assert.equal(f.spread.textContent,'-9.00');
    assert.equal(f.candleNodes()[0].attrs['data-series'],reverse?'closeL':'closeE');
    s.lots=[];f.render();
    assert.equal(f.direction.textContent,reverse?'空 Entropy / 多 Lighter':'空 Lighter / 多 Entropy');
    assert.equal(f.candleNodes()[0].attrs['data-series'],reverse?'closeE':'closeL');
    assert.equal(f.spread.textContent,'11.00');
  }
});

test('chart keeps missing latest quotes silent and still renders available history',()=>{
  const f=fixture();f.payload.chart_points.at(-1).entropy_bid=null;
  f.payload.chart_points.at(-1).entropy_ask=null;
  f.render();assert.equal(f.status.textContent,'');assert.equal(f.candleNodes().length,1);
  f.payload.chart_points.at(-1).entropy_bid=99;f.payload.chart_points.at(-1).entropy_ask=100;
  f.render();assert.equal(f.status.textContent,'');
  f.payload.chart_points=[];f.render();assert.equal(f.status.textContent,'等待有效行情');
});

test('delayed live transport is distinguished from fresh trading prices and disconnection',()=>{
  const now=1700000000000;
  const payload={available:true,status:{running:true,observed_ms:now,books:[{},{}],market_transport:[{},
    {ws_connected:true,last_ws_message_ms:now,last_ws_source_age_ms:6000}]}};
  let quote=quoteRows(payload,now,true)[1];
  assert.equal(quote.state,'行情延迟 · 约 6.0 秒');assert.equal(quote.buy,'—');assert.equal(quote.fresh,false);
  payload.status.books[1]={bid:{price:2000},ask:{price:2001},received_ms:now-60_000,connected:true};
  quote=quoteRows(payload,now,true)[1];assert.equal(quote.state,'行情延迟 · 约 6.0 秒');assert.equal(quote.fresh,false);
  payload.status.books[1].received_ms=now-200; // Independently fresh REST may bridge delayed WS.
  assert.equal(quoteRows(payload,now,true)[1].fresh,true);
  payload.status.books[1].received_ms=now-60_000;
  assert.equal(quoteRows(payload,now,false)[1].state,'连接中断 · 旧报价');
  payload.status.market_transport[1].ws_connected=false;
  assert.equal(quoteRows(payload,now,true)[1].state,'报价过期');
  payload.status.market_transport[1]={ws_connected:true,last_ws_message_ms:now,last_ws_source_age_ms:200};
  payload.status.books[1].received_ms=now-200;
  assert.equal(quoteRows(payload,now,true)[1].fresh,true);
});

test('quote cards keep Lighter then Entropy when the trading direction changes',()=>{
  const element=()=>({children:[],textContent:'',append(...children){this.children.push(...children)},replaceChildren(){this.children=[]}});
  const root=element();
  global.document={createElement:element};
  const quotes=[{platform:'Lighter RH',symbol:'ANTHROPIC',buy:'2110.00',sell:'2109.90'},
    {platform:'Entropy',symbol:'io:ANTH',buy:'2073.40',sell:'2073.20'}];
  for(const direction of ['shortL','shortE','shortL']){
    renderQuoteCards(quotes,direction,()=>root);
    assert.deepEqual(root.children.map(row=>row.children[0].textContent),['Lighter RH','Entropy']);
    assert.deepEqual(root.children.map(row=>row.children[2].textContent),['2109.90','2073.20']);
  }
});

test('cursor uses SVG coordinates across wide, tall, zoomed and compact layouts',()=>{
  for(const box of [{width:1300},{width:580,height:500},{width:930,zoom:1.75,left:-120,top:80},{width:360}]){
    const f=fixture(box),x=box.width<580?259:519;f.render();f.move(x);
    const scale=Math.min(f.viewport.width/(box.width<580?480:1000),f.viewport.height/255);
    for(const axis of f.root.children[0].children.filter(n=>n.attrs['data-axis']))near(Number(axis.attrs['font-size'])*scale,14);
    near(f.cursor().attrs.x1,x);assert.equal(f.cursor().attrs.visibility,'visible');
    assert.match(f.hover.textContent,/Bid−Ask · 开 7.00  高 9.00  低 7.00  收 8.00/);
    f.move(x+1);near(f.cursor().attrs.x1,x+1);
  }
});

test('series switch preserves direction, OHLC and selection across refreshes with one listener',()=>{
  for(const reverse of [false,true]){
    const f=fixture();if(reverse)for(const p of f.payload.chart_points){
      [p.lighter_bid,p.entropy_bid]=[p.entropy_bid,p.lighter_bid];
      [p.lighter_ask,p.entropy_ask]=[p.entropy_ask,p.lighter_ask];
    }
    const original=JSON.stringify(f.payload);f.render();f.move(519);
    assert.equal(displayDirection(f.payload),reverse?'shortE':'shortL');
    assert.equal(f.candleNodes()[0].attrs['data-series'],reverse?'shortE':'shortL');
    assert.equal(f.entry.attrs['aria-pressed'],'true');f.exit.dispatch('click');
    assert.equal(f.candleNodes()[0].attrs['data-series'],reverse?'closeE':'closeL');
    assert.equal(f.exit.attrs['aria-pressed'],'true');assert.equal(f.entry.attrs['aria-pressed'],'false');
    assert.match(f.hover.textContent,/Ask−Bid · 开 9.00  高 11.00  低 9.00  收 10.00/);
    for(let i=0;i<10;i++)f.render();
    assert.equal(f.exit.events.click.length,1);assert.equal(f.root.events.pointermove.length,1);
    assert.equal(f.exit.attrs['aria-pressed'],'true');assert.equal(JSON.stringify(f.payload),original);
  }
});

test('a stationary cursor updates OHLC after refresh without snapping to other buckets',()=>{
  const f=fixture();f.render();f.move(519);const old=f.cursor();
  f.payload.chart_points[1].lighter_bid=110;f.render();
  assert.notEqual(f.cursor(),old);near(f.cursor().attrs.x1,519);
  assert.match(f.hover.textContent,/高 10.00/);
  f.move(742);near(f.cursor().attrs.x1,742);assert.match(f.hover.textContent,/无有效报价$/);
});

test('leaving the plot, cancelling or losing history clears the readout',()=>{
  const f=fixture();f.render();
  for(const [x,y] of [[60,120],[970,120],[519,30],[519,235]]){
    f.move(519);f.move(x,y);assert.equal(f.cursor().attrs.visibility,'hidden');assert.equal(f.hover.textContent,'');
  }
  for(const event of ['pointerleave','pointercancel']){
    f.move(519);f.root.dispatch(event);f.render();assert.equal(f.cursor().attrs.visibility,'hidden');
  }
  f.move(519);f.viewport.left-=30;f.root.dispatch('scroll');near(f.cursor().attrs.x1,519+30/(245/255));
  f.viewport.width=1500;f.render();near(f.cursor().attrs.x1,519-70/(245/255));
  f.payload.chart_points=[];f.render();assert.equal(f.root.children.length,0);assert.equal(f.hover.textContent,'');
});

test('candle bodies encode rise/fall and high-low wicks stay within the scaled plot',()=>{
  const f=fixture();f.payload.chart_points=[point(START,-3),point(START+299000,-1),point(START+FIVE,9),point(START+2*FIVE-1,5),point(NOW,10)];
  f.render();const candles=f.candleNodes();
  assert.deepEqual(candles.map(g=>g.children[1].attrs.fill),['#139b55','#e24444','#139b55']);
  for(const g of candles){
    const wick=g.children[0],body=g.children[1];assert(Number(body.attrs.height)>=1);
    for(const k of ['y1','y2'])assert(Number(wick.attrs[k])>=62&&Number(wick.attrs[k])<=216);
  }
  assert.equal(f.root.children[0].children.filter(n=>n.tag==='path').length,0);
});

test('raw spreads preserve precision and exclude execution buffers',()=>{
  const p={time_ms:NOW,lighter_bid:1697,lighter_ask:1697.15,entropy_bid:1690.1,entropy_ask:1690.6};
  const row=chartModel([p],NOW).candles.at(-1);
  near(row.shortL.open,6.4);near(row.closeL.open,7.05);near(row.shortE.open,-7.05);near(row.closeE.open,-6.4);
});

test('candle scale fits narrow entry and exit ranges with 5U intervals and no forced zero',()=>{
  const f=fixture();
  f.payload.chart_points=[point(START,45.8),point(START+1000,51.65),point(NOW,50.2)];
  const before=JSON.stringify(f.payload);f.render();
  const ticks=()=>f.root.children[0].children.filter(n=>n.attrs['data-axis']==='y').map(n=>n.textContent);
  // Entry high 51.65, closing high 53.65: padded/rounded to 45..55.
  assert.deepEqual(ticks(),['45','50','55']);
  f.exit.dispatch('click');assert.deepEqual(ticks(),['45','50','55']);
  assert.equal(JSON.stringify(f.payload),before);
  // Shrink again as old extremes leave the window, without a service restart.
  f.payload.chart_points=[point(NOW,10)];f.render();assert.deepEqual(ticks(),['10','15']);
  f.payload.chart_points=[point(NOW,60)];f.render();assert.deepEqual(ticks(),['60','65']);
  f.payload.chart_points=[point(NOW,70)];f.render();assert.deepEqual(ticks(),['70','75']);
});

test('candle scale covers negative spreads and zero without sharing ranges between chart roots',()=>{
  const f=fixture();f.payload.chart_points=[point(START,-11),point(NOW,10)];f.render();
  const ticks=f.root.children[0].children.filter(n=>n.attrs['data-axis']==='y').map(n=>Number(n.textContent));
  assert.deepEqual(ticks,[-15,-10,-5,0,5,10,15]);
  for(const g of f.candleNodes())for(const k of ['y1','y2'])assert(Number(g.children[0].attrs[k])>=62&&Number(g.children[0].attrs[k])<=216);
  const other=fixture();other.payload.chart_points=[point(NOW,2)];other.render();
  assert.equal(other.root.children[0].children.filter(n=>n.attrs['data-axis']==='y').at(-1).textContent,'5');
});

test('automatic candle ticks depend on spread range, not absolute price or market',()=>{
  for(const [low,high,step] of [[50,50,5],[-52,-46,5],[180,198,5],[100,218,20],[10,70,20],[100,430,100]]){
    const f=fixture();f.payload.status.books=[{bid:{price:110},ask:{price:111}},{bid:{price:99},ask:{price:100}}];
    f.payload.chart_points=[point(START,low),point(NOW,high)];f.render();
    const ticks=f.root.children[0].children.filter(n=>n.attrs['data-axis']==='y').map(n=>Number(n.textContent));
    assert(ticks[0]<=low&&ticks.at(-1)>=high+2);
    assert(ticks.length<=7);
    if(step>5)assert(ticks.length>=5);
    for(let i=1;i<ticks.length;i++)assert.equal(ticks[i]-ticks[i-1],step);
    if(high<0)assert(ticks.at(-1)<0);
    for(const g of f.candleNodes())for(const k of ['y1','y2'])assert(Number(g.children[0].attrs[k])>62&&Number(g.children[0].attrs[k])<216);
  }
});

function tradeChart(width=1300){
  const f=fixture({width}),t=START+48*FIVE;
  const s=f.payload.snapshot={direction:'lighter_short',lots:[],fills:{},fill_opening:{},closed_lot_allocations:{}};
  let sequence=0;
  function fill(order_id,venue,side,units,time_ms){
    const id=String(++sequence),key=(venue==='lighter'?'Lighter:':'Entropy:')+id;
    s.fills[key]={id,order_id,venue,side,units,time_ms,price:venue==='lighter'?'108':'100',fee:'0'};
    s.fill_opening[key]=venue==='lighter'?side==='sell':side==='buy';
    return key;
  }
  function open(id,at,units=100){
    fill(id+'-v2-first','entropy','buy',units,at-1);
    fill(id+'-v2-hedge','lighter','sell',units,at);
    s.lots.push({id,units,opened_ms:at,entry_spread:'8'});
  }
  const marks=()=>f.root.children[0].children.filter(n=>n.tag==='g'&&n.attrs['data-trade-marker'])
    .map(({attrs:a})=>[a['data-trade-marker'],Number(a['data-time']),Number(a['data-count'])]).sort();
  return {f,s,t,fill,open,marks};
}

test('B and S coexist and count multiple completed operations across Beijing midnight in all four periods',()=>{
  const {f,s,fill,open,marks}=tradeChart();
  f.payload.status.observed_ms=midnight+4000;
  f.payload.chart_points=[point(midnight-1000),point(midnight+1000)];
  open('overnight',midnight-2);
  open('new1',midnight);open('new2',midnight+1);
  for(const [i,lot_id] of ['overnight','new1'].entries()){
    const id='close'+i;
    fill(id+'-v2-first','lighter','buy',100,midnight-1+i*1000);
    fill(id+'-v2-hedge','entropy','sell',100,midnight+i*1000);
    s.closed_lot_allocations[id]=[{lot_id,units:100}];
  }
  s.lots=s.lots.filter(l=>l.id==='new2');
  f.render();
  for(const [period,ms] of Object.entries(periods)){
    f.buttons[period].dispatch('click');
    for(const button of [f.entry,f.exit]){
      button.dispatch('click');f.render();f.move(961);
      assert.deepEqual(marks(),[['B',midnight-ms,1],['B',midnight,2],['S',midnight,2]]);
      assert.match(f.hover.textContent,/B 开仓\/加仓 ×2.*S 平仓 ×2/);
    }
  }
});

test('manual and automatic B markers stay separate after closing, in both views of every period',()=>{
  for(const width of [360,1300]){
    const {f,s,fill,open}=tradeChart(width);
    f.payload.status.observed_ms=midnight+4000;
    f.payload.chart_points=[point(midnight+1000)];
    open('auto',midnight+1);open('one',midnight+2);open('two',midnight+3);
    s.manual_entry_ids=['one','two','orphan','rejected','exit'];
    fill('orphan-v2-first','entropy','buy',100,midnight+4);
    s.lots.push({id:'orphan',units:100}); // A missing hedge must never produce a B.
    fill('exit-v2-first','lighter','buy',100,midnight+5);
    fill('exit-v2-hedge','entropy','sell',100,midnight+6);
    s.closed_lot_allocations.exit=[{lot_id:'one',units:100}];
    s.lots=s.lots.filter(l=>l.id!=='one');
    f.render();
    for(const period of Object.keys(periods)){
      f.buttons[period].dispatch('click');
      for(const button of [f.entry,f.exit]){
        button.dispatch('click');f.render();
        const marks=f.root.children[0].children.filter(n=>n.attrs['data-trade-marker']);
        f.move(Number(marks[0].attrs.transform.split(' ')[0].slice(10)));
        assert.deepEqual(marks.map(g=>[g.attrs['data-trade-marker'],g.attrs['data-manual'],
          Number(g.attrs['data-count']),g.children.find(c=>c.tag==='rect').attrs.fill]),[
          ['B','false',1,'#079c69'],['B','true',2,'#0868f9'],['S','false',1,'#ef365c']]);
        assert.match(f.hover.textContent,/B 开仓\/加仓.*B 手动开仓\/加仓 ×2.*S 平仓/);
        const ys=marks.map(g=>Number(g.attrs.transform.split(' ')[1].slice(0,-1)));
        assert(ys[1]-ys[0]>=Number(marks[0].children.find(n=>n.tag==='rect').attrs.height));
      }
    }
  }
});

test('older trades attach to restored hourly and daily bars, never to missing slots',()=>{
  for(const period of ['1h','4h','1d']){
    const {f,s,fill,open,marks}=tradeChart(),ms=periods[period],t=midnight-80*ms;
    f.payload.status.observed_ms=midnight+3000;
    f.payload.chart_points=[];
    f.payload.research_candles={[period]:[{time_ms:t,shortL:storedBar(t),closeL:storedBar(t,33)}]};
    open('entry',t+500);open('gap',t+ms);
    fill('close-v2-first','lighter','buy',100,t+600);
    fill('close-v2-hedge','entropy','sell',100,t+1000);
    s.closed_lot_allocations.close=[{lot_id:'entry',units:100}];s.lots.shift();
    f.render();f.buttons[period].dispatch('click');
    assert.deepEqual(marks(),[['B',t,1],['S',t,1]]);
  }
});

test('paired trades count operations, not fills or lots, on both spread views',()=>{
  const {f,s,t,fill,open,marks}=tradeChart();
  open('a',t+100);open('b',t+200);
  fill('batch-v2-first','lighter','buy',200,t+300);
  fill('batch-v2-hedge','entropy','sell',120,t+400);
  fill('batch-v2-repair-1','entropy','sell',80,t+500);
  s.closed_lot_allocations.batch=s.lots.map(l=>({lot_id:l.id,units:l.units}));s.lots=[];
  const before=JSON.stringify(s),expected=[['B',t,2],['S',t,1]];
  f.render();assert.deepEqual(marks(),expected);
  f.exit.dispatch('click');f.render();assert.deepEqual(marks(),expected);
  f.entry.dispatch('click');assert.deepEqual(marks(),expected);
  assert.equal(JSON.stringify(s),before);
});

test('pending, rejected and fully unwound attempts do not create markers; partial retention counts once',()=>{
  const {f,s,t,fill,marks}=tradeChart();
  fill('failed-v2-first','entropy','buy',100,t+1);
  fill('failed-v2-repair','entropy','sell',100,t+2);
  s.closed_lot_allocations.rejected=[];
  fill('part-v2-first','entropy','buy',200,t+3);
  fill('part-v2-hedge-retry-1','lighter','sell',100,t+4);
  s.pending={action:'open',id:'part'};
  f.render();assert.deepEqual(marks(),[]);
  fill('part-v2-repair','entropy','sell',100,t+5);
  s.pending=null;s.lots=[{id:'part',units:100,opened_ms:t+6}];
  f.render();assert.deepEqual(marks(),[['B',t,1]]);
});

test('temporary minimum-order top-up and split exits produce one close at final fill time',()=>{
  const {f,s,t,fill,open,marks}=tradeChart();
  open('a',START-1000);s.lots[0].units=30;
  f.payload.chart_points.push(point(t+FIVE));
  fill('close-v2-first','lighter','buy',70,t+1);
  fill('close-v2-min-add-1','entropy','buy',80,t+2);
  fill('close-v2-min-exit-1','entropy','sell',70,t+FIVE-1);
  f.render();assert.deepEqual(marks(),[]);
  fill('close-v2-min-exit-2','entropy','sell',80,t+FIVE);
  s.closed_lot_allocations.close=[{lot_id:'a',units:70}];
  f.render();assert.deepEqual(marks(),[['S',t+FIVE,1]]);
});

test('emergency takeover matches the earlier leg by allocated lot, ignoring unrelated exposure',()=>{
  const {f,s,t,fill,open,marks}=tradeChart(),op='account-emergency-123';
  open('a',START-1);s.lots=[];
  const allocation=[{lot_id:'a',units:100}];
  s.closed_lot_allocations[op]=allocation;
  s.emergency_fill_allocations={
    [fill('prior-v2-first','lighter','buy',100,t-10)]:allocation,
    [fill(op+'-v2-1-Entropy','entropy','sell',100,t+10)]:allocation,
    [fill(op+'-v2-2-Entropy','entropy','sell',20,t+20)]:[]
  };
  f.render();assert.deepEqual(marks(),[['S',t,1]]);
});

test('markers use paired completion within the eight-hour window and never fill quote gaps',()=>{
  const {f,t,open,marks}=tradeChart();
  f.payload.chart_points=[point(START),point(t),point(NOW)];
  open('old',START-1);open('boundary',START);open('gap',START+FIVE);
  open('latest',NOW);open('future',NOW+1);
  f.render();assert.equal(f.candleNodes().length,3);
  assert.deepEqual(marks(),[['B',START,1],['B',END-FIVE,1]]);
  f.payload.status.observed_ms=END;f.render();
  assert.deepEqual(marks(),[['B',END-FIVE,2]]);
});

test('accounts sharing OPENAI quotes never share markers or series selection',()=>{
  const a=tradeChart(),b=tradeChart(360);
  b.f.payload.chart_points=a.f.payload.chart_points;
  a.open('a',a.t);b.open('b',NOW);
  a.f.render();b.f.render();b.f.exit.dispatch('click');
  assert.deepEqual(a.marks(),[['B',a.t,1]]);assert.deepEqual(b.marks(),[['B',END-FIVE,1]]);
  assert.equal(a.f.entry.attrs['aria-pressed'],'true');
  delete b.f.payload.snapshot;b.f.render();assert.deepEqual(b.marks(),[]);
  assert.deepEqual(a.marks(),[['B',a.t,1]]);
});

test('reversed entry remains a green B below its wick and a red S sits above it with hover details',()=>{
  const {f,s,t,fill}=tradeChart();
  s.direction='entropy_short';
  fill('a','lighter','buy',100,t+10);
  fill('a-v2-first','entropy','sell',100,t+20);
  fill('close-v2-first','lighter','sell',100,t+30);
  fill('close-v2-hedge','entropy','buy',100,t+40);
  s.closed_lot_allocations.close=[{lot_id:'a',units:100}];
  f.render();f.move(519);
  assert.match(f.hover.textContent,/B 开仓\/加仓.*S 平仓/);
  for(const kind of ['B','S']){
    const g=f.root.children[0].children.find(el=>el.attrs['data-trade-marker']===kind);
    const center=Number(g.attrs.transform.split(' ')[1].slice(0,-1));
    const rect=g.children.find(n=>n.tag==='rect'),wick=f.candleNodes()[0].children[0];
    assert.equal(rect.attrs.fill,kind==='B'?'#079c69':'#ef365c');
    assert(kind==='B'?center>Number(wick.attrs.y2):center<Number(wick.attrs.y1));
  }
});

test('adjacent entry markers near the chart floor stay inside the panel and stagger vertically',()=>{
  for(const width of [360,1300]){
    const {f,t,open}=tradeChart(width);
    f.payload.chart_points=[point(t,5),point(t+FIVE,5),point(NOW,15)];
    open('a',t);open('b',t+FIVE);f.render();
    const pins=f.root.children[0].children.filter(g=>g.attrs['data-trade-marker']==='B');
    const ys=pins.map(g=>Number(g.attrs.transform.split(' ')[1].slice(0,-1)));
    const size=Number(pins[0].children.find(n=>n.tag==='rect').attrs.height);
    assert(ys.every(y=>y+size/2<=216));
    assert(Math.abs(ys[0]-ys[1])>=size);
  }
});

test('a missing archive second at a 5m edge is merged once for all timeframes and directions',()=>{
  const now=midnight+13*HOUR+33*60000,at=midnight+6*HOUR;
  const recorded=[point(at,26),point(at+FIVE+1000,31),point(at+FIVE+2000,30),point(at+2*FIVE,27)];
  const history=Object.fromEntries(Object.keys(periods).map(k=>[k,chartModel(recorded,now,k).candles.filter(c=>c.shortL)]));
  const raw=[point(at+FIVE,66),point(at+FIVE+1300,999),point(at+FIVE+3000,-4)];
  const original=JSON.stringify(history);
  for(const period of Object.keys(periods)){
    const candles=chartModel(raw,now,period,history).candles;
    for(const [key,high,low] of [['shortL',66,-4],['shortE',2,-68],['closeL',68,-2],['closeE',4,-66]]){
      const bars=candles.map(c=>c[key]).filter(Boolean);
      assert.equal(Math.max(...bars.map(b=>b.high)),high);
      assert.equal(Math.min(...bars.map(b=>b.low)),low);
      assert.equal(bars.reduce((n,b)=>n+b.samples,0),6);
      assert.equal(bars[0].incomplete,true);
    }
    const joined=candles.filter(c=>c.shortL);
    assert.equal(joined[0].shortL.open,26);
    assert.equal(joined.at(-1).shortL.close,27);
  }
  assert.equal(JSON.stringify(history),original);
});

test('rolling off the 8h view never clips the first hour, 4h or Beijing day',()=>{
  const now=midnight+13*HOUR+33*60000;
  const bar=(t,v)=>({time_ms:t,shortL:storedBar(t,v)});
  const history={'5m':[bar(midnight+5*HOUR+FIVE,50),bar(midnight+6*HOUR,24)],
    '1h':[bar(midnight,80),bar(midnight+4*HOUR,65),bar(midnight+5*HOUR,50)],
    '4h':[bar(midnight,80)],'1d':[bar(midnight-86400000,92)]};
  const raw=[point(now,30)];
  const find=(k,t)=>chartModel(raw,now,k,history).candles.find(c=>c.time_ms===t)?.shortL;
  assert.equal(find('5m',midnight+5*HOUR+FIVE),undefined);
  assert.equal(find('1h',midnight+5*HOUR).high,54);
  assert.equal(find('4h',midnight+4*HOUR).high,69);
  assert.equal(find('1d',midnight).high,84);
  assert.equal(find('1d',midnight).samples,9);
  assert.equal(find('1d',midnight-86400000).high,96);
});

test('every full parent matches its children on boundaries, with stale seconds and gaps',()=>{
  const now=midnight+7*HOUR+59*60000,raw=[];
  for(let t=midnight;t<=now;t+=37000){
    if(t>=midnight+2*HOUR&&t<midnight+3*HOUR)continue;
    const p=point(t,(t%103)-41);
    if(t%5===0)p.entropy_ask=null;
    raw.push(p);
  }
  const {candles}=chartModel(raw,now);
  for(const k of ['1h','4h','1d']){
    for(const c of chartModel(raw,now,k).candles.filter(c=>c.time_ms>=midnight)){
      for(const key of ['shortL','shortE','closeL','closeE']){
        const parts=candles.filter(v=>v.time_ms>=c.time_ms&&v.time_ms<c.time_ms+periods[k]).map(v=>v[key]).filter(Boolean);
        if(!parts.length){assert.equal(c[key],null);continue;}
        assert.deepEqual([c[key].open,c[key].high,c[key].low,c[key].close,c[key].samples],
          [parts[0].open,Math.max(...parts.map(b=>b.high)),Math.min(...parts.map(b=>b.low)),parts.at(-1).close,
            parts.reduce((sum,b)=>sum+b.samples,0)]);
      }
    }
  }
});

test('visible extremes label actual wicks, not axes or staggered trade badges, in all four periods',()=>{
  for(const width of [360,1300]){
    const {f,t,s,fill,open}=tradeChart(width);
    f.payload.chart_points=[point(t,25),point(t+1000,35.4),point(t+FIVE,31),point(t+2*FIVE,23.5)];
    for(let i=0;i<3;i++){
      open('lot'+i,t+i*FIVE);
      fill('close'+i+'-v2-first','lighter','buy',100,t+i*FIVE+1);
      fill('close'+i+'-v2-hedge','entropy','sell',100,t+i*FIVE+2);
      s.closed_lot_allocations['close'+i]=[{lot_id:'lot'+i,units:100}];
    }
    s.lots=[];f.render();
    for(const k of Object.keys(periods)){
      f.buttons[k].dispatch('click');
      for(const [button,labels] of [[f.entry,['最高 35.40','最低 23.50']],[f.exit,['最高 37.40','最低 25.50']]]){
        button.dispatch('click');
        const nodes=f.root.children[0].children;
        const pins=nodes.filter(g=>g.attrs['data-trade-marker']);
        assert(pins.length>=2);
        assert(pins.every(g=>!g.children.some(c=>c.tag==='line')));
        const prices=nodes.filter(n=>n.attrs['data-extreme']);
        assert.deepEqual(prices.map(g=>g.children.find(n=>n.tag==='text').textContent),labels);
        for(const g of prices){
          const wick=f.candleNodes().find(n=>n.attrs['data-candle']===g.attrs['data-time']).children[0];
          const circle=g.children.find(n=>n.tag==='circle');
          near(circle.attrs.cx,wick.attrs.x1);
          near(circle.attrs.cy,wick.attrs[g.attrs['data-extreme']==='high'?'y1':'y2']);
        }
      }
    }
  }
});

test('three adjacent four-hour trades at an edge keep separate badges and the exact time anchors',()=>{
  const {f,t,open}=tradeChart(960);
  const start=midnight+4*HOUR;
  f.payload.status.observed_ms=start+9*HOUR;
  f.payload.chart_points=[];
  for(let i=0;i<3;i++){
    const at=start+i*4*HOUR+1000;
    f.payload.chart_points.push(point(at,45),point(at+1000,51));
    open('open'+i,at+1000);
  }
  f.render();f.buttons['4h'].dispatch('click');
  const badges=f.root.children[0].children.filter(g=>g.attrs['data-trade-marker']==='B');
  assert.equal(badges.length,3);
  const boxes=badges.map((g,i)=>{
    const [x,y]=g.attrs.transform.slice(10,-1).split(' ').map(Number);
    const size=Number(g.children.find(c=>c.tag==='rect').attrs.width);
    near(x,f.candleNodes()[i].children[0].attrs.x1);
    assert(y-size/2>=62&&y+size/2<=216);
    return {x,y,size};
  });
  for(const [i,a] of boxes.entries())for(const b of boxes.slice(i+1))
    assert(Math.abs(a.x-b.x)>=a.size||Math.abs(a.y-b.y)>=a.size);
});
