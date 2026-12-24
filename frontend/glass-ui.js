/* Shared, read-only presentation primitives for control and monitoring pages. */
(function(root){
  'use strict';
  const labels={running:'运行中',stopped:'已停止',warming:'行情预热中',needs_attention:'需要处理',recovering:'正在核对',recovering_exposure:'正在配平',paused:'已暂停',paused_entries:'仅平仓和止损',closing:'正在平仓'};
  const number=v=>v===null||v===undefined||v===''?NaN:Number(v);
  const moneyFormat=grouped=>new Intl.NumberFormat('zh-CN',{useGrouping:grouped,minimumFractionDigits:2,maximumFractionDigits:2});
  const decimal=moneyFormat(false),withGrouping=moneyFormat(true);
  // Never hide a nonzero fee or its sign. Trim insignificant zeros and suppress
  // subtraction noise in tiny chart spreads. All order math uses the raw data.
  const tiny=new Intl.NumberFormat('zh-CN',{useGrouping:false,maximumFractionDigits:8});
  const smallest=new Intl.NumberFormat('zh-CN',{useGrouping:false,maximumSignificantDigits:4});
  function amountNumber(value,grouped=false){
    const n=number(value);
    if(!Number.isFinite(n))return '—';
    if(!n)return '0.00';
    if(Math.abs(n)<0.01)return (Math.abs(n)<1e-8?smallest:tiny).format(n);
    return (grouped?withGrouping:decimal).format(n);
  }
  const amount=v=>Number.isFinite(number(v))?amountNumber(v,true)+' U':'—';
  const escape=v=>String(v??'').replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  function entryAvailable(a){const m=a?.entry_margin;if(!m)return {text:amount(a?.free_margin),detail:''};const known=m.isolated_only&&Number.isFinite(number(m.collateral))&&Number.isFinite(number(m.reported_available));return {text:known?amount(Math.max(0,Math.min(number(m.collateral),number(m.reported_available)))):'待核对',detail:`平台显示可用 ${amount(a.free_margin)} · 未划入逐仓 ${amount(m.collateral)}`};}
  function accountFresh(a,now,maxAge=3000){const at=number(a?.observed_ms);return !!a?.authenticated&&Number.isFinite(at)&&at>0&&at<=now&&now-at<=maxAge;}
  function accountForDisplay(a,now,maxAge=3000){return accountFresh(a,now,maxAge)?a:{...a,equity:null,free_margin:null,entry_margin:null};}
  function state(s){if(!s)return {text:'未加载',tone:'neutral'};if(s.emergency_exit?.flat_confirmed_ms&&!s.emergency_exit.completed_ms)return {text:'已清仓，账本核对中',tone:'warn'};return {text:labels[s.status]||s.status||'未知状态',tone:s.status==='running'?'good':['stopped','paused'].includes(s.status)?'neutral':s.status==='needs_attention'?'bad':'warn'};}
  function automaticPause(s){return s?.status==='paused_entries'&&!s.paused&&!s.stop_requested&&!!s.automatic_entry_pause?.active;}
  function entryPauseDescription(s){if(!automaticPause(s))return '';return (s.automatic_entry_pause.cause==='funding'?'本组加仓资金或保证金不足':'本组盘口深度或滑点条件不足')+'，已自动暂停新增开仓；平仓与止损继续，条件持续恢复后自动解除。';}
  function minimumRecovery(s){
    if(!s?.pending?.minimum_recovery||s.loss_stop||s.close_requested||s.emergency_exit&&!s.emergency_exit.completed_ms)return null;
    return s.pending.minimum_recovery;
  }
  function minimumRecoveryProgress(s){
    const m=minimumRecovery(s);
    if(!m)return '';
    const scale=s.config?.market==='anth'?100000:10000;
    const qty=v=>Number.isSafeInteger(v)&&v>=0?`${v/scale} 份`:'待核对';
    const progress=`${m.lighter?'Lighter':'Entropy'} 原差额 ${qty(m.original_units)}，已临时补入 ${qty(m.added_units)}，已平 ${qty(m.exited_units)}。`;
    const reason=[s.reason,m.reason].find(t=>typeof t==='string'&&/[\u4e00-\u9fff]/.test(t));
    if(m.current){
      const order=m.current.reduce_only?(m.added_units>0?'合并平仓':'平仓单'):'临时补单';
      return progress+`${order}的成交结果待核对，确认前不会重发。`;
    }
    return progress+(reason||(s.status==='needs_attention'?'配平未完成，请先核对。':'正在核对持仓和下单条件。'));
  }
  function recoveryDescription(s){
    const m=minimumRecovery(s);
    if(m){
      if(m.added_units>0)return '临时补单已有成交，后续只减仓。停止常规交易后仍会继续核对这笔平仓。';
      if(m.add_blocked||m.exited_units>0||s.status==='needs_attention')return '停止常规交易后仍会继续核对这笔平仓，请勿手动补单。';
      return `只处理这笔平仓。停止常规交易后，程序仍会按需临时补足 ${m.lighter?'Lighter':'Entropy'} 最低下单金额，再合并平仓。`;
    }
    if(!s?.deferred_rules_recovery||s.loss_stop||s.close_requested||s.emergency_exit&&!s.emergency_exit.completed_ms)return '';
    if(s.pending)return '仅接续旧平仓，需核对原订单、持仓、盘口深度和 Entropy 最低金额。暂不开仓或加仓。';
    return s.status==='stopped'?'旧平仓已结束。核对持仓后，在账户与密钥中锁定此账户，再解锁并加载原账本完成升级。':'正在核对旧平仓和账户。';
  }
  function paired(view,now){const s=view?.snapshot,a=view?.accounts||[];if(!s||a.length!==2)return {text:'加载账户后核对两边持仓',ok:false};const by=v=>a.find(a=>a.venue===v),l=by('lighter'),e=by('entropy');const max=s.config?.account_max_age_ms??3000;const fresh=r=>r&&r.authenticated&&number(r.observed_ms)<=now+1000&&now-number(r.observed_ms)<=max;const ledger=s.positions||[];
    if(!fresh(l)||!fresh(e))return {text:'账户数据待更新，暂不能确认配平',ok:false};
    if(s.pending||s.orphan||s.orphan_exposure||s.emergency_exit&&!s.emergency_exit.completed_ms)return {text:'订单或持仓仍在核对，以实盘监控为准',ok:false};
    if(!Number.isFinite(number(l.position_units))||!Number.isFinite(number(e.position_units)))return {text:'持仓数据不完整，暂不能确认配平',ok:false};
    if(number(l.position_units)+number(e.position_units)!==0||number(ledger[0]?.units)!==number(l.position_units)||number(ledger[1]?.units)!==number(e.position_units))return {text:'持仓与配对账本待核对',ok:false};
    return {text:'双腿数量与账本一致',ok:true};
  }
  function createAccountNavigation(element,selectedId,monitor=false){
    let key='',last=0,busy=false;
    function render(items){const next=JSON.stringify(items.map(i=>[i.profile.id,i.profile.label,i.loaded,i.status]));if(next===key)return;key=next;element.replaceChildren();for(const item of items){const p=item.profile,a=document.createElement('a'),st=state(item.loaded?{status:item.status}:null);a.className='account-tab';a.href=monitor?p.monitor_path:p.control_path;if(p.id===selectedId)a.setAttribute('aria-current','page');a.innerHTML=`<span class="status-dot ${st.tone}"></span><span><strong>${escape(p.label)}</strong><small>${escape(st.text)}</small></span>`;element.append(a);}const selected=element.querySelector('[aria-current="page"]');if(selected)element.scrollLeft=selected.offsetLeft-element.offsetLeft-(element.clientWidth-selected.offsetWidth)/2;}
    async function refresh(){if(busy||Date.now()-last<5000)return;busy=true;last=Date.now();try{const r=await(await fetch('/api/accounts',{cache:'no-store'})).json();if(r.ok&&Array.isArray(r.data?.profiles))render(r.data.profiles);}catch{/* Current account remains independently readable. */}finally{busy=false;}}
    return {render,refresh};
  }
  const api={number,amount,amountNumber,escape,entryAvailable,accountFresh,accountForDisplay,state,automaticPause,entryPauseDescription,recoveryDescription,minimumRecoveryProgress,paired,createAccountNavigation};
  if(typeof module!=='undefined'&&module.exports)module.exports=api;
  root.GlassUI=api;
})(typeof window==='undefined'?globalThis:window);
