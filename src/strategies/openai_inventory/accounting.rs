//! Settlement-time funding attribution shared by reporting and normal profit exits.
use super::*;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn key(f: &Funding) -> String { format!("{:?}:{}", f.venue, f.id) }

/// Backfilling an old ID adds its detail, never its cash flow a second time.
pub fn record_funding(s: &mut Snapshot, f: Funding) -> Result<()> {
    ensure!(!f.id.is_empty() && f.time_ms > 0, "invalid funding identity/time");
    let id = key(&f);
    if let Some(old) = s.funding_records.get(&id) {
        ensure!(old == &f, "duplicate funding id has different payload");
        ensure!(s.funding_ids.contains(&id), "funding record missing deduplication id");
        return Ok(());
    }
    if s.funding_ids.insert(id.clone()) {
        s.positions[f.venue.index()].funding += f.amount;
    }
    s.funding_records.insert(id, f);
    Ok(())
}

pub fn funding_history_complete(s: &Snapshot) -> bool {
    if s.funding_records.len() != s.funding_ids.len()
        || s.funding_records.iter().any(|(id, f)| !s.funding_ids.contains(id) || *id != key(f)) {
        return false;
    }
    [Venue::Lighter, Venue::Entropy].into_iter().all(|v|
        s.funding_records.values().filter(|f| f.venue == v).map(|f| f.amount).sum::<Decimal>()
            == s.positions[v.index()].funding)
}

#[derive(Debug, Clone, Serialize)]
pub struct LotNetProfit {
    pub lot_id: String,
    /// Lifetime settled funding, including the portion attributable to units already closed.
    pub settled_funding: Option<Decimal>,
    pub remaining_funding: Option<Decimal>,
    /// Open-position estimate after entry costs, close fees/protection and remaining funding.
    pub estimated_exit_net: Option<Decimal>,
    /// Required contraction for this group's current stage, in spread units.
    pub take_profit_contraction: Option<Decimal>,
    pub exit_spread_ceiling: Option<Decimal>,
    /// Costs have consumed the normal contraction floor. Rebound waived.
    pub breakeven_exit: bool,
    /// The independent loss budget is present only for enrolled lots.
    pub group_loss_limit: Option<Decimal>,
    /// A tracked lot must also see its executable spread rebound to this value.
    pub trailing_rebound_spread: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetProfitAccounting {
    /// Monitoring only. Completed profitable pairs sorted by completion time,
    /// indexed by short venue. The server never serializes the fill index.
    #[serde(skip)]
    pub profitable_closes: Option<Arc<[Vec<u64>; 2]>>,
    /// Completed paired-close portions, using actual fills/fees and their settled funding.
    /// None when the ledger cannot establish the full attribution; excludes open exposure.
    pub closed_net_profit: Option<Decimal>,
    pub daily_profit: Option<DailyProfit>,
    pub settled_funding: Decimal,
    pub funding_complete: bool,
    /// Failed operations/unassignable history; stays in total PnL, never charged to later lots.
    pub unallocated_funding: Decimal,
    pub lots: Vec<LotNetProfit>,
}

/// Beijing calendar day numbers since 1970-01-01. Values run oldest to today.
#[derive(Debug, Clone, Serialize)]
pub struct DailyProfit {
    pub today: u64,
    pub values: [Decimal; 7],
    pub total: Decimal,
}

fn beijing_day(ms: u64) -> u64 { ms.saturating_add(8 * 3_600_000) / 86_400_000 }

impl DailyProfit {
    fn window(days: &BTreeMap<u64, Decimal>, now: u64) -> Self {
        let today = beijing_day(now);
        let values = std::array::from_fn(|i| today.checked_sub(6 - i as u64)
            .and_then(|day| days.get(&day).copied()).unwrap_or_default());
        Self { today, values, total: values.iter().copied().sum() }
    }
}

#[derive(Default, Clone)]
struct Bucket {
    units: i64,
    total: Decimal,
    remaining: Decimal,
    opening_units: i64,
    closing_units: i64,
    opening_cash: Decimal,
    closing_cash: Decimal,
    // For lifetime group risk only. Closed P&L already counts the bridge separately.
    minimum_net: Decimal,
}
impl Bucket {
    fn fill(&mut self, signed: i64) {
        if self.units != 0 && signed.signum() != self.units.signum() {
            let closed = signed.abs().min(self.units.abs());
            // Round the still-held portion once; the released portion absorbs the remainder.
            self.remaining = self.remaining * Decimal::from(self.units.abs() - closed)
                / Decimal::from(self.units.abs());
        }
        self.units += signed;
    }
}

#[derive(Default)]
struct Attribution {
    complete: bool,
    groups: BTreeMap<String, [Bucket; 2]>,
    minimum: MinimumExposure,
    unallocated: Decimal,
    history: Option<CloseHistory>,
}

#[derive(Default)]
struct ClosedPortion {
    units: [i64; 2],
    cash: Decimal,
    completed_ms: u64,
}

/// Reporting only. An emergency retires the rest of each lot in one operation,
/// even if each venue's individual fill has a different order ID.
#[derive(Default)]
struct CloseHistory {
    portions: BTreeMap<String, BTreeMap<String, ClosedPortion>>,
    repair_funding: BTreeMap<String, Decimal>,
    days: BTreeMap<u64, Decimal>,
}

impl CloseHistory {
    fn portion(&mut self, lot: &str, operation: &str) -> &mut ClosedPortion {
        self.portions.entry(lot.to_owned()).or_default().entry(operation.to_owned()).or_default()
    }

