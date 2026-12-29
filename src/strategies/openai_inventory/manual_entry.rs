//! Human timing, ordinary paired execution. A preview cannot dispatch anything.
//! A confirmed intent lives in memory until a single ordinary reservation wins.
use super::*;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// Separate from the grid, timed additions and historical 1000/1001 lots.
pub(super) const LEVEL: usize = 1002;
const PREVIEW_MS: u64 = 15_000;
const CONFIRM_TIMEOUT_MS: u64 = 8_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    pub adding: bool,
    pub direction: Direction,
    pub spread: Decimal,
    pub protected_spread: Decimal,
    /// The server-issued floor is fixed at preview, never rebased on a later quote.
    pub minimum_spread: Decimal,
    pub quantity: Decimal,
    pub margin: Decimal,
    pub leverage: u32,
    pub estimated_fee: Decimal,
    pub slippage_bps: u32,
    pub expires_ms: u64,
    pub(super) units: i64,
    instance_id: String,
    sequence: u64,
    held: i64,
}

#[derive(Debug, Clone)]
struct Intent {
    quote: Quote,
    accepted: u64,
}

#[derive(Debug, Clone)]
struct Reservation {
    created_ms: u64,
    id: String,
    expires_ms: u64,
    units: i64,
    tier: u32,
    floor: Decimal,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Session {
    // A rejection before reservation does not advance the ledger sequence.
    request_no: u64,
    intent: Option<Intent>,
    receipt: Option<(u64, String)>,
    order: Option<Reservation>,
}

impl Session {
    pub(super) fn confirming(&self) -> bool { self.intent.is_some() }
    pub(super) fn reserved(&mut self, id: &str, now: u64, quote: &Quote) {
        self.order = Some(Reservation {
            created_ms: now, id: id.to_owned(),
            expires_ms: quote.expires_ms, units: quote.units, tier: quote.slippage_bps, floor: quote.minimum_spread,
        });
        self.receipt = None;
    }
    // Only for a reservation known never to have been sent. Never echo a raw venue error.
    pub(super) fn rejected(&mut self, id: &str, now: u64, why: &'static str) {
        if self.order.as_ref().is_some_and(|o| o.id == id) {
            self.order = None;
            self.receipt = Some((now, why.to_owned()));
        }
    }
    fn outcome(&self, s: &Snapshot, now: u64) -> String {
        if self.confirming() { return "正在核对手动订单条件".into(); }
        if let Some(order) = &self.order {
            if s.pending.as_ref().is_some_and(|p| p.id == order.id) {
                return "手动订单正在核对，请勿重复操作".into();
            }
            if now.saturating_sub(order.created_ms) < 15_000 {
                return if s.manual_entry_ids.contains(&order.id) { "手动订单已配对成交".into() }
                    else { "手动订单未形成新持仓，请核对账户状态".into() };
            }
        }
        self.receipt.as_ref().filter(|(at,_)| now.saturating_sub(*at) < 15_000)
            .map(|(_,message)| message.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Panel {
    trend: Option<&'static str>,
    high: Option<Decimal>,
    low: Option<Decimal>,
    spread: Option<Decimal>,
    first_threshold: Option<Decimal>,
    direction: Direction,
    allowed: bool,
    reason: String,
    adding: bool,
    confirming: bool,
    request_no: u64,
    outcome: String,
}

fn supported(s: &Snapshot) -> bool {
    let c = &s.config;
    c.market == MarketPair::Openai && c.moving_spread && execution::dynamic_entry(c)
        && c.capital_multiplier == 10 && c.group_notional == Decimal::from(150)
        && c.leverage == 3 && c.max_groups == 20 && c.entry_confirmation_ms == Some(3_000)
}

fn direction(s: &Snapshot, books: &[Book;2]) -> Direction {
    if !s.lots.is_empty() { return s.direction; }
    if s.config.direction_policy != DirectionPolicy::Both { return Direction::LighterLong; }
    if books.iter().any(|b| b.asks.is_empty() || b.bids.is_empty()) { return s.direction; }
    if Direction::LighterShort.top_entry(books) >= Direction::LighterLong.top_entry(books) {
        Direction::LighterShort
    } else { Direction::LighterLong }
}

fn size(s: &Snapshot, books: &[Book;2], now: u64) -> Result<i64> {
    for b in books { b.validate(now, s.config.book_max_age_ms).context("等待两边有效报价")?; }
    let price = (books[0].mid().context("缺少报价")? + books[1].mid().context("缺少报价")?) / Decimal::TWO;
    s.config.common_units(s.config.group_notional, price)
}

// A tiny price change at a rounding boundary must not silently resize an
// authorized order. Limit drift to a single common step and reprice that
// exact quantity, including its full depth and margin, on both venues.
fn checked_units(s: &Snapshot, books: &[Book;2], now: u64, locked: Option<i64>) -> Result<i64> {
    let current = size(s,books,now)?;
    let units = locked.unwrap_or(current);
    ensure!(units > 0 && current > 0 && units.abs_diff(current) <= s.config.common_step() as u64,
        "每边数量已变，请重新预览");
    Ok(units)
}

pub(super) fn panel(s: &Snapshot, books: &[Book;2], accounts: Option<&[AccountEvidence;2]>, now: u64, ticket: Option<&Quote>) -> Option<Panel> {
    if !supported(s) { return None; }
    let direction = direction(s, books);
    let trend = s.moving.trend(now, direction).map(|t| match t {
        moving::Trend::Rising => "rising", moving::Trend::Falling => "falling", moving::Trend::Sideways => "sideways",
    });
    let window = moving::first_window(s, direction, now);
    // The monitor must check the exact units on an open dialog, even if a
    // fresh preview would now round to a slightly different group size.
    let locked = ticket.filter(|q| q.expires_ms > now && q.instance_id == s.instance_id
        && q.sequence == s.sequence && q.held == s.paired_units() && q.direction == direction
        && !s.manual.confirming()).map(|q| q.units);
    let spread = checked_units(s, books, now, locked).ok().and_then(|units| direction.entry(books, units).ok());
    let check = if locked.is_some() { quote(s, books, accounts, now, locked) }
        else { preview(s, books, accounts, now) };
    Some(Panel {
        trend, high: window.map(|w| w.1), low: window.map(|w| w.0), first_threshold: window.and_then(|w| w.2),
        direction, spread, allowed: check.is_ok(), reason: check.err().map(|e| e.to_string()).unwrap_or_default(),
        adding: !s.lots.is_empty(), confirming: s.manual.confirming(),
        request_no: s.manual.request_no, outcome: s.manual.outcome(s, now),
    })
}

pub(super) fn admission(s: &Snapshot, now: u64) -> Result<()> {
    ensure!(supported(s), "仅适用于 OPENAI 每边 50U 策略");
    ensure!(matches!(s.status, Status::Running | Status::Warming) && !s.paused && !s.stop_requested
        && s.entry_attempts_remaining.is_none(), "策略未运行或已暂停新增仓位");
    ensure!(s.live_orphan.is_none() && s.loss_stop.is_none() && !s.close_requested && !s.stop_after_close
        && !s.exit_batch_active && !s.deferred_rules_recovery && !emergency_exit::active(s)
        && s.recovery_after_ms.is_none() && s.consecutive_rollbacks < 3
        && s.liquidation_protection.is_none(), "当前处于平仓、恢复或风控保护中");
    ensure!(s.entry_margin_block.is_none() && s.automatic_entry_pause.is_none()
        && s.entry_funding_wait.as_ref().is_none_or(|w| now >= w.retry_after_ms), "加仓保护中，请等待资金或盘口核对");
    ensure!(s.lots.len() < s.config.max_groups, "持仓已满");
    ensure!(s.anchor.is_some() == !s.lots.is_empty(), "持仓基准待核对");
    ensure!(strategy::funding_is_current(s, now), "资金费记录待核对");
    Ok(())
}

// Unsent manual reservations must belong to this process. Once an attempt
// is durable the usual order reconciliation path owns the entire operation.
pub(super) fn revalidate(s: &Snapshot, op: &Operation, books: &[Book;2], now: u64) -> Result<Decimal> {
    admission(s, now)?;
    ensure!(s.manual.order.as_ref().is_some_and(|order| order.created_ms == op.created_ms && order.id == op.id
            && now < order.expires_ms && order.units == op.requested_units
            && op.min_entry_spread == Some(order.floor) && op.entry_slippage_bps == Some(order.tier))
        && now >= op.created_ms && now - op.created_ms <= CONFIRM_TIMEOUT_MS, "手动指令已失效");
    checked_units(s,books,now,Some(op.requested_units))?;
    ensure!(op.entry_slippage_bps.is_some_and(|t| (1..=5).contains(&t))
        && op.min_entry_spread.is_some()
        && direction(s,books) == s.direction, "手动开仓条件已变");
    Ok(s.config.entry_threshold(Decimal::ZERO))
}

pub fn preview(s: &Snapshot, books: &[Book;2], accounts: Option<&[AccountEvidence;2]>, now: u64) -> Result<Quote> {
    ensure!(!s.manual.confirming(), "手动请求正在确认中");
    quote(s, books, accounts, now, None)
}

fn quote(s: &Snapshot, books: &[Book;2], accounts: Option<&[AccountEvidence;2]>, now: u64, locked: Option<i64>) -> Result<Quote> {
    admission(s, now)?;
    ensure!(s.pending.is_none() && s.previous_group_exit.is_empty(), "已有订单或平仓信号待处理");
    let accounts = accounts.context("等待账户核对")?;
    s.assert_reconciled(accounts).context("双边持仓待核对")?;
    let units = checked_units(s,books,now,locked)?;
    let direction = direction(s, books);
    ensure!(direction == Direction::LighterLong || s.config.direction_policy == DirectionPolicy::Both, "交易方向不匹配");
    let guard = execution::entry_quote(s, books, direction, units, now, true).context("整组盘口深度不足")?;
    let spread = direction.entry(books, units)?;
    let floor = s.config.entry_threshold(Decimal::ZERO);
    ensure!(spread.min(guard.spread) >= floor, "保护价差未达到开仓底线");
    strategy::risk_for_direction(s, books, accounts, now, units, Action::Open, guard.tier, direction)
        .context("账户、保证金或风险检查未通过")?;
    let quantity = s.config.quantity(units);
    let fee = |venue: Venue, rate: Decimal| -> Result<Decimal> {
        let (vwap,_) = books[venue.index()].vwap(direction.open_side(venue), units)?;
        Ok(quantity * vwap * rate)
    };
    Ok(Quote {
        adding: !s.lots.is_empty(), direction, spread, protected_spread: guard.spread,
        minimum_spread: (guard.spread - Decimal::ONE).max(floor),
        quantity, units, margin: s.config.group_notional / Decimal::from(s.config.leverage),
        leverage: s.config.leverage, estimated_fee: fee(Venue::Lighter,s.config.fee_lighter)?
            + fee(Venue::Entropy,s.config.fee_entropy)?,
        slippage_bps: guard.tier.context("缺少保护档位")?, expires_ms: now.saturating_add(PREVIEW_MS),
        instance_id: s.instance_id.clone(), sequence: s.sequence, held: s.paired_units(),
    })
}

fn recheck(expected: &Quote, current: &Quote) -> Result<()> {
    ensure!(expected.instance_id == current.instance_id && expected.sequence == current.sequence
        && expected.held == current.held && expected.adding == current.adding
        && expected.direction == current.direction, "仓位或方向已变，请重新预览");
    ensure!(expected.units == current.units && expected.quantity == current.quantity, "每边数量已变，请重新预览");
    ensure!(current.slippage_bps <= expected.slippage_bps, "所需滑点超过预览上限，请重新预览");
    ensure!(current.protected_spread.min(current.spread) >= expected.minimum_spread,
        "当前保护价差低于预览允许的最低价差，请重新预览");
    Ok(())
}

pub(super) fn accept(s: &mut Snapshot, expected: &Quote, books: &[Book;2],
    accounts: Option<&[AccountEvidence;2]>, now: u64) -> Result<()> {
    ensure!(now < expected.expires_ms && expected.expires_ms - now <= PREVIEW_MS, "预览已过期，请重新预览");
    ensure!(!s.manual.confirming(), "手动请求正在确认中");
    recheck(expected, &quote(s, books, accounts, now, Some(expected.units))?)?;
    strategy::clear_entry_confirmation(s);
    s.manual = Session { request_no: s.manual.request_no.saturating_add(1),
        intent: Some(Intent { quote: expected.clone(), accepted: now }),
        ..Default::default() };
    Ok(())
}

pub(super) fn cancel(s: &mut Snapshot, now: u64, message: &str) {
    if s.manual.intent.take().is_some() {
        s.manual.receipt = Some((now, message.to_owned()));
        strategy::clear_entry_confirmation(s);
    }
}

pub(super) fn expire(s: &mut Snapshot, now: u64) {
    if let Some(intent) = &s.manual.intent {
        if now < intent.accepted || now - intent.accepted >= CONFIRM_TIMEOUT_MS
            || now >= intent.quote.expires_ms {
            cancel(s, now, "本次手动请求已超时，未下单");
        } else if admission(s, now).is_err() || s.pending.is_some() {
            cancel(s, now, "交易条件已变，手动请求已取消");
        }
    }
}

/// One fresh protected observation per confirmed manual order. No automatic retry.
pub(super) fn observe(s: &mut Snapshot, books: &[Book;2], accounts: &[AccountEvidence;2], now: u64) -> Option<Quote> {
    expire(s, now);
    let intent = s.manual.intent.as_ref()?;
    if let Err(error) = quote(s, books, Some(accounts), now, Some(intent.quote.units)).and_then(|q| recheck(&intent.quote, &q)) {
        cancel(s, now, &error.to_string());
        return None;
    }
    s.manual.intent.take().map(|i| i.quote)
}

#[cfg(test)]
#[path = "manual_entry_tests.rs"]
pub(crate) mod tests;
