/* Monitor chrome and confirmed, account-scoped single-group requests. */
(function(root){
  'use strict';
  const $=id=>document.getElementById(id),ui=root.GlassUI;
  let navigation=null,current=null,lastMarket=null,entry=null;

  function manualEntry(profile){
    const base='/api/accounts/'+profile.id;
    if(profile.market!=='openai'||profile.mode!=='live'||profile.capital_multiplier!==10||
       !/^p-[a-f0-9]{32}$/.test(profile.id)||profile.api!==base+'/inventory'||profile.control_api!==base+'/control')return null;
    const panel=$('manual-panel'),button=$('manual-entry'),dialog=$('manual-dialog'),
      confirm=$('manual-confirm'),status=$('manual-status'),terms=$('manual-terms');
    const directions=new Map([['lighter_short','空 Lighter / 多 Entropy'],['lighter_long','多 Lighter / 空 Entropy']]);
    const trends=new Map([['rising','单边上涨'],['falling','单边下跌'],['sideways','震荡']]);
    let state=null,request=null,notice=null,waitUntil=0,priorReceipt=null;
    const numeric=x=>(typeof x==='number'||typeof x==='string'&&x.trim()!=='')&&Number.isFinite(Number(x));
    const price=ui.amount;
    const action=adding=>adding?'加仓':'开仓';
    const online=()=>root.navigator?.onLine!==false&&!document.hidden;
    const current=()=>online()&&state?.eligible&&Date.now()>=state.time&&Date.now()-state.time<4500;
    const ready=()=>current()&&state.allowed;
    function show(message,warn=true){
      notice=message?{message,warn,until:Date.now()+8000}:null;
    }
    function cancel(reason){
      if(!request||request.sending)return;
      request=null;
      confirm.disabled=true;
      if(dialog.open)dialog.close();
      show(reason);
    }
    function update(){
      if(!state)return;
      const now=Date.now(),m=state.info;
      if(request&&!request.sending){
        // A flat account can report its previous ledger direction while one
        // book is unavailable. Never replace the direction on a live ticket.
        if(!current()||request.key!==state.key)cancel('账户或持仓已变化，请重新预览');
        else if((m.adding||ready())&&request.direction!==m.direction)cancel('交易方向已变化，请重新预览');
        else if(request.quote){
          const q=request.quote,seconds=Math.ceil((q.expires_ms-now)/1000);
          if(seconds<=0)cancel('报价已过期，请重新预览');
          else {
            // Keep the original ticket and deadline through short quote gaps.
            // A recovery only re-enables the button. It never confirms for the user.
            const blocked=!ready()?state.reason:
              request.previewState!==state&&Number(m.spread)<Number(q.minimum_spread)?'当前价差低于原单最低价差':'';
            confirm.disabled=!!blocked;
            confirm.textContent='确认实盘'+action(m.adding)+'（'+seconds+'s）';
            const text=blocked||'确认后按预览份数立即复核。原单保护价差最多回落 1 U，补差可再让 1 U，最低 5 U。';
            if(terms.textContent!==text)terms.textContent=text;
            terms.dataset.tone=blocked?'warn':'';
          }
        }
      }
      const waiting=m.confirming||now<waitUntil;
      if(notice&&now>=notice.until)notice=null;
      button.disabled=!!request||!ready()||waiting;
      button.textContent=request?.sending?'提交中…':waiting?'等待核对…':request?'正在预览…':'手动'+action(m.adding)+' 1 组';
      button.title=waiting?(notice?.message||m.outcome||'等待订单核对'):
        button.disabled&&!request?(state.reason||'等待行情和账户更新'):'';
      const message=notice?.message||(priorReceipt?'':m.outcome)||'';
      if(status.textContent!==message)status.textContent=message;
      status.dataset.tone=notice?.warn?'warn':'';
    }
    function disconnected(){
      cancel();state=null;button.disabled=true;button.title='等待重新连接';
      $('entry-trend').textContent='等待更新';$('entry-trend').dataset.trend='';
      status.textContent='';
    }
    function render(payload,quotesFresh,paired){
      const v=payload.view,s=v.snapshot,m=v.manual_entry,p=payload.profile;
      panel.hidden=!m||p?.id!==profile.id||p.capital_multiplier!==10||p.market!=='openai'||
        !payload.live_build||payload.process_dry_run||s.config.mode!=='live'||(s.config.market??'openai')!=='openai';
      if(panel.hidden){disconnected();return;}
      const trend=$('entry-trend');
      trend.textContent=trends.get(m.trend)||'数据积累中';
      trend.dataset.trend=m.trend||'';
      const key=JSON.stringify([payload.csrf,s.instance_id,s.sequence,m.adding,s.lots?.map(l=>[l.id,l.units])]);
      const eligible=payload.vault_unlocked===true&&m.confirming===false&&paired&&
        ['warming','running'].includes(s.status)&&!s.paused&&!s.stop_requested&&!s.pending&&
        typeof payload.csrf==='string'&&!!payload.csrf&&typeof root.crypto?.randomUUID==='function'&&
        directions.has(m.direction)&&
        m.adding===(s.lots?.length>0)&&s.lots?.length<20;
      const allowed=eligible&&m.allowed===true&&quotesFresh&&numeric(m.spread)&&Number(m.spread)>=5;
      const reason=allowed?'':m.reason||(!paired?'等待核对双边持仓':!eligible?'账户状态暂不支持手动交易':
        !quotesFresh||!numeric(m.spread)?'等待两边有效报价':'保护价差未达到开仓底线');
      state={key,info:m,sequence:s.sequence,time:Date.now(),eligible,allowed,reason,csrf:payload.csrf};
      // An earlier fill can still be in the monitor cache. It cannot confirm
      // a later request, especially if the second response was lost.
      if(priorReceipt&&(m.confirming||m.request_no!==priorReceipt.requestNo||
        m.outcome!==priorReceipt.outcome||s.sequence!==priorReceipt.sequence))priorReceipt=null;
      if(m.confirming||m.outcome&&notice?.watch&&!priorReceipt){
        if(m.confirming||notice?.accepted)waitUntil=0;
        notice=null;
      }
      update();
    }
    async function post(body,csrf){
      const response=await fetch(profile.control_api,{method:'POST',mode:'same-origin',redirect:'error',
        signal:root.AbortSignal?.timeout?.(10000),headers:{'Content-Type':'application/json','x-inventory-token':csrf},
        body:JSON.stringify(body)});
      const json=await response.json();
      if(!response.ok||!json.ok||!json.data)throw new Error(json.error||'未收到有效响应');
      return json.data;
    }
    function validQuote(q,direction){
      return q&&q.adding===state.info.adding&&q.direction===direction&&
        [q.spread,q.protected_spread,q.minimum_spread,q.quantity,q.margin,q.estimated_fee].every(numeric)&&
        Number(q.margin)===50&&q.leverage===3&&Number(q.quantity)>0&&Number(q.estimated_fee)>=0&&
        Number(q.protected_spread)>=5&&Number(q.spread)>=Number(q.protected_spread)&&
        Number(q.minimum_spread)>=5&&Number(q.minimum_spread)<=Number(q.protected_spread)&&
        Math.abs(Number(q.minimum_spread)-Math.max(5,Number(q.protected_spread)-1))<1e-8&&
        Number.isInteger(q.slippage_bps)&&q.slippage_bps>=1&&q.slippage_bps<=5&&
        Number.isSafeInteger(q.expires_ms)&&q.expires_ms>Date.now()&&q.expires_ms-Date.now()<=15000;
    }
    async function preview(){
      if(request||!ready()||Date.now()<waitUntil)return;
      const attempt=request={key:state.key,direction:state.info.direction};
      show();update();
      try{
        const {ticket,quote:q}=await post({command:'manual_preview',id:root.crypto.randomUUID()},state.csrf);
        if(request!==attempt)return;
        if(!current()||attempt.key!==state.key||typeof ticket!=='string'||!ticket||!validQuote(q,attempt.direction))
          throw new Error('报价已失效或账户发生变化，请重新预览');
        // The preview supersedes the monitor snapshot preceding it. Later
        // polls can pause confirmation, never loosen the ticket's floor.
        Object.assign(attempt,{ticket,quote:q,previewState:state});
        $('manual-title').textContent='手动'+action(q.adding)+' 1 组';
        $('manual-account').textContent=profile.label+' · 实盘';
        $('manual-direction').textContent=directions.get(q.direction);
        $('manual-size').textContent=price(q.margin)+' · '+q.leverage+'×';
        $('manual-quantity').textContent=Number(q.quantity).toFixed(4)+' 份';
        $('manual-price').textContent=price(q.spread);
        $('manual-floor').textContent=price(q.minimum_spread);
        $('manual-slip').textContent=(q.slippage_bps/100).toFixed(2)+'%';
        $('manual-fee').textContent=price(q.estimated_fee);
        update();
        if(request===attempt)dialog.showModal();
      }catch(error){
        if(request===attempt){cancel(error.message||'预览失败，请稍后重试');update();}
      }
    }
    async function submit(){
      update();
      if(!dialog.open||!request?.quote||request.sending||!ready()||confirm.disabled)return;
      const attempt=request;
      priorReceipt=state.info.outcome?{outcome:state.info.outcome,sequence:state.sequence,requestNo:state.info.request_no}:null;
      attempt.sending=true;confirm.disabled=true;dialog.close();update();
      try{
        const result=await post({command:'manual_entry',id:attempt.ticket,
          confirmation:attempt.quote.adding?'MANUAL_ADD_ONE':'MANUAL_OPEN_ONE'},state.csrf);
        if(result.accepted!==true)throw new Error('请求状态待核对');
        show(result.message||'请求已受理，正在核验成交条件',false);
        notice.accepted=true;
      }catch(error){
        show('手动'+action(attempt.quote.adding)+'未获确认。'+(error.message||'请求状态未知')+'。请核对订单，勿重复提交');
      }finally{
        // Never retry a submission. The next account polls report its actual outcome.
        notice.watch=true;request=null;waitUntil=Date.now()+8000;update();
      }
    }
    button.addEventListener('click',preview);
    confirm.addEventListener('click',submit);
    $('manual-cancel').addEventListener('click',()=>{cancel();update();});
    dialog.addEventListener('cancel',()=>{cancel();update();});
    root.addEventListener('offline',disconnected);
    document.addEventListener('visibilitychange',()=>{if(document.hidden)disconnected();});
    setInterval(update,500);
    return {render,disconnected};
  }
  function mount(profile,list){
    current=profile;
    entry=manualEntry(profile);
    root.OpenaiMarketVisuals.renderQuoteCards(root.OpenaiMarketVisuals.quoteRows({symbols:profile.symbols,available:false},Date.now(),false),'shortL',$);
    $('monitor-account').textContent=profile.label||`${profile.market.toUpperCase()} ${profile.mode==='paper'?'模拟':'实盘'}监控`;
    if(profile.mode==='paper'){document.querySelector('h1').textContent='模拟监控';$('account-management-link').hidden=true;$('monitor-brand').href='/';}
    $('control-link').href=profile.mode==='paper'?'/':profile.control_path||(profile.market==='anth'?'/anth':'/');
    if(profile.mode==='live'){
      navigation=ui.createAccountNavigation($('account-tabs'),profile.id||profile.market,true);
      if(list.length)navigation.render(list.map(p=>({profile:p,loaded:false,status:null})));
      navigation.refresh();
    }else $('account-tabs').hidden=true;
  }
  function render(payload,quotesFresh){
    const v=payload.view,s=v.snapshot,st=ui.state(s),pair=ui.paired(v,Date.now());
    $('monitor-error').hidden=true;document.body.classList.remove('stale');
    $('monitor-state').textContent=st.text;$('monitor-state').className='badge '+st.tone;
    $('monitor-pair-status').textContent=current.mode==='paper'?'模拟账户 · 虚拟资金':pair.text;
    $('monitor-pair-status').className=pair.ok?'good':'muted';
    entry?.render(payload,quotesFresh,pair.ok);
    lastMarket={symbols:current.symbols,available:true,status:{market_transport:v.market_transport,running:true,observed_ms:Date.now(),books:(v.books||[]).map(b=>({bid:b.bids?.[0]?{price:b.bids[0].price}:null,ask:b.asks?.[0]?{price:b.asks[0].price}:null,connected:b.connected,received_ms:b.received_ms}))},rules:{book_max_age_ms:s.config.book_max_age_ms}};
    navigation?.refresh();
  }
  function disconnected(message){
    entry?.disconnected();
    const unloaded=message==='策略尚未启动';
    document.body.classList.add('stale');$('monitor-error').hidden=false;
    $('monitor-error').textContent=unloaded?'当前账户尚未加载，请到控制中心完成账户检查与加载。':'无法读取当前账户状态；下方保留的行情和表格可能已过期，请查看控制中心。';
    $('monitor-state').textContent=unloaded?'未加载':'连接中断';$('monitor-state').className='badge warn';
    $('monitor-pair-status').textContent='暂不能确认配平';$('monitor-pair-status').className='muted';
    $('updated').textContent='等待重新连接';
    if(lastMarket)root.OpenaiMarketVisuals.renderQuoteCards(root.OpenaiMarketVisuals.quoteRows(lastMarket,Date.now(),false),'shortL',$);
    navigation?.refresh();
  }
  root.MonitorUI={mount,render,disconnected};
})(window);