    fn by_day(mut self, groups: &BTreeMap<String, [Bucket; 2]>)
        -> Option<(BTreeMap<u64, Decimal>, [Vec<u64>; 2])> {
        let mut exits = BTreeMap::<String, (usize, u64, Decimal)>::new();
        for (id, operations) in self.portions {
            let buckets = groups.get(&id)?;
            let original = Decimal::from(buckets[0].opening_units.abs());
            if original.is_zero() { return None; }
            let opening = buckets[0].opening_cash + buckets[1].opening_cash;
            let short = usize::from(buckets[0].opening_units > 0);
            let mut portions: Vec<_> = operations.into_iter().collect();
            portions.sort_by_key(|(_, p)| p.completed_ms);
            let mut closed = 0;
            let mut allocated = Decimal::ZERO;
            for (operation, p) in portions {
                if p.units[0] <= 0 || p.units[0] != p.units[1] || p.completed_ms == 0 { return None; }
                closed += p.units[0];
                // Use cumulative shares so rounding never charges entry costs twice.
                let share = opening * Decimal::from(closed) / original;
                let net = p.cash + (share - allocated);
                *self.days.entry(beijing_day(p.completed_ms)).or_default() += net;
                // Emergency allocations have an empty operation key. One
                // ordinary batch gets one timestamp, even if it spans slots.
                if !operation.is_empty() {
                    let e = exits.entry(operation).or_insert((short, 0, Decimal::ZERO));
                    e.1 = e.1.max(p.completed_ms);
                    e.2 += net;
                }
                allocated = share;
            }
        }
        let mut profitable = [Vec::new(), Vec::new()];
        for (short, completed, net) in exits.into_values() {
            if net > Decimal::ZERO { profitable[short].push(completed); }
        }
        for times in &mut profitable { times.sort_unstable(); }
        Some((self.days, profitable))
    }
}

/// A minimum-size top-up is temporary exposure on one venue inside a single close,
/// never another lot. Keep its cash and settlement shares separate even when
/// the original lot was only partially closed. At most one operation is active.
#[derive(Default)]
struct MinimumExposure {
    operation: String,
    venue: Option<Venue>,
    emergency: bool,
    units: i64,
    cash: Decimal,
    funding: Decimal,
    last_lot: Option<String>,
    allocated: Decimal,
}

fn owns(order: &str, operation: &str) -> bool {
    order == operation || order.starts_with(&format!("{operation}-v2-"))
}

/// Rebuild the two close totals from deduplicated executions, including retries
/// whose request slots have already been cleared. The totals may still differ
/// while repairing. Never infer a fill from an account balance or an order ack.
pub(super) fn verify_parallel_close_receipts(s: &Snapshot, op: &Operation) -> Result<()> {
    use Venue::{Entropy, Lighter};
    ensure!(op.parallel_close.is_some() && op.action == Action::Close && !op.id.is_empty()
        && op.first_venue == Lighter && op.unwind_hedge.is_none() && op.unwind_hedge_filled == 0
        && op.requested_units > 0 && op.requested_units % s.config.common_step() == 0
        && !s.closed_lot_allocations.contains_key(&op.id), "invalid parallel close reservation");
    let prefix = format!("{}-v2-", op.id);
    let first = op.first.as_ref().context("missing parallel Lighter request")?;
    let hedge = op.hedge.as_ref().context("missing parallel Entropy request")?;
    for (r, v, name) in [(first, Lighter, "first"), (hedge, Entropy, "hedge")] {
        ensure!(r.id == format!("{prefix}{name}") && r.venue == v && r.reduce_only
            && r.units == op.requested_units && r.side == s.direction.side(v, Action::Close)
            && r.limit > Decimal::ZERO, "invalid parallel close request");
    }
    lighter_vwap::verify(s, first, &[])?;
    if let Some(r) = &op.align_close { lighter_vwap::verify(s, r, &[])?; }
    if let Some(r) = op.minimum_recovery.as_ref().filter(|m| m.lighter).and_then(|m| m.current.as_ref()) {
        lighter_vwap::verify(s, r, &[])?;
    }
    let numbered = |id: &str, kind: &str, last: u32| id.strip_prefix(kind)
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n > 0 && n <= last && id == format!("{kind}{n}"));
    let minimum = op.minimum_recovery.as_ref();
    let bridge = minimum.map(MinimumRecovery::venue).unwrap_or(Entropy);
    let mut closed = [0i64; 2];
    let mut values = [Decimal::ZERO; 2];
    let (mut aligned, mut repaired, mut added, mut exited) = (0i64, 0i64, 0i64, 0i64);
    for (key, f) in &s.fills {
        let Some(id) = f.order_id.strip_prefix(&prefix) else {
            ensure!(f.order_id != op.id, "unidentified parallel close fill");
            continue;
        };
        let (v, request, counter) = match id {
            "first" => (Lighter, Some(first), None),
            "hedge" => (Entropy, Some(hedge), None),
            x if numbered(x, "align-close-", op.repair_attempt) => (Lighter, None, Some(&mut aligned)),
            x if numbered(x, "repair-", op.repair_attempt) => (Entropy, None, Some(&mut repaired)),
            x if minimum.is_some_and(|m| m.add_attempts > 0 && x == format!("min-add-{}", m.add_attempts))
                => (bridge, None, Some(&mut added)),
            x if minimum.is_some_and(|m| numbered(x, "min-exit-", m.exit_attempts))
                => (bridge, None, Some(&mut exited)),
            _ => anyhow::bail!("unrecognized parallel close fill"),
        };
        let opening = id.starts_with("min-add-");
        ensure!(f.venue == v && !f.id.is_empty() && *key == format!("{v:?}:{}", f.id)
            && s.fill_opening.get(key) == Some(&opening)
            && f.side == s.direction.side(v, if opening { Action::Open } else { Action::Close })
            && f.units > 0 && f.units % s.config.market.venue_step(v) == 0 && f.price > Decimal::ZERO
            && (v == Lighter || request.is_none_or(|r|
                if r.side == Side::Buy { f.price <= r.limit } else { f.price >= r.limit })),
            "invalid parallel close execution");
        if let Some(n) = counter {
            *n = n.checked_add(f.units).context("parallel close quantity overflow")?;
        }
        if id.starts_with("min-") { continue; }
        let i = v.index();
        closed[i] = closed[i].checked_add(f.units).context("parallel close quantity overflow")?;
        // Lighter alignments extend first_value. Entropy repairs, unlike the
        // original hedge order, only affect realized cash and repair_filled.
        if v == Lighter || request.is_some() {
            values[i] = f.price.checked_mul(Decimal::from(f.units))
                .and_then(|cost| values[i].checked_add(cost)).context("parallel close value overflow")?;
        }
    }
    ensure!(closed.iter().all(|&n| n <= op.requested_units)
        && aligned == op.align_close_filled
        && closed[1] - repaired == op.hedge_filled && values == [op.first_value, op.hedge_value],
        "parallel close receipts disagree");
    if let Some(m) = minimum {
        let deficit = if m.lighter { closed[1] - closed[0] } else { closed[0] - closed[1] };
        ensure!(added == m.added_units && exited == m.exited_units && m.original_units > 0
            && deficit == m.original_units && exited - added <= deficit,
            "parallel minimum recovery receipts disagree");
        // finish credits only the deficit. The gross temporary turnover never
        // consumes a lot and does not change the original orders' cash totals.
        if m.current.is_none() && exited - added == deficit {
            if m.lighter && op.first_filled != closed[0] {
                closed[0] = closed[1];
            } else if !m.lighter && op.repair_filled != repaired {
                repaired += deficit;
            }
        }
    }
    ensure!(closed[0] == op.first_filled && repaired == op.repair_filled, "parallel repair receipts disagree");
    Ok(())
}

