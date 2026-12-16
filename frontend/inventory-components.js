/* Shared read-only inventory components. Market precision is presentation metadata. */
(function () {
  'use strict';
  const common=typeof module!=='undefined'&&module.exports?require('./glass-ui.js'):window.GlassUI;
  const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g,
    c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  const number = value => value == null || value === '' ? NaN : Number(value);
  const amount = common.amount;
  const time = value => value ? new Date(value).toLocaleString('zh-CN', {hour12:false}) : '—';
  const venueName = venue => ({lighter:'Lighter RH', entropy:'Entropy'}[venue] || '—');
  function profit(value) {
    const raw = number(value), rounded = Number.isFinite(raw) ? Number(raw.toFixed(2)) : NaN;
    return {text:Number.isFinite(rounded) ? `${rounded.toFixed(2)} U` : '—',
      className:rounded > 0 ? 'good' : rounded < 0 ? 'badtext' : '',
      title:Number.isFinite(raw) ? `${raw.toFixed(6)} U` : ''};
  }
  function netProfit(view, quotesFresh) {
    const {live_orphan, emergency_exit} = view.snapshot;
    if (!quotesFresh || live_orphan || (emergency_exit && emergency_exit.completed_ms == null)) return profit(null);
    if (view.net_pnl != null) return profit(view.net_pnl);
    const risk = view.risk_valuation;
    if (risk?.depth_complete !== false) return profit(null);
    const cell = profit(risk.estimated_total_pnl);
    if (cell.text !== '—') cell.text = '≈ ' + cell.text;
    return cell;
  }

  function dailyChart(data) {
    if (!Number.isSafeInteger(data?.today) || data.today < 0 || data.today > 100000000 ||
        !Array.isArray(data.values) || data.values.length !== 7 || !Number.isFinite(number(data.total))) return '';
    const values = data.values.map(number);
    if (!values.every(Number.isFinite)) return '';
    const high = Math.max(0, ...values), low = Math.min(0, ...values);
    const range = high - low;
    const zero = range ? high / range * 100 : 50;
    const width = Math.max(5, high.toFixed(2).length, low.toFixed(2).length) + 1;
    const days = values.map((value, i) => {
      // The server already sent Beijing day numbers. Never apply the browser's time zone again.
      const date = new Date((data.today - 6 + i) * 86400000).toISOString().slice(0, 10);
      const label = i === 6 ? '今天' : date.slice(5).replace('-', '/');
      const height = range ? Math.abs(value) / range * 100 : 0;
      const sign = value > 0 ? 'gain' : value < 0 ? 'loss' : 'flat';
      const text = value && Math.abs(value) < 0.005 ? (value > 0 ? '<0.01' : '>−0.01') : value.toFixed(2);
      const title = `${date}  ${value.toFixed(6)} U`;
      return `<li class="${sign}" style="--height:${height}%" title="${title}" aria-label="${title}">
        <span class="daily-bar"><b>${escapeHtml(text)}</b></span>
        <time datetime="${date}">${label}</time></li>`;
    });
    const total = profit(data.total);
    return `<p class="daily-summary">近 7 日平仓净收益 <strong class="${total.className}" title="${total.title}">${total.text}</strong></p>
      <div class="daily-scroll"><ol class="daily-bars" style="--zero:${zero}%;--day-width:${width}ch" aria-label="每日平仓净收益，单位 U">${days.join('')}</ol></div>`;
  }

  function create(profile, get = id => document.getElementById(id)) {
    const paper = profile.mode === 'paper';
    const quantity = value => Number.isFinite(number(value))
      ? (number(value) / (10 ** profile.quantityDecimals)).toFixed(profile.quantityDecimals) : '—';
    // One column definition supplies the heading, width, alignment and value.
    // Empty and populated tables therefore use exactly the same geometry.
    const tables = [
      {id:'accounts', title:paper ? '两平台虚拟账户' : '两平台真实账户', empty:'账户数据暂不可用', minWidth:720,
        columns:[
          {key:'venue', label:'平台', width:24, value:r => venueName(r.venue), className:'account-name'},
          {key:'equity', label:'权益', width:19, numeric:true, value:r => amount(r.equity)},
          {key:'free_margin', label:'可用于加仓', width:19, numeric:true, value:r => {
            const value=common.entryAvailable(r);
            return {text:value.text,title:value.detail+(value.detail?'。加仓还需预留保证金和安全余额，逐仓内资金及浮盈不能直接用于新订单。':'')};
          }},
          {key:'position_units', label:'持仓数量', width:19, numeric:true, value:r => quantity(r.position_units)},
          {key:'margin', label:'保证金模式', width:19, align:'center', value:r => `${r.isolated ? '逐仓' : '非逐仓'} ${r.leverage}×`}
        ]},
      {id:'lots', title:'持有的配对仓位', empty:'暂无持仓', minWidth:1120,
        columns:[
          {key:'opened_ms', label:'开仓时间', width:18, value:r => time(r.opened_ms)},
          {key:'direction', label:'方向', width:20, value:r => r.direction === 'lighter_short' ? '空 Lighter / 多 Entropy' : '空 Entropy / 多 Lighter'},
          {key:'units', label:'每腿数量', width:11, numeric:true, value:r => quantity(r.units)},
          {key:'entry_spread', label:'开仓价差', width:11, numeric:true, value:r => amount(r.entry_spread)},
          {key:'take_profit_contraction', label:'当前需收窄', width:12, numeric:true, value:r => ({
            text:amount(r.profit?.take_profit_contraction),
            title:r.profit?.exit_spread_ceiling==null?'等待后台计算':`平仓价差上限 ${r.profit.exit_spread_ceiling} U；还须扣除手续费、滑点和资金费后净收益为正。`}),
            title:'每组独立计时：从开仓价差的一半，7天线性降低至5；这是价差目标，不是现金收益'},
          {key:'remaining_funding', label:'资金费净收支', width:14, numeric:true, value:r => profit(r.profit?.remaining_funding),
            title:'分摊给剩余持仓的已结算资金费：收入为正，支出为负'},
          {key:'estimated_exit_net', label:'预计净利润', width:14, numeric:true, value:r => profit(r.profit?.estimated_exit_net),
            title:'剩余持仓按当前盘口平仓，扣除开平仓成本并计入已结算资金费的估算'}
        ]}
    ];
    const metrics = [{id:'groups', label:'持仓/平仓组数'}, {id:'pnl', label:'净收益'}, {id:'closed-pnl', label:'平仓净收益'}];
    const emptyRow = (table,loading=false) => `<tr><td colspan="${table.columns.length}" class="empty">${loading?'等待账户数据':table.empty}</td></tr>`;
    function mount() {
      get('status-metrics').innerHTML = metrics.map(m =>
        `<div class="metric glass" data-metric="${m.id}"><small>${m.label}</small><strong id="${m.id}">—</strong></div>`).join('')+'<p id="emergency-progress" role="status" hidden style="grid-column:1 / -1;margin:8px 0 0"></p>';
      get('inventory-tables').innerHTML = tables.map(t => `<section class="card glass" data-module="${t.id}" aria-labelledby="${t.id}-heading">
        <div class="section-heading"><h2 id="${t.id}-heading"><i class="ph ph-${t.id==='accounts'?'wallet':'stack'}" aria-hidden="true"></i>${t.title}</h2><span id="${t.id}-count" class="badge"></span></div><div class="scroll"><table class="inventory-table" style="--table-min-width:${t.minWidth}px" aria-labelledby="${t.id}-heading">
        <colgroup>${t.columns.map(c => `<col style="width:${c.width}%">`).join('')}</colgroup>
        <thead><tr>${t.columns.map(c => `<th scope="col" data-field="${c.key}" class="${c.numeric ? 'numeric' : c.align || ''}"${c.title ? ` title="${escapeHtml(c.title)}"` : ''}>${c.label}</th>`).join('')}</tr></thead>
        <tbody id="${t.id}">${emptyRow(t,true)}</tbody></table></div></section>`).join('') +
        `<section class="card glass" data-module="daily-profit" aria-labelledby="daily-profit-heading">
          <div class="section-heading"><h2 id="daily-profit-heading"><i class="ph ph-chart-bar" aria-hidden="true"></i>每日收益</h2><span class="badge">北京时间 · U</span></div>
          <div id="daily-profit"></div></section>`;
      renderDaily();
    }
    let previousChart;
    function renderDaily(data) {
      const chart = dailyChart(data) || '<p class="daily-summary">近 7 日平仓净收益 <strong>—</strong></p>';
      if (chart !== previousChart) get('daily-profit').innerHTML = chart;
      previousChart = chart;
    }
    function renderTable(table, rows) {
      get(table.id+'-count').textContent=rows.length+' '+(table.id==='accounts'?'个平台':'组');
      get(table.id).innerHTML = rows.length ? rows.map(row => `<tr>${table.columns.map(column => {
        const raw = column.value(row), cell = raw != null && typeof raw === 'object' ? raw : {text:raw ?? '—'};
        const classes = [column.numeric ? 'numeric' : column.align, column.className, cell.className].filter(Boolean).join(' ');
        return `<td data-field="${column.key}" data-label="${escapeHtml(column.label)}"${classes ? ` class="${classes}"` : ''} title="${escapeHtml(cell.title || cell.text)}">${escapeHtml(cell.text)}</td>`;
      }).join('')}</tr>`).join('') : emptyRow(table);
    }
    function render(view, quotesFresh) {
      const snapshot = view.snapshot;
      const emergency=snapshot.emergency_exit, progress=get('emergency-progress');
      const held=snapshot.lots?.length||snapshot.pending||snapshot.positions?.some(p=>Number(p.units)!==0)
        ||view.accounts?.some(a=>Number(a.position_units)!==0);
      progress.hidden=!emergency || !!(emergency.completed_ms && (snapshot.status!=='stopped'||held));
      progress.textContent=progress.hidden?'':emergency.completed_ms?'紧急全部平仓完成：两平台持仓为零，已停止交易。':
        `紧急平仓 · 最大滑点 5% · 剩余 Lighter ${quantity(emergency.remaining_units?.[0])} / Entropy ${quantity(emergency.remaining_units?.[1])}。`+
        (emergency.flat_confirmed_ms?`上次核对持仓已归零（${new Date(emergency.flat_confirmed_ms).toLocaleString()}），仍在核对原订单和成交记录；后台持续复查。`:'正在按各平台实际持仓独立减仓。')+
        (emergency.warnings||[]).filter(Boolean).join('；')+(emergency.accounting_error||'');
      get('groups').textContent = `${(snapshot.lots || []).length} / ${snapshot.closed_groups || 0}`;
      get('groups').title = emergency?.flat_confirmed_ms && !emergency.completed_ms ? '账本组数待核对，实际持仓以上方账户和最近核对时间为准' : '账本持仓组数 / 已平组数';
      for (const [id, cell] of [['pnl', netProfit(view, quotesFresh)], ['closed-pnl', profit(view.profit_accounting?.closed_net_profit)]]) {
        get(id).textContent = cell.text;
        get(id).className = cell.className;
      }
      get('pnl').title = '累计已实现盈亏＋剩余仓位平仓估算－交易手续费＋已结算资金费净收支；包含滑点预留，未结算资金费不计入';
      get('closed-pnl').title = `${paper ? '已完成双腿模拟平仓部分的收益' : '已完成双腿平仓部分的实际收益'}－对应开平仓手续费＋${paper ? '对应资金费模拟估算' : '对应已结算资金费'}；不含未平仓浮动盈亏`;
      const now=Date.now();
      const accounts = ['lighter', 'entropy'].map(venue => (view.accounts || []).find(a => a.venue === venue)).filter(Boolean)
        .map(a=>common.accountForDisplay(a,now,snapshot.config?.account_max_age_ms??3000));
      const profits = new Map((view.profit_accounting?.lots || []).map(p => [p.lot_id, p]));
      const lots = (snapshot.lots || []).map(lot => ({...lot, direction:snapshot.direction, profit:profits.get(lot.id)}));
      [accounts, lots].forEach((rows, i) => renderTable(tables[i], rows));
      renderDaily(view.profit_accounting?.daily_profit);
    }
    return {mount, render, clearDaily:() => renderDaily()};
  }
  const components = {create};
  if (typeof module !== 'undefined' && module.exports) module.exports = components;
  else window.InventoryComponents = components;
})();
