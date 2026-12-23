/* Read-only live chart and quotes. No strategy controls or polling. */
(function () {
  'use strict';
  const HOUR=3600000,BEIJING=8*HOUR;
  const PERIODS={
    '5m':{ms:300000,slots:96,label:'5 分钟',span:'8 小时'},
    '1h':{ms:HOUR,slots:96,label:'1 小时',span:'4 天'},
    '4h':{ms:4*HOUR,slots:96,label:'4 小时',span:'16 天'},
    '1d':{ms:24*HOUR,slots:90,label:'1 天',span:'90 天'}
  };
  const SPREAD_KEYS=['shortL','shortE','closeL','closeE'];
  const bucket=(t,ms)=>Math.floor((t+BEIJING)/ms)*ms-BEIJING;
  const stamp = t => t ? new Date(t).toLocaleString('zh-CN', {hour12:false,timeZone:'Asia/Shanghai'}) : '—';
  const quotePrice = n => n == null || !Number.isFinite(Number(n)) || Number(n)<=0 ? '—' : Number(n).toLocaleString('en-US',{minimumFractionDigits:2,maximumFractionDigits:4});
  function validBar(b,start,end,now) {
    return b&&[b.open,b.high,b.low,b.close].every(Number.isFinite)&&
      b.low<=Math.min(b.open,b.close)&&b.high>=Math.max(b.open,b.close)&&
      Number.isSafeInteger(b.samples)&&b.samples>0&&Number.isSafeInteger(b.first_ms)&&Number.isSafeInteger(b.last_ms)&&
      b.first_ms>=start&&b.first_ms<=b.last_ms&&b.last_ms<end&&b.last_ms<=now;
  }
  // The archive and the live feed can sample different milliseconds of one
  // second. Keep the recorded OHLC intact and extend its edges only.
  function combineBar(points,key,saved,start,until) {
    let bar=null,incomplete=false,index=0;
    function append(open,high,low,close,first,last,samples){
      if(!bar)bar={open,high,low,close,first_ms:first,last_ms:last,samples};
      else {
        incomplete ||= first-bar.last_ms>2500;
        bar.high=Math.max(bar.high,high);bar.low=Math.min(bar.low,low);bar.close=close;
        bar.last_ms=last;bar.samples+=samples;
      }
    }
    function addPoint(row){
      const v=row[key];
      if(v==null){incomplete=true;return;}
      append(v,v,v,v,row.time_ms,row.time_ms,1);
    }
    if(saved){
      const from=Math.floor(saved.first_ms/1000),through=Math.floor(saved.last_ms/1000);
      while(index<points.length&&Math.floor(points[index].time_ms/1000)<from)addPoint(points[index++]);
      append(saved.open,saved.high,saved.low,saved.close,saved.first_ms,saved.last_ms,saved.samples);
      incomplete ||= saved.incomplete===true;
      while(index<points.length&&Math.floor(points[index].time_ms/1000)<=through)index++;
    }
    while(index<points.length)addPoint(points[index++]);
    if(bar)bar.incomplete=incomplete||bar.first_ms-start>2500||until-bar.last_ms>2500;
    return bar;
  }
  function archived(history,period,start,until){
    const map=new Map(),ms=PERIODS[period].ms;
    if(Array.isArray(history?.[period]))for(const c of history[period]){
      if(Number.isSafeInteger(c?.time_ms)&&c.time_ms>=start&&c.time_ms<until&&bucket(c.time_ms,ms)===c.time_ms)
        map.set(c.time_ms,c);
    }
    return map;
  }
  function rollUp(parts,ms,now){
    const merged=new Map();
    for(const part of parts){
      const time_ms=bucket(part.time_ms,ms);
      let candle=merged.get(time_ms);
      if(!candle){candle={time_ms};merged.set(time_ms,candle);}
      for(const key of SPREAD_KEYS){
        const b=part[key];if(!b)continue;
        const prev=candle[key];
        if(!prev){candle[key]={...b};continue;}
        prev.incomplete ||= b.incomplete||b.first_ms-prev.last_ms>2500;
        prev.high=Math.max(prev.high,b.high);prev.low=Math.min(prev.low,b.low);
        prev.last_ms=b.last_ms;prev.close=b.close;prev.samples+=b.samples;
      }
    }
    for(const [t,c] of merged)for(const key of SPREAD_KEYS){
      const b=c[key];
      if(b)b.incomplete ||= b.first_ms-t>2500||Math.min(t+ms,now)-b.last_ms>2500;
    }
    return merged;
  }
  function chartModel(raw,observedMs,period='5m',history) {
    const price=v=>v==null||!Number.isFinite(Number(v))||Number(v)<=0?null:Number(v);
    let rows=(Array.isArray(raw)?raw:[]).map(p=>{
      let lb=price(p.lighter_bid),la=price(p.lighter_ask),eb=price(p.entropy_bid),ea=price(p.entropy_ask);
      if(lb!=null&&la!=null&&lb>la){lb=null;la=null;}
      if(eb!=null&&ea!=null&&eb>ea){eb=null;ea=null;}
      return {time_ms:Number(p.time_ms),lighter:lb!=null&&la!=null?(lb+la)/2:null,
        entropy:eb!=null&&ea!=null?(eb+ea)/2:null,
        shortL:lb!=null&&ea!=null?lb-ea:null,shortE:eb!=null&&la!=null?eb-la:null,
        closeL:la!=null&&eb!=null?la-eb:null,closeE:ea!=null&&lb!=null?ea-lb:null};
    }).filter(p=>Number.isSafeInteger(p.time_ms)&&p.time_ms>0).sort((a,b)=>a.time_ms-b.time_ms);
    const now=Number.isSafeInteger(observedMs)&&observedMs>0?observedMs:rows.at(-1)?.time_ms;
    if(!now)return null;
    const {ms:candleMs,slots}=PERIODS[period];
    // Align all periods to Beijing midnight, including the forming slot.
    const end=bucket(now,candleMs)+candleMs,start=end-slots*candleMs;
    rows=rows.filter(p=>p.time_ms>=start&&p.time_ms<=now);
    // Merge the live tail exactly once per 5m bucket. A valid quote at the
    // edge of a 5m gap must survive even when it is inside a longer archive bar.
    const coarseOnly=!Array.isArray(history?.['5m'])&&Array.isArray(history?.[period]);
    const base=coarseOnly?period:'5m',ms=PERIODS[base].ms;
    const from=base===period?start:bucket(Math.min(now-8*HOUR,rows[0]?.time_ms??now),HOUR);
    const archive=archived(history,base,from,now+1);
    const groups=new Map();
    for(const row of rows){
      const t=bucket(row.time_ms,ms);
      if(!groups.has(t))groups.set(t,[]);
      groups.get(t).push(row);
    }
    const fine=[];
    for(const time_ms of [...new Set([...archive.keys(),...groups.keys()])].sort((a,b)=>a-b)){
      const limit=time_ms+ms,saved=archive.get(time_ms),points=groups.get(time_ms)||[];
      const candle={time_ms};
      for(const key of SPREAD_KEYS){
        const b=saved?.[key];
        candle[key]=combineBar(points,key,validBar(b,time_ms,limit,now)?b:null,time_ms,Math.min(limit,now));
      }
      fine.push(candle);
    }
    // Earlier history was already rolled up from committed 5m bars. Preserve
    // complete hours before the live window within its first 4h/day candle.
    const boundary=bucket(from,candleMs);
    const past=archived(history,period,start,boundary);
    const prefix=[];
    if(boundary<from){
      for(const [time_ms,c] of archived(history,'1h',boundary,from)){
        const part={time_ms};
        for(const key of SPREAD_KEYS)if(validBar(c[key],time_ms,time_ms+HOUR,now))part[key]=c[key];
        prefix.push(part);
      }
      prefix.sort((a,b)=>a.time_ms-b.time_ms);
    }
    const recent=rollUp([...prefix,...fine],candleMs,now);
    const candles=Array.from({length:slots},(_,i)=>{
      const time_ms=start+i*candleMs,limit=time_ms+candleMs,bar=past.get(time_ms)??recent.get(time_ms);
      const c={time_ms,forming:limit>now};
      for(const key of SPREAD_KEYS){
        const b=bar?.[key];
        c[key]=validBar(b,time_ms,limit,now)?b:null;
      }
      return c;
    });
    if(!rows.length&&!candles.some(c=>SPREAD_KEYS.some(k=>c[k])))return null;
    return {rows,candles,start,end,now,candleMs};
  }
  function displayDirection(payload,model) {
    // Until both legs close, a crossing spread must keep the sign of the
    // position, even if opening in the other direction would now quote higher.
    const account=payload?.snapshot;
    if(account?.lots?.some(lot=>lot.units>0)){
      if(account.direction==='lighter_short')return 'shortL';
      if(account.direction==='lighter_long')return 'shortE';
    }
    const b=payload?.status?.books||[],n=x=>Number(x);
    const values=[b[0]?.bid?.price,b[0]?.ask?.price,b[1]?.bid?.price,b[1]?.ask?.price];
    if(values.every(x=>x!=null&&Number.isFinite(n(x))&&n(x)>0)&&n(values[0])<=n(values[1])&&n(values[2])<=n(values[3]))
      return n(values[0])-n(values[3])>=n(values[2])-n(values[1])?'shortL':'shortE';
    model??=chartModel(payload?.chart_points,payload?.status?.observed_ms,'5m',payload?.research_candles);
    const latest=model?.candles.findLast(c=>c.shortL&&c.shortE);
    return !latest||latest.shortL.close>=latest.shortE.close?'shortL':'shortE';
  }
  // Market history is shared. Confirmed operations come only from this account's ledger.
  function markTrades(snapshot,model) {
    if(!snapshot?.fills)return;
    const operations=new Map(),takeovers=new Map();
    function expect(id,kind,units){
      if(!id||!Number.isSafeInteger(units)||units<=0)return;
      if(!operations.has(id))operations.set(id,{kind,expected:0,lighter:0,entropy:0,time:0});
      operations.get(id).expected+=units;
    }
    // Partially and fully closed lots retain their original entry through the allocations.
    for(const lot of snapshot.lots||[])expect(lot.id,'B',lot.units);
    for(const [id,parts] of Object.entries(snapshot.closed_lot_allocations||{})){
      for(const part of parts){
        expect(part.lot_id,'B',part.units);
        expect(id,'S',part.units);
        if(id===snapshot.emergency_exit?.id||id.includes('-emergency-'))takeovers.set(part.lot_id,id);
      }
    }
    function include(op,fill,units){
      if(!op)return;
      const {venue,side,time_ms}=fill;
      if(!['lighter','entropy'].includes(venue)||!['buy','sell'].includes(side)||
          !Number.isSafeInteger(units)||units<=0||!Number.isSafeInteger(time_ms)||time_ms<=0){
        op.invalid=true;return;
      }
      op[venue]+=side==='buy'?units:-units;
      op.time=Math.max(op.time,time_ms);
    }
    // Count net paired units across all attempts, including fills before the window.
    // A minimum-size top-up and its exit belong to the same close.
    for(const [key,fill] of Object.entries(snapshot.fills)){
      const forced=snapshot.emergency_fill_allocations?.[key];
      if(forced){
        for(const part of forced)include(operations.get(takeovers.get(part.lot_id)),fill,part.units);
      }else{
        const id=fill.order_id?.split('-v2-',1)[0];
        include(operations.get(id),fill,fill.units);
      }
    }
    const manual=new Set(Array.isArray(snapshot.manual_entry_ids)?snapshot.manual_entry_ids:[]);
    for(const [id,op] of operations){
      if(op.invalid||op.time<model.start||op.time>model.now||
         op.lighter!==-op.entropy||Math.abs(op.lighter)!==op.expected)continue;
      const candle=model.candles[Math.floor((op.time-model.start)/model.candleMs)];
      const kind=op.kind==='B'&&manual.has(id)?'manualB':op.kind;
      (candle.trades??={B:[],manualB:[],S:[]})[kind].push(op.time);
    }
  }
  function tradeLabel(kind,times){
    const name=kind==='manualB'?'B 手动开仓/加仓':kind==='B'?'B 开仓/加仓':'S 平仓';
    return times.length>1?`${name} ×${times.length}`:`${name} ${new Date(times[0]).toLocaleTimeString('zh-CN',{hour12:false,timeZone:'Asia/Shanghai'})}`;
  }

  // Leave room only where a marker would reach an edge. Tick values and OHLC stay unchanged.
  function markerLayout(candles,key,range,height,step,scale,size=Math.min(24,17/scale)) {
    const radius=size/2,gap=radius+6;
    const nearby=Math.floor(radius/step+.35),pins=[];
    let above=0,below=0;
    for(const [i,c] of candles.entries()){
      if(!c[key]||!c.trades)continue;
      const neighbors=candles.slice(Math.max(0,i-nearby),i+nearby+1).map(d=>d[key]).filter(Boolean);
      for(const kind of ['B','manualB','S']){
        const times=c.trades[kind];if(!times.length)continue;
        const buy=kind!=='S',dir=buy?1:-1;
        const edge=buy?Math.min(...neighbors.map(b=>b.low)):Math.max(...neighbors.map(b=>b.high));
        const fraction=(range.max-edge)/(range.max-range.min);
        const adjacent=pins.filter(p=>p.dir===dir&&(i-p.i)*step<size+1);
        pins.push({i,kind,times,dir,fraction,adjacent});
        const margin=Math.min(height*.4,gap+radius+1+adjacent.length*(size+1)),span=height-2*margin;
        if(buy)below=Math.max(below,margin-(1-fraction)*span);
        else above=Math.max(above,margin-fraction*span);
      }
    }
    const y=v=>above+(range.max-v)/(range.max-range.min)*(height-above-below);
    for(const pin of pins){
      const {dir,fraction,adjacent}=pin;
      pin.cy=above+fraction*(height-above-below)+dir*gap;
      // Stagger neighboring labels without moving their time anchors.
      while(adjacent.some(p=>Math.abs(p.cy-pin.cy)<size+1)){
        const next=pin.cy+dir*(size+1);
        if(next<radius||next>height-radius){
          // Tight clusters at a plot edge can exhaust the available lanes.
          // Fit smaller badges before allowing overlap. Keep the candle x fixed.
          if(size>13)return markerLayout(candles,key,range,height,step,scale,size-1);
          break;
        }
        pin.cy=next;
      }
    }
    return {pins,size,y};
  }

  function drawMarkers(svg,node,layout,candles,left,step,top) {
    const r=layout.size/2;
    for(const {i,kind,times,dir,cy} of layout.pins){
      const c=candles[i],cx=left+(i+.5)*step;
      const manual=kind==='manualB',letter=manual?'B':kind;
      const color=manual?'#0868f9':kind==='B'?'#079c69':'#ef365c',label=tradeLabel(kind,times);
      const group=node('g',{'data-trade-marker':letter,'data-manual':String(manual),'data-time':c.time_ms,'data-count':times.length,
        transform:`translate(${cx} ${top+cy})`,role:'img','aria-label':label});
      const tip=-dir*r;
      group.append(node('title',{},label),
        node('rect',{x:-r,y:-r,width:2*r,height:2*r,rx:r*.5,fill:color,stroke:'#fff','stroke-width':1}),
        node('path',{d:`M -3.5 ${tip+dir} L 0 ${tip-dir*3.5} L 3.5 ${tip+dir} Z`,fill:color}),
        node('text',{x:0,y:r*.47,'font-size':r*1.35,'font-weight':700,fill:'#fff','text-anchor':'middle'},letter));
      svg.append(group);
    }
  }
  // Values are from the displayed spread only. Neither the other spread,
  // rounded ticks nor the positions of the trade badges are price samples.
  function drawExtremes(svg,node,candles,key,left,step,y,scale,compact){
    let high,low;
    for(const [i,c] of candles.entries()){
      const b=c[key];if(!b)continue;
      if(!high||b.high>high.price)high={i,price:b.high};
      if(!low||b.low<low.price)low={i,price:b.low};
    }
    if(!high)return;
    const right=left+step*candles.length;
    for(const [p,kind,name,color] of [[high,'high','最高','#1262c8'],[low,'low','最低','#7951ba']]){
      const t=candles[p.i].time_ms,label=name+' '+p.price.toFixed(4);
      const group=node('g',{'data-extreme':kind,'data-time':t,role:'img','aria-label':label});
      const stack=compact||scale<.8;
      const x=right-(!stack&&p===high?130/scale:0),row=stack&&p===high?25:47;
      group.append(node('title',{},stamp(t)+' · '+label),
        node('text',{x,y:row,'text-anchor':'end','font-size':Math.min(19,13/scale),
          'font-weight':600,fill:color},label));
      if(high.price!==low.price)group.append(node('circle',{cx:left+(p.i+.5)*step,cy:y(p.price),
        r:Math.min(4,3/scale),fill:color,stroke:'#fff','stroke-width':1}));
      svg.append(group);
    }
  }
  function spreadAxis(candles,keys) {
    // Fit the selected range with 5/10/20/50/... ticks, up to six
    // intervals. Keep label rounding separate from the small visual padding.
    let lo=Infinity,hi=-Infinity;
    for(const candle of candles)for(const key of keys)if(candle[key]){
      lo=Math.min(lo,candle[key].low);hi=Math.max(hi,candle[key].high);
    }
    if(!Number.isFinite(lo)||!Number.isFinite(hi)){lo=0;hi=5;}
    const target=Math.max(5,(hi-lo)/6),power=10**Math.floor(Math.log10(target));
    let step=[1,2,5,10].find(n=>n*power>=target)*power;
    let tickMin,tickMax;
    for(;;){
      tickMin=Math.floor(lo/step)*step;tickMax=Math.ceil(hi/step)*step;
      if((tickMax-tickMin)/step<=6)break;
      const unit=10**Math.floor(Math.log10(step)),factor=Math.round(step/unit);
      step=(factor===1?2:factor===2?5:10)*unit;
    }
    if(tickMin===tickMax){tickMin-=step;tickMax+=step;}
    // Larger scales can use four intervals without magnifying tiny changes.
    if(step>5&&(tickMax-tickMin)/step<4){
      tickMin=Math.round(((lo+hi)/2-2*step)/step)*step;
      tickMax=tickMin+4*step;
    }
    return {min:tickMin-.25,max:tickMax+.25,tickMin,tickMax,step};
  }
  const chartPointers=new WeakMap();
  function pointerState(root) {
    let state=chartPointers.get(root);
    if(!state){
      state={point:null,draw:null,series:'entry',period:'5m',buttons:new WeakSet()};
      chartPointers.set(root,state);
      // Keep listeners on the container: quote refreshes replace the SVG below it.
      root.addEventListener('pointermove',e=>{
        state.point={x:e.clientX,y:e.clientY};state.draw?.();
      });
      root.addEventListener('pointerleave',()=>{state.point=null;state.draw?.();});
      root.addEventListener('pointercancel',()=>{state.point=null;state.draw?.();});
      root.addEventListener('scroll',()=>state.draw?.());
    }
    return state;
  }
  function axisTime(time,period,compact){
    const iso=new Date(time+BEIJING).toISOString();
    const day=iso.slice(5,10).replace('-','/'),hour=iso.slice(11,16);
    if(period==='5m')return hour;
    return compact||period==='1d'?day:`${day} ${hour}`;
  }
  // The header follows the selected chart series, using the same live book
  // snapshot as the quote cards. Never present an archived candle as a quote.
  function renderSpreadHeader(payload,get,selected,series,label){
    const shortL=selected==='shortL',entry=series==='entry';
    get('comparison-direction').textContent=shortL?'空 Lighter / 多 Entropy':'空 Entropy / 多 Lighter';
    get('comparison-spread-label').textContent=label;
    let spread='—';
    if(quoteRows(payload,payload?.status?.observed_ms,true).every(q=>q.fresh)){
      const books=payload.status.books,short=books[shortL?0:1],long=books[shortL?1:0];
      if(Number(short.bid.price)<=Number(short.ask.price)&&Number(long.bid.price)<=Number(long.ask.price)){
        const price=entry ? short.bid.price-long.ask.price : short.ask.price-long.bid.price;
        spread=price.toFixed(4);
      }
    }
    get('comparison-spread').textContent=spread;
  }
  function renderCharts(payload,get) {
    const root=get('comparison-candles'),status=get('comparison-chart-status'),hover=get('comparison-chart-hover');
    if(!root||!status||!document.createElementNS)return;
    const pointer=pointerState(root);pointer.draw=null;
    pointer.render=()=>renderCharts(payload,get);
    function toggle(id,field,option){
      const button=get(id);if(!button)return;
      button.setAttribute('aria-pressed',String(pointer[field]===option));
      if(!pointer.buttons.has(button)){
        pointer.buttons.add(button);
        button.addEventListener('click',()=>{pointer[field]=option;pointer.render();});
      }
    }
    for(const series of ['entry','exit'])toggle(`comparison-chart-${series}`,'series',series);
    for(const period of Object.keys(PERIODS))toggle(`comparison-period-${period}`,'period',period);
    const period=PERIODS[pointer.period],caption=get('comparison-chart-caption');
    if(caption)caption.textContent=`最近 ${period.span} · ${period.label} / 根 · 盘口第一档 · U / 份`;
    root.replaceChildren();status.textContent='';if(hover)hover.textContent='';
    const model=chartModel(payload?.chart_points,payload?.status?.observed_ms,pointer.period,payload?.research_candles);
    const selected=displayDirection(payload,model);
    const label=pointer.series==='entry'?'开仓价差 · Bid−Ask':'平仓价差 · Ask−Bid';
    renderSpreadHeader(payload,get,selected,pointer.series,label);
    if(!model){status.textContent='等待有效行情';return;}
    const node=(tag,attrs={},text)=>{const n=document.createElementNS('http://www.w3.org/2000/svg',tag);
      for(const [k,v] of Object.entries(attrs))n.setAttribute(k,String(v));if(text!=null)n.textContent=text;return n;};
    const compact=root.clientWidth>0&&root.clientWidth<580;
    // Keep axis labels readable in CSS pixels even when SVG meet-scaling adds
    // letterboxing. A nominal 12px SVG font used to shrink below 10px here.
    const scale=Math.min((root.clientWidth||1000)/(compact?480:1000),(root.clientHeight||255)/255);
    const axisFont=14/scale;
    const svg=node('svg',{viewBox:`0 0 ${compact?480:1000} 255`,role:'img','aria-label':`${label} · ${period.label}蜡烛图 · 最近 ${period.span}`,style:'user-select:none;-webkit-user-select:none'});
    svg.append(node('title',{},`${label} · ${period.label} / 根 · 绿涨红跌`));
    const left=compact?62:74,width=compact?390:890,height=154,x=t=>left+(t-model.start)/(model.end-model.start)*width;
    const closing=selected==='shortL'?'closeL':'closeE';
    const key=pointer.series==='entry'?selected:closing;
    const range=spreadAxis(model.candles,[selected,closing]);
    markTrades(payload.snapshot,model);
    const step=width/model.candles.length;
    const layout=markerLayout(model.candles,key,range,height,step,scale);
    const value=v=>v==null?'—':v.toFixed(4);
    const panels=[{top:62,range}];
    for(const panel of panels){
      const {top,range}=panel,y=v=>top+layout.y(v);
      for(let i=0;i<=Math.round((range.tickMax-range.tickMin)/range.step);i++){
        const p=range.tickMin+range.step*i,yy=y(p);
        svg.append(node('line',{x1:left,x2:left+width,y1:yy,y2:yy,stroke:'#e2e8f0'}),
          node('text',{x:left-8,y:yy+axisFont*.32,'text-anchor':'end',fill:'#526277','font-size':axisFont,'font-weight':500,'data-axis':'y'},p.toFixed(0)));
      }
      if(range.min<0&&range.max>0)svg.append(node('line',{x1:left,x2:left+width,y1:y(0),y2:y(0),stroke:'#64748b','stroke-dasharray':'4 4'}));
      const ticks=root.clientWidth>0&&root.clientWidth<390?2:4;
      for(let i=0;i<=ticks;i++){
        // A daily label names its candle, so the final date must be today in Beijing.
        const daily=pointer.period==='1d', intervals=model.candles.length-(daily?1:0);
        const t=model.start+Math.round(intervals*i/ticks)*model.candleMs,xx=x(t+(daily?model.candleMs/2:0));
        svg.append(node('line',{x1:xx,x2:xx,y1:top,y2:top+height,stroke:'#f1f5f9'}),
          node('text',{x:xx,y:top+height+22,'text-anchor':i===0?'start':i===ticks?'end':'middle',fill:'#526277','font-size':axisFont,'data-axis':'x'},axisTime(t,pointer.period,compact)));
      }
      const bodyWidth=width/model.candles.length*.65;
      for(const candle of model.candles){
        const bar=candle[key];if(!bar)continue;
        const cx=x(candle.time_ms+model.candleMs/2),color=bar.close>=bar.open?'#139b55':'#e24444';
        const group=node('g',{'data-series':key,'data-candle':candle.time_ms,'data-forming':candle.forming,'data-incomplete':bar.incomplete});
        group.append(node('line',{x1:cx,x2:cx,y1:y(bar.high),y2:y(bar.low),stroke:color,'stroke-width':1}),
          node('rect',{x:cx-bodyWidth/2,y:Math.min(y(bar.open),y(bar.close))-.5,width:bodyWidth,
            height:Math.max(1,Math.abs(y(bar.open)-y(bar.close))),fill:color,rx:.4}));
        group.append(node('title',{},`${stamp(candle.time_ms)} · ${label} · 开 ${value(bar.open)} 高 ${value(bar.high)} 低 ${value(bar.low)} 收 ${value(bar.close)}${candle.forming?' · 形成中':''}${bar.incomplete?' · 含行情缺口':''}`));
        svg.append(group);
      }
      drawExtremes(svg,node,model.candles,key,left,step,y,scale,compact);
      drawMarkers(svg,node,layout,model.candles,left,step,top);
    }
    const cursors=panels.map(p=>node('line',{x1:left,x2:left,y1:p.top,y2:p.top+height,stroke:'#94a3b8','stroke-dasharray':'3 3',visibility:'hidden','pointer-events':'none'}));
    svg.append(...cursors);
    pointer.draw=()=>{
        const hide=()=>{for(const cursor of cursors)cursor.setAttribute('visibility','hidden');if(hover)hover.textContent='';};
        if(!pointer.point){hide();return;}
        // The SVG is centered inside a fixed-height viewport. Its screen matrix
        // includes that padding, page zoom and scrolling; width alone does not.
        const matrix=svg.getScreenCTM();
        if(!matrix){hide();return;}
        const point=svg.createSVGPoint();point.x=pointer.point.x;point.y=pointer.point.y;
        let local;
        try{local=point.matrixTransform(matrix.inverse());}catch{hide();return;}
        const xx=local.x,yy=local.y;
        if(!Number.isFinite(xx)||!Number.isFinite(yy)||xx<left||xx>left+width||!panels.some(p=>yy>=p.top&&yy<=p.top+height)){hide();return;}
        const time=model.start+(xx-left)/width*(model.end-model.start);
        const candle=model.candles[Math.min(model.candles.length-1,Math.floor((time-model.start)/model.candleMs))],bar=candle[key];
        for(const cursor of cursors){cursor.setAttribute('x1',xx);cursor.setAttribute('x2',xx);cursor.setAttribute('visibility','visible');}
        if(hover)hover.textContent=`${stamp(candle.time_ms)} · ${label} · ${bar?`开 ${value(bar.open)}  高 ${value(bar.high)}  低 ${value(bar.low)}  收 ${value(bar.close)}${candle.forming?' · 形成中':''}${bar.incomplete?' · 含行情缺口':''}`:'无有效报价'}`;
        if(hover&&bar&&candle.trades)for(const [kind,times] of Object.entries(candle.trades)){
          if(times.length)hover.textContent+=' · '+tradeLabel(kind,times);
        }
    };
    root.append(svg);
    pointer.draw();
  }
  function quoteRows(payload,now,connectionOk) {
    const s=payload?.available?payload.status:{}, maxAge=Number(payload?.rules?.book_max_age_ms??1500);
    return [['Lighter RH',payload?.symbols?.[0]||'OPENAI'],['Entropy',payload?.symbols?.[1]||'io:OAI']].map(([platform,symbol],i)=>{
      const b=s.books?.[i], buy=quotePrice(b?.ask?.price), sell=quotePrice(b?.bid?.price);
      const time=Number(b?.received_ms), hasTime=Number.isFinite(time)&&time>0;
      const transport=s.market_transport?.[i], receipt=Number(transport?.last_ws_message_ms), age=Number(transport?.last_ws_source_age_ms);
      const delayed=transport?.ws_connected===true&&Number.isFinite(receipt)&&receipt>0&&receipt<=now&&now-receipt<=3000&&Number.isFinite(age)&&age>maxAge;
      const bookFresh=buy!=='—'&&sell!=='—'&&b.connected&&s.running&&hasTime&&time<=now&&now-time<=maxAge&&Number.isFinite(s.observed_ms)&&now>=s.observed_ms&&now-s.observed_ms<10000;
      let state='行情有效';
      if(!connectionOk)state='连接中断 · 旧报价';
      else if(delayed&&!bookFresh)state=`行情延迟 · 约 ${(age/1000).toFixed(1)} 秒`;
      else if(buy==='—'||sell==='—')state='报价缺失';
      else if(!b.connected)state='行情断连 · 旧报价';
      else if(!s.running)state='行情已停止 · 旧报价';
      else if(!hasTime||time>now)state='报价时间异常';
      else if(now-time>maxAge||!Number.isFinite(s.observed_ms)||now<s.observed_ms||now-s.observed_ms>=10000)state='报价过期';
      return {platform,symbol,buy,sell,time:hasTime?stamp(time):'—',state,fresh:state==='行情有效'};
    });
  }
  function renderQuoteCards(quotes, selected, get=id=>document.getElementById(id)) {
    const root=get('comparison-quotes');
    root.replaceChildren();
    const cell=(text,tag='td')=>{const x=document.createElement(tag);x.textContent=text;return x;};
    // Platform positions stay fixed across markets and direction changes.
    // The chart names the trading direction independently of these quote cards.
    for(const q of quotes) {
      const tr=document.createElement('tr'),platform=cell(q.platform),symbol=cell(q.symbol,'small');
      symbol.className='subline';platform.append(symbol);
      const buy=cell(q.buy),sell=cell(q.sell);buy.className=sell.className='quote-price';
      const state=cell(q.state||'');
      state.className=q.fresh?'quote-state':'quote-state quote-stale';
      if(q.time)state.title=`最近盘口：${q.time}`;
      tr.append(platform,buy,sell,state);root.append(tr);
    }
  }
  const visuals={chartModel,renderCharts,renderQuoteCards,quoteRows,displayDirection};
  if(typeof module!=='undefined' && module.exports)module.exports=visuals;
  else window.OpenaiMarketVisuals=visuals;
})();