/// Replay settlement-time exposure, not the current group's size or fetch time.
/// Actual batch-close allocations are consumed in their recorded order, per venue.
fn attribute(s: &Snapshot) -> Attribution {
    attribute_with_reservation(s, false)
}

fn attribute_with_reservation(s: &Snapshot, allow_unsent_close: bool) -> Attribution {
    let mut ids: BTreeSet<String> = s.lots.iter().map(|l| l.id.clone()).collect();
    ids.extend(s.closed_lot_allocations.values().flatten().map(|a| a.lot_id.clone()));
    let mut result = Attribution { complete: funding_history_complete(s)
        && (s.pending.is_none() || allow_unsent_close && unsent_close(s))
        && s.live_orphan.is_none() && !super::emergency_exit::active(s),
        history: (!allow_unsent_close).then(CloseHistory::default), ..Default::default() };
    for id in &ids { result.groups.insert(id.clone(), Default::default()); }
    let mut other: [Bucket; 2] = Default::default();
    let mut closed_used: BTreeMap<(String, usize), i64> = BTreeMap::new();
    let mut fills: Vec<_> = s.fills.values().collect();
    fills.sort_by(|a, b| (a.time_ms, &a.id).cmp(&(b.time_ms, &b.id)));
    let mut funding: Vec<_> = s.funding_records.values().collect();
    funding.sort_by(|a, b| (a.time_ms, &a.id).cmp(&(b.time_ms, &b.id)));
    let mut cursor = 0;
    for f in funding {
        while cursor < fills.len() && fills[cursor].time_ms < f.time_ms {
            apply_fill(fills[cursor], s, &ids, &mut result, &mut other, &mut closed_used);
            cursor += 1;
        }
        let i = f.venue.index();
        // Without venue sequence numbers, a fill in the settlement millisecond is ambiguous.
        let boundary_ambiguous = fills[cursor..].iter().take_while(|x| x.time_ms == f.time_ms)
            .any(|x| x.venue == f.venue);
        let extra = if result.minimum.venue == Some(f.venue) { result.minimum.units } else { 0 };
        let total = other[i].units + extra + result.groups.values().map(|b| b[i].units).sum::<i64>();
        let mixed = result.groups.values().map(|b| b[i].units).chain([other[i].units, extra])
            .any(|u| u != 0 && u.signum() != total.signum());
        if f.amount.is_zero() { continue; }
        if boundary_ambiguous || total == 0 || mixed {
            result.complete = false;
            result.unallocated += f.amount;
            continue;
        }
        let active: Vec<_> = result.groups.iter().filter(|(_, b)| b[i].units != 0)
            .map(|(id, b)| (id.clone(), b[i].units.abs())).collect();
        let mut left = f.amount;
        for (n, (id, units)) in active.iter().enumerate() {
            let part = if n + 1 == active.len() && other[i].units == 0 && extra == 0 { left }
                else { f.amount * Decimal::from(*units) / Decimal::from(total.abs()) };
            let bucket = &mut result.groups.get_mut(id).unwrap()[i];
            bucket.total += part;
            bucket.remaining += part;
            left -= part;
        }
        if extra != 0 {
            let part = if other[i].units == 0 { left }
                else { f.amount * Decimal::from(extra.abs()) / Decimal::from(total.abs()) };
            result.minimum.funding += part;
            left -= part;
        }
        other[i].total += left;
        other[i].remaining += left;
    }
    for f in &fills[cursor..] {
        apply_fill(f, s, &ids, &mut result, &mut other, &mut closed_used);
    }
    if result.minimum.units != 0 { result.complete = false; }
    for i in 0..2 {
        let total = other[i].units + result.groups.values().map(|b| b[i].units).sum::<i64>();
        if total != s.positions[i].units { result.complete = false; }
        for (id, buckets) in &result.groups {
            let expected = s.lots.iter().find(|l| &l.id == id).map_or(0, |l|
                l.units * s.direction.open_side(if i == 0 { Venue::Lighter } else { Venue::Entropy }).sign());
            if buckets[i].units != expected { result.complete = false; }
        }
    }
    result.unallocated += other.iter().map(|b| b.total).sum::<Decimal>();
    // Missing historical rows remain visible in the total, not silently assigned as zero.
    result.unallocated += s.positions.iter().map(|p| p.funding).sum::<Decimal>()
        - s.funding_records.values().map(|f| f.amount).sum::<Decimal>();
    result
}

