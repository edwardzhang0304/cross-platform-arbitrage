//! Read-only projection of the account actor. Never persisted in Snapshot,
//! never consulted by strategy or execution, and no exchange error text exported.
use super::*;
use moving::{Trend, pullback};

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Report {
    current: Sample,
    last_interruption: Option<Sample>,
    last_confirmed: Option<Sample>,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Sample {
    at_ms: u64,
    direction: Direction,
    trend: Option<&'static str>,
    high_8h: Option<Decimal>,
    peak: Option<Decimal>,
    peak_at_ms: Option<u64>,
    last_filled_peak: Option<Decimal>,
    next_peak_min: Option<Decimal>,
    spread: Option<Decimal>,
    protected_spread: Option<Decimal>,
    pullback: Option<Decimal>,
    required_pullback: Decimal,
    confirmation_started_ms: Option<u64>,
    confirmed_ms: u64,
    required_ms: u64,
    reason_code: &'static str,
    reason: &'static str,
}

type Reason = (&'static str, &'static str);
const DEPTH: Reason = ("depth", "本组可成交深度不足");
const MARGIN: Reason = ("margin", "本组可用资金或保证金不足");
const SLIPPAGE: Reason = ("slippage", "本组成交需要超过滑点上限");
const STALE: Reason = ("quote_invalid", "两边报价缺失、过期或无效");
const GRID: Reason = ("grid_priority", "阶梯加仓优先，完成后回落需重新确认");
const CONFIRMING: Reason = ("confirming", "回落达标，正在连续确认");
const PENDING: Reason = ("order_pending", "回落已确认，订单尚待核对");

// Quote the same group, direction and dynamic protection as the decision.
// Incomplete depth must not be confused with thin full-inventory exit depth.
fn prices(s: &Snapshot, books: &[Book; 2], t: u64) -> Result<(Decimal,Decimal),Reason> {
    if books.iter().any(|b| b.validate(t,s.config.book_max_age_ms).is_err()) {
        return Err(STALE);
    }
    let mid = (books[0].mid().ok_or(STALE)? + books[1].mid().ok_or(STALE)?) / Decimal::TWO;
    let units = s.config.common_units(s.config.group_notional,mid)
        .map_err(|_| ("size_invalid","无法计算本组下单数量"))?;
    let actual = s.direction.entry(books,units).map_err(|_| DEPTH)?;
    let quote = execution::entry_quote(s,books,s.direction,units,t,true)
        .map_err(|e| if e.to_string().contains("depth exceeds protected execution price") {
            SLIPPAGE
        } else { ("quote_guard","本组保护限价核对未通过") })?;
    Ok((actual,quote.spread))
}

fn blocker(s: &Snapshot, x: &Sample, quote_error: Option<Reason>,
    error: Option<&anyhow::Error>) -> Reason {
    use entry_availability::Obstacle;
    let t = x.at_ms;
    if s.status == Status::NeedsAttention || s.live_orphan.is_some() {
        return ("attention","账户或订单需要核对");
    }
    if s.loss_stop.is_some() || s.close_requested || s.status==Status::Closing {
        return ("protective_exit","止损或紧急平仓优先");
    }
    if let Some(op)=&s.pending {
        return match (op.action,op.level) {
            (Action::Open,pullback::LEVEL) => PENDING,
            (Action::Open,manual_entry::LEVEL) => ("manual_priority","手动订单正在处理"),
            (Action::Open,level) if level>0 && level<s.config.max_groups => GRID,
            (Action::Close,_) => ("exit_priority","正在优先处理平仓"),
            _ => ("pending","已有订单正在处理"),
        };
    }
    if s.status==Status::Stopped || s.stop_requested { return ("stopped","策略已停止"); }
    if s.lots.is_empty() { return ("flat","空仓时不执行回落加仓"); }
    if s.entry_margin_block.is_some() { return ("margin_block","保证金拒单保护中"); }
    if s.paused { return ("paused","已暂停新增仓位"); }
    if s.entry_attempts_remaining==Some(0) { return ("budget","本次允许的开仓次数已用完"); }
    if s.lots.len()>=s.config.max_groups { return ("max_groups","持仓组数已达上限"); }
    if s.manual.confirming() { return ("manual_priority","手动请求优先"); }
    if s.entry_funding_wait.as_ref().is_some_and(|w| t<w.retry_after_ms) {
        return ("funds_wait","等待重新核对加仓资金");
    }
    if let Some(problem)=quote_error { return problem; }
    if let Some(p)=&s.automatic_entry_pause {
        return match p.cause {
            Obstacle::Funding => ("margin_recheck","本组资金不足或正在等待恢复确认"),
            Obstacle::Depth => ("depth_recheck","本组深度或滑点保护尚未解除"),
        };
    }
    if let Some(err)=error {
        return match err.downcast_ref::<Obstacle>() {
            Some(Obstacle::Funding) => MARGIN,
            Some(Obstacle::Depth) => DEPTH,
            None => ("check_failed","账户、订单或风控核对失败，请结合本次诊断记录排查"),
        };
    }
    if matches!(s.status,Status::Recovering|Status::RecoveringExposure|Status::PausedEntries) {
        return ("recovering","正在恢复账户或暂停新增仓位");
    }
    if !strategy::funding_is_current(s,t) { return ("funding_stale","资金费记录待同步"); }
    if x.trend.is_none() { return ("trend_warming","8 小时方向数据不足"); }
    if x.trend==Some("falling") { return ("falling","单边下跌期间不加仓"); }
    if x.high_8h.is_none() { return ("range_warming","8 小时整组可成交价差数据不足"); }
    let clock = s.entry_confirmations[s.direction.long()];
    if clock.is_some_and(|(_,level)| level>0 && level<s.config.max_groups) { return GRID; }
    if x.confirmation_started_ms.is_some() {
        if s.decision_observation.is_some_and(|(at,_)| at==t) { return CONFIRMING; }
        return ("awaiting_sample","等待下一次有效判断，进度按上次确认显示");
    }
    if x.peak.is_none() {
        if x.next_peak_min.zip(x.high_8h).is_some_and(|(min,high)|high<min) {
            return ("next_peak","尚未达到上一成交峰值加 5 U 的新高要求");
        }
        return ("new_high","等待持仓期间出现实时 8 小时新高");
    }
    if x.peak_at_ms.is_some_and(|at| t.saturating_sub(at)>=pullback::WINDOW_MS)
        || x.high_8h!=x.peak {
        return ("peak_expired","峰值已失效，等待实时新高");
    }
    if x.pullback.is_none_or(|d|d<x.required_pullback) { return ("drop_short","距峰值回落不足 1 U"); }
    let floor=s.config.entry_threshold(Decimal::ZERO);
    if x.spread.is_some_and(|v|v<floor) { return ("spread_floor","整组价差低于开仓底线"); }
    if x.protected_spread.is_some_and(|v|v<floor) {
        return ("protected_floor","滑点保护后价差低于开仓底线");
    }
    ("waiting_decision","等待两边新报价和下一次有效判断")
}

impl Sample {
    fn reason(&mut self, why: Reason) { (self.reason_code,self.reason)=why; }

    fn read(s: &Snapshot, books: &[Book;2], t: u64, error: Option<&anyhow::Error>) -> Self {
        let trend = s.moving.trend(t,s.direction).map(|trend| match trend {
            Trend::Rising=>"rising", Trend::Falling=>"falling", Trend::Sideways=>"sideways",
        });
        let prices=prices(s,books,t);
        let peak=s.pullback_peak;
        let spread=prices.ok().map(|p|p.0);
        let required_ms=s.config.entry_confirmation_ms.unwrap_or_default();
        let start=s.entry_confirmations[s.direction.long()]
            .filter(|(_,level)| *level==pullback::LEVEL).map(|(at,_)|at);
        // Only actual decisions advance the timer. Polls of a cached book do not.
        let elapsed=start.zip(s.decision_observation)
            .map_or(0,|(at,(last,_))|last.saturating_sub(at)).min(required_ms);
        let mut x=Self {
            at_ms:t, direction:s.direction, trend, high_8h:pullback::high(s,t),
            peak:peak.map(|p|p.spread), peak_at_ms:peak.map(|p|p.at),
            last_filled_peak:s.last_pullback_high,
            next_peak_min:s.last_pullback_high.map(|p|p+pullback::STEP),
            spread, protected_spread:prices.ok().map(|p|p.1),
            pullback:peak.zip(spread).map(|(p,v)|p.spread-v),
            required_pullback:Decimal::ONE, confirmation_started_ms:start,
            confirmed_ms:elapsed, required_ms, reason_code:"", reason:"",
        };
        x.reason(blocker(s,&x,prices.err(),error));
        x
    }
}

pub(crate) fn observe(report: &mut Option<Report>, s: &Snapshot, books: &[Book;2],
    t: u64, error: Option<&anyhow::Error>) {
    if s.config.market!=MarketPair::Openai || !s.config.moving_spread { *report=None; return; }
    let mut current=Sample::read(s,books,t,error);
    let prior=report.as_ref().map(|r|r.current);
    let r=report.get_or_insert(Report{current,last_interruption:None,last_confirmed:None});
    let pending=s.pending.as_ref().filter(|p|p.action==Action::Open && p.level==pullback::LEVEL);
    if let Some(op)=pending {
        if let Some(peak)=op.pullback_peak {
            // Orders retain their confirmed peak even if a newer high arrives.
            current.peak=Some(peak.spread);
            current.peak_at_ms=Some(peak.at);
            current.pullback=current.spread.map(|v|peak.spread-v);
            current.confirmed_ms=current.required_ms;
            current.confirmation_started_ms=prior.filter(|p| p.peak_at_ms==Some(peak.at))
                .and_then(|p|p.confirmation_started_ms);
            if op.created_ms==t && s.decision_observation.is_some_and(|(at,_)| at==t) {
                r.last_confirmed=Some(current);
            }
        }
    } else if let Some(old)=prior {
        if let Some(last)=r.last_confirmed.as_mut().filter(|p|p.reason_code==PENDING.0) {
            last.reason(if s.last_pullback_high==last.peak {
                ("matched","回落加仓已配对成交")
            } else if s.reason.starts_with("unsent entry expired") {
                ("recheck_failed","发单前复核未通过，未发单")
            } else {
                ("unfilled","本次确认未形成新增配对持仓")
            });
        }
        if old.confirmation_started_ms.is_some() && old.confirmed_ms<old.required_ms
            && old.confirmation_started_ms!=current.confirmation_started_ms {
            // Keep progress at the last valid sample, not elapsed wall time.
            let mut lost=Sample { at_ms:t,trend:current.trend,high_8h:current.high_8h,
                spread:current.spread,protected_spread:current.protected_spread,
                pullback:old.peak.zip(current.spread).map(|(p,v)|p-v),..old };
            lost.reason(if current.reason_code==CONFIRMING.0 {
                ("confirmation_gap","有效判断不连续，已重新计时")
            } else if current.peak_at_ms.is_some_and(|at|Some(at)!=old.peak_at_ms) {
                ("peak_changed","出现新峰值，原确认已中断")
            } else { (current.reason_code,current.reason) });
            r.last_interruption=Some(lost);
        }
    }
    r.current=current;
}