// A reserved exit with no request/fill has not changed exposure. Its final
// pre-submit profit check must use the same funding as candidate selection.
fn unsent_close(s: &Snapshot) -> bool {
    s.pending.as_ref().is_some_and(|p| p.action == Action::Close
        && p.minimum_recovery.is_none()
        && p.first.is_none() && p.hedge.is_none() && p.repair.is_none()
        && p.align_close.is_none() && p.unwind_hedge.is_none()
        && p.first_filled == 0 && p.hedge_filled == 0 && p.repair_filled == 0
        && p.align_close_filled == 0 && p.unwind_hedge_filled == 0)
}

/// Built once for a candidate batch. Unknown attribution blocks profit-taking,
/// never the independent loss, liquidation or emergency reducing paths.
pub(super) struct ProfitFunding {
    /// Cash already earned/spent over the lifetime of each protected group.
    /// Includes earlier partial exits and funding on the subsequently released size.
    pub(super) stop_cash: BTreeMap<String, Decimal>,
    remaining: Option<BTreeMap<String, Decimal>>,
}
impl ProfitFunding {
    pub fn new(s: &Snapshot) -> Self {
        let safe = funding_history_complete(s) && (s.pending.is_none() || unsent_close(s))
            && s.live_orphan.is_none() && !super::emergency_exit::active(s);
        // With no settlement cash flows there is nothing to allocate. This also
        // supports old ledgers which predate retained opening-fill detail.
        let no_settlements = safe && s.funding_records.is_empty();
        let zero_funding = || Some(s.lots.iter().map(|l| (l.id.clone(), Decimal::ZERO)).collect());
        if no_settlements && s.group_stops.is_empty() {
            return Self { stop_cash: BTreeMap::new(), remaining: zero_funding() };
        }
        let a = attribute_with_reservation(s, true);
        let mut stop_cash = BTreeMap::new();
        if safe && a.complete {
            for id in s.group_stops.keys() {
                if let Some(pair) = a.groups.get(id) {
                    stop_cash.insert(id.clone(), pair.iter().map(|b| b.opening_cash + b.closing_cash + b.total + b.minimum_net).sum());
                }
            }
        }
        // Adding a protected lot must not disable the original zero-settlement
        // profit path on a legacy ledger. Stop losses still require verified cash.
        let remaining = if no_settlements { zero_funding() } else {
            (safe && a.complete).then(|| a.groups.into_iter()
                .map(|(id, b)| (id, b.iter().map(|x| x.remaining).sum())).collect())
        };
        Self { stop_cash, remaining }
    }
    pub(super) fn remaining(&self, lot: &Lot) -> Result<Decimal> {
        self.remaining.as_ref().and_then(|m| m.get(&lot.id)).copied()
            .ok_or_else(|| anyhow::anyhow!("group funding attribution unavailable; normal profit exit waiting"))
    }
    pub fn slice(&self, lot: &Lot, qty: i64) -> Result<Decimal> {
        ensure!(qty > 0 && qty <= lot.units, "invalid profit funding slice");
        Ok(self.remaining(lot)? * Decimal::from(qty) / Decimal::from(lot.units))
    }
}

fn apply_fill(f: &Fill, s: &Snapshot, ids: &BTreeSet<String>, result: &mut Attribution,
    other: &mut [Bucket; 2], used: &mut BTreeMap<(String, usize), i64>) {
    let i = f.venue.index();
    let cash = -s.config.quantity(f.units) * f.price * Decimal::from(f.side.sign()) - f.fee;
    let key = format!("{:?}:{}", f.venue, f.id);
    let forced = s.emergency_fill_allocations.get(&key);
    // An entry rollback owns its own temporary turnover. Let the ordinary
    // opening bucket account for its cash, fees and settlement exposure just
    // like a direct unwind. If no lot survives it belongs to unpaired trades.
    // Only close bridges use the separate minimum/close-allocation bucket.
    let minimum = f.order_id.rsplit_once("-v2-min-").filter(|(op, _)|
        !op.ends_with(if f.venue == Venue::Lighter { "-v2-entry-l" } else { "-v2-entry-e" }));
    if let Some((op, phase)) = minimum {
        let (kind, attempt) = phase.split_once('-').unwrap_or_default();
        let add = kind == "add";
        let extra = &mut result.minimum;
        if op.is_empty() || !matches!(kind, "add" | "exit")
            || !attempt.parse::<u64>().is_ok_and(|n| n > 0)
            || s.fill_opening.get(&key) != Some(&add)
            || (forced.is_none() && !s.closed_lot_allocations.contains_key(op))
            || (extra.units != 0 && (extra.venue != Some(f.venue)
                || extra.operation != op || extra.emergency != forced.is_some()))
        {
            result.complete = false;
            return;
        }
        if add {
            if forced.is_some_and(|a| !a.is_empty())
                || (extra.units != 0 && extra.units.signum() != f.side.sign()) {
                result.complete = false;
                return;
            }
            extra.operation = op.to_owned();
            extra.venue = Some(f.venue);
            extra.emergency = forced.is_some();
            extra.units += f.units * f.side.sign();
            extra.cash += cash;
            return;
        }
        // An unfilled top-up may become unnecessary after prices recover.
        // Without an actual add, the exit must fit the original allocations.
        if extra.units != 0 && extra.units.signum() != -f.side.sign() {
            result.complete = false;
            return;
        }
    }
    if let Some(id) = ids.iter().find(|id| forced.is_none() && owns(&f.order_id, id)) {
        let b = &mut result.groups.get_mut(id).unwrap()[i];
        b.opening_units += f.units * f.side.sign();
        b.opening_cash += cash;
        let funding_before = b.remaining;
        b.fill(f.units * f.side.sign());
        if funding_before != b.remaining && let Some(history) = &mut result.history {
            // A partial opening can roll back excess units after a settlement.
            // Cumulative closed PnL first includes this released funding at the lot's first close.
            *history.repair_funding.entry(id.clone()).or_default() += funding_before - b.remaining;
        }
        return;
    }
    let unique=format!("emergency-fill:{:?}:{}",f.venue,f.id);
    if let Some((op, allocations)) = forced.map(|a|(&unique,a)).or_else(||s.closed_lot_allocations.iter().find(|(op, _)| owns(&f.order_id, op))) {
        let offset = used.entry((op.clone(), i)).or_default();
        let mut skip = *offset;
        let mut left = f.units;
        let mut cash_left = cash;
        for a in allocations {
            let available = a.units - skip.min(a.units);
            skip = (skip - a.units).max(0);
            let take = left.min(available);
            if take > 0 {
                let Some(buckets) = result.groups.get_mut(&a.lot_id) else {
                    result.complete = false;
                    return;
                };
                let b = &mut buckets[i];
                if b.units == 0 || b.units.signum() == f.side.sign() || take > b.units.abs() {
                    result.complete = false;
                }
                // The final allocation absorbs decimal division residue, preserving cash.
                let part = if take == left { cash_left }
                    else { cash * Decimal::from(take) / Decimal::from(f.units) };
                b.closing_units += take * f.side.sign();
                b.closing_cash += part;
                cash_left -= part;
                let funding_before = b.remaining;
                b.fill(take * f.side.sign());
                if result.minimum.venue == Some(f.venue) && result.minimum.units != 0 {
                    result.minimum.last_lot = Some(a.lot_id.clone());
                }
                if let Some(history) = &mut result.history {
                    let repair = history.repair_funding.remove(&a.lot_id).unwrap_or_default();
                    let p = history.portion(&a.lot_id, if forced.is_some() { "" } else { op });
                    p.units[i] += take;
                    p.cash += part + (funding_before - b.remaining) + repair;
                    p.completed_ms = p.completed_ms.max(f.time_ms);
                }
                left -= take;
            }
        }
        *offset += f.units - left;
        if left > 0 {
            // Original allocations are consumed first. Only the excess of
            // this same close (or its emergency takeover) offsets the top-up.
            let extra = &mut result.minimum;
            let takeover = extra.emergency && forced.is_some()
                && s.closed_lot_allocations.keys().any(|id| owns(&f.order_id, id));
            if extra.venue == Some(f.venue) && extra.units != 0 && (minimum.is_some() || takeover) {
                if extra.units.signum() != -f.side.sign() || left > extra.units.abs() {
                    result.complete = false;
                    return;
                }
                extra.units += left * f.side.sign();
                extra.cash += cash_left;
                if extra.units == 0 {
                    // The minimum bucket is cumulative across recoveries. Assign
                    // each completed bridge once, including its funding and fees.
                    let total = extra.cash + extra.funding;
                    let delta = total - extra.allocated;
                    extra.allocated = total;
                    let last_lot = extra.last_lot.take();
                    if let Some(lot) = &last_lot {
                        result.groups.get_mut(lot).unwrap()[i].minimum_net += delta;
                    }
                    if let Some(history) = &mut result.history {
                        // A final top-up retry can cross midnight after the original units
                        // sold. Keep the last allocation and its recovery in the same day.
                        if let Some(lot) = last_lot {
                            let p = history.portion(&lot, if extra.emergency { "" } else { &extra.operation });
                            p.cash += delta;
                            p.completed_ms = p.completed_ms.max(f.time_ms);
                        } else {
                            *history.days.entry(beijing_day(f.time_ms)).or_default() += delta;
                        }
                    }
                }
            } else {
                if forced.is_none() || minimum.is_some() { result.complete = false; }
                other[i].fill(left * f.side.sign());
            }
        }
    } else {
        other[i].fill(f.units * f.side.sign());
    }
}

fn closed_net_profit(s: &Snapshot, a: &Attribution) -> Option<Decimal> {
    if !a.complete { return None; }
    let mut closed: BTreeMap<&str, i64> = BTreeMap::new();
    for allocation in s.closed_lot_allocations.values().flatten() {
        if allocation.units <= 0 { return None; }
        let total = closed.entry(&allocation.lot_id).or_default();
        *total = total.checked_add(allocation.units)?;
    }
    // Old ledgers may count closed groups without retaining their allocation records.
    let complete_groups = closed.keys().filter(|id| !s.lots.iter().any(|l| l.id == **id)).count();
    if (complete_groups as u64) < s.closed_groups { return None; }
    let mut net = a.minimum.cash + a.minimum.funding;
    for (id, closed_units) in closed {
        let remaining = s.lots.iter().find(|l| l.id == id).map_or(0, |l| l.units);
        let original = remaining.checked_add(closed_units)?;
        let buckets = a.groups.get(id)?;
        if original <= 0 || buckets[0].opening_units != -buckets[1].opening_units {
            return None;
        }
        let mut opening_cash = Decimal::ZERO;
        for b in buckets {
            if b.opening_units.abs() != original
                || b.closing_units != -b.opening_units.signum() * closed_units {
                return None;
            }
            opening_cash += b.opening_cash;
            net += b.closing_cash + b.total - b.remaining;
        }
        // Allocate entry fees/repair costs by the actual quantity closed, not account average.
        net += opening_cash * Decimal::from(closed_units) / Decimal::from(original);
    }
    Some(net)
}

#[derive(PartialEq)]
struct CacheKey {
    records: usize,
    ids: usize,
    fills: usize,
    fill_sides: usize,
    emergency_allocations: usize,
    closes: usize,
    closed_groups: u64,
    lots: Vec<(String, i64)>,
    units: [i64; 2],
    funding: [Decimal; 2],
    unresolved: bool,
}

#[derive(Default)]
pub struct AccountingCache {
    key: Option<CacheKey>,
    attribution: Attribution,
    closed: Option<Decimal>,
    days: Option<BTreeMap<u64, Decimal>>,
    profitable_closes: Option<Arc<[Vec<u64>; 2]>>,
}
impl AccountingCache {
    pub fn report(&mut self, s: &Snapshot, books: &[Book; 2], now: u64) -> NetProfitAccounting {
        let key = CacheKey { records: s.funding_records.len(), ids: s.funding_ids.len(),
            fills: s.fills.len(), closes: s.closed_lot_allocations.len(), closed_groups: s.closed_groups,
            fill_sides: s.fill_opening.len(), emergency_allocations: s.emergency_fill_allocations.len(),
            lots: s.lots.iter().map(|l| (l.id.clone(), l.units)).collect(),
            units: s.positions.each_ref().map(|p| p.units),
            funding: s.positions.each_ref().map(|p| p.funding),
            unresolved: s.pending.is_some() || s.live_orphan.is_some() || super::emergency_exit::active(s) };
        if self.key.as_ref() != Some(&key) {
            self.attribution = attribute(s);
            self.closed = closed_net_profit(s, &self.attribution);
            let history = self.attribution.history.take();
            let summary = self.closed.and_then(|_| history?.by_day(&self.attribution.groups));
            (self.days, self.profitable_closes) = summary.map(|(days, exits)| (days, Arc::new(exits))).unzip();
            self.key = Some(key);
        }
        let a = &self.attribution;
        NetProfitAccounting {
            profitable_closes: self.profitable_closes.clone(),
            closed_net_profit: self.closed,
            daily_profit: self.days.as_ref().map(|days| DailyProfit::window(days, now)),
            settled_funding: s.positions.iter().map(|p| p.funding).sum(),
            funding_complete: a.complete,
            unallocated_funding: a.unallocated,
            lots: s.lots.iter().map(|lot| {
                let b = a.groups.get(&lot.id);
                let total = a.complete.then(|| b.map_or(Decimal::ZERO, |b| b.iter().map(|x| x.total).sum()));
                let remaining = a.complete.then(|| b.map_or(Decimal::ZERO, |b| b.iter().map(|x| x.remaining).sum()));
                let cost = remaining.and_then(|paid| strategy::trailing_exit::cost_per_unit(s, lot, books, paid));
                let breakeven_exit = cost.is_some_and(|c| c >= strategy::trailing_exit::FLOOR);
                let rebound = if breakeven_exit { None } else { strategy::trailing_exit::rebound_spread(s, lot) };
                let target = if s.config.moving_spread {
                    cost.map(|c| c.max(strategy::trailing_exit::FLOOR))
                } else {
                    (s.config.exit_policy == ExitPolicy::PerGroup).then(|| strategy::group_profit_target(&s.config, lot, now))
                };
                LotNetProfit { lot_id: lot.id.clone(), settled_funding: total, remaining_funding: remaining,
                    take_profit_contraction: target, exit_spread_ceiling: target.map(|t| lot.entry_spread - t),
                    breakeven_exit, trailing_rebound_spread: rebound,
                    group_loss_limit: s.group_stops.contains_key(&lot.id).then_some(strategy::group_stop::LIMIT),
                    estimated_exit_net: remaining.and_then(|funding| estimate_lot(s, lot, books, now, funding).ok()) }
            }).collect(),
        }
    }
}

fn estimate_lot(s: &Snapshot, lot: &Lot, books: &[Book; 2], now: u64, funding: Decimal) -> Result<Decimal> {
    let opening = lot.entry_net_spread.ok_or_else(|| anyhow::anyhow!("opening costs unavailable"))?;
    Ok(s.config.quantity(lot.units) * opening + funding + estimate_close_cash(s, lot, books, now)?)
}

pub(super) fn estimate_close_cash(s: &Snapshot, lot: &Lot, books: &[Book; 2], now: u64) -> Result<Decimal> {
    let mut net = Decimal::ZERO;
    for venue in [Venue::Lighter, Venue::Entropy] {
        let book = &books[venue.index()];
        book.validate(now, s.config.book_max_age_ms)?;
        let side = s.direction.side(venue, Action::Close);
        let (vwap, _) = book.vwap(side, lot.units)?;
        let price = vwap * (Decimal::ONE + Decimal::from(side.sign())
            * s.config.execution_slippage_bps / Decimal::from(10_000));
        let rate = if venue == Venue::Lighter { s.config.fee_lighter } else { s.config.fee_entropy };
        net -= s.config.quantity(lot.units) * price * (Decimal::from(side.sign()) + rate);
    }
    Ok(net)
}
