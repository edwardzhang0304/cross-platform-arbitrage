//! On-demand diagnostic only. Read the durable journal and the deduplicated
//! fills in ONE SQLite snapshot. Never use Store::open (startup migrates state).
use crate::openai_inventory::{Fill, MarketPair, Side, Venue};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

#[cfg(test)]
mod tests;

// Keep these projections independent of the current snapshot ABI. In particular
// an old completed order must not be reinterpreted using today's execution policy.
#[derive(Deserialize)]
struct Ledger {
    config: Market,
    pending: Option<Identity>,
    fills: BTreeMap<String, Value>,
    #[serde(default)]
    fill_opening: BTreeMap<String, bool>,
}

#[derive(Deserialize)]
struct Market {
    #[serde(default)]
    market: MarketPair,
}

#[derive(Deserialize)]
struct Identity {
    id: String,
}

#[derive(Deserialize)]
struct Event {
    sequence: u64,
    pending: Option<JournalAction>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum JournalAction {
    Open(Operation),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Operation {
    id: String,
    requested_units: i64,
    first: Option<First>,
    // Not present on legacy sequential orders (including Lighter first).
    parallel_entry: Option<serde::de::IgnoredAny>,
    first_filled: i64,
    hedge_filled: i64,
    repair_filled: i64,
    #[serde(default)]
    unwind_hedge_filled: i64,
}

#[derive(Deserialize, PartialEq)]
struct First {
    id: String,
    venue: Venue,
    side: Side,
}

struct Entry {
    last: Operation,
    dispatched: bool,
    observed: bool,
    finished: bool,
    inconsistent: bool,
}

impl Entry {
    fn parallel(&self) -> bool {
        self.last.parallel_entry.is_some()
    }
}

// No recent-event cutoff. Keep only the latest cumulative counters for each
// operation. The terminal journal row has already cleared pending, but keeps
// the sequence assigned when that particular operation was reserved.
fn history(db: &Connection) -> Result<BTreeMap<u64, Entry>> {
    let mut stmt = db.prepare(
        "SELECT kind,body FROM events WHERE kind IN (
        'attempt_started','order_observed','timed_out_request_rechecked',
        'parallel_entry_started','parallel_entry_observed','minimum_entry_rollback_reconciled',
        'operation_empty','operation_matched','parallel_entry_reconciled') ORDER BY seq",
    )?;
    let mut rows = stmt.query([])?;
    let mut entries = BTreeMap::<u64, Entry>::new();
    while let Some(row) = rows.next()? {
        let kind = row.get_ref(0)?.as_str()?;
        let e: Event = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        let Some(p) = e.pending else {
            if let Some(entry) = entries.get_mut(&e.sequence) {
                let terminal = if entry.parallel() {
                    kind == "parallel_entry_reconciled"
                } else {
                    matches!(kind, "operation_empty" | "operation_matched")
                };
                entry.inconsistent |=
                    !terminal || (kind == "operation_empty" && entry.last.first_filled != 0);
                entry.finished |= terminal;
            }
            continue;
        };
        let JournalAction::Open(p) = p else {
            continue;
        };
        if p.first.is_none() {
            continue;
        }
        let parallel = p.parallel_entry.is_some();
        let start = kind
            == if parallel {
                "parallel_entry_started"
            } else {
                "attempt_started"
            };
        let observation = matches!(
            kind,
            "order_observed"
                | "timed_out_request_rechecked"
                | "parallel_entry_observed"
                | "minimum_entry_rollback_reconciled"
        );
        if let Some(entry) = entries.get_mut(&e.sequence) {
            entry.inconsistent |= entry.finished
                || entry.last.id != p.id
                || entry.last.requested_units != p.requested_units
                || entry.last.first != p.first
                || entry.parallel() != parallel;
            entry.last = p;
            entry.observed |= observation;
        } else {
            entries.insert(
                e.sequence,
                Entry {
                    last: p,
                    dispatched: start,
                    observed: observation,
                    finished: false,
                    inconsistent: false,
                },
            );
        }
    }
    Ok(entries)
}

#[derive(Default)]
struct Bucket {
    started: u64,
    pending: u64,
    incomplete: u64,
    unfilled: u64,
    samples: u64,
    paired: u64,
    partial: u64,
    completed_by_fill: u64,
    rollback: u64,
    loss: Decimal,
    unhedged_ms: u128,
}

impl Bucket {
    fn report(&self) -> Value {
        let n = Decimal::from(self.samples);
        let ratio = |x: Decimal, precision: usize| {
            x.checked_div(n)
                .map(|v| format!("{:.*}", precision, v.round_dp(precision as u32)))
        };
        let need = self.samples - self.paired;
        json!({
            "started":self.started, "pending":self.pending, "incomplete":self.incomplete,
            "unfilled":self.unfilled, "samples":self.samples, "first_pair_count":self.paired,
            "partial_pair_count":self.partial, "needs_completion_count":need,
            "completion_filled_count":self.completed_by_fill, "rollback_count":self.rollback,
            "first_pair_pct":ratio(Decimal::from(self.paired)*Decimal::ONE_HUNDRED,2),
            "needs_completion_pct":ratio(Decimal::from(need)*Decimal::ONE_HUNDRED,2),
            "mean_unhedged_ms":ratio(Decimal::from(self.unhedged_ms),2),
            "rollback_net_loss_u":(self.samples>0).then(||format!("{:.8}",self.loss.round_dp(8))),
            "rollback_loss_per_100_u":ratio(self.loss*Decimal::ONE_HUNDRED,8),
        })
    }
}

#[derive(Default)]
struct Leg {
    initial: i64,
    opened: i64,
    returned: i64,
    added: i64,
    exited: i64,
    opening_cost: Decimal,
    recovery_cost: Decimal,
}

fn numbered(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|n| n > 0)
}

impl Leg {
    // Costs use the actual buy/sell sign (fees are signed, including rebates).
    // A minimum-size bridge belongs entirely to recovery, never to the
    // original price or the count of successful completion orders.
    fn apply(&mut self, f: &Fill, suffix: &str, first: &First, parallel: bool) -> Option<()> {
        let primary = f.venue == first.venue;
        let side = if primary {
            first.side
        } else {
            first.side.opposite()
        };
        let is_initial = suffix == if primary { "first" } else { "hedge" };
        let complete = if parallel {
            suffix == "entry-complete"
        } else {
            !primary && numbered(suffix, "hedge-retry-")
        };
        let rollback = if primary { "repair" } else { "unwind-hedge" };
        let bridge = suffix.strip_prefix(if f.venue == Venue::Lighter {
            "entry-l-v2-min-"
        } else {
            "entry-e-v2-min-"
        });
        let value = MarketPair::Openai.quantity(f.units).checked_mul(f.price)?;
        let cost = value
            .checked_mul(Decimal::from(f.side.sign()))?
            .checked_add(f.fee)?;
        if is_initial || complete {
            if side != f.side {
                return None;
            }
            if is_initial {
                self.initial = self.initial.checked_add(f.units)?;
            }
            self.opened = self.opened.checked_add(f.units)?;
            self.opening_cost = self.opening_cost.checked_add(cost)?;
        } else {
            let add = parallel && bridge.is_some_and(|s| numbered(s, "add-"));
            if add {
                self.added = self.added.checked_add(f.units)?;
            } else if parallel && bridge.is_some_and(|s| numbered(s, "exit-")) {
                self.exited = self.exited.checked_add(f.units)?;
            } else if suffix == rollback || numbered(suffix, &format!("{rollback}-")) {
                self.returned = self.returned.checked_add(f.units)?;
            } else {
                return None;
            }
            if (side == f.side) != add {
                return None;
            }
            self.recovery_cost = self.recovery_cost.checked_add(cost)?;
        }
        Some(())
    }

    fn reconcile(&self, opened: i64, returned: i64) -> Option<Decimal> {
        let withdrawn = self.exited.checked_sub(self.added)?;
        if self.opened != opened
            || withdrawn < 0
            || self.returned.checked_add(withdrawn)? != returned
            || returned > opened
            || (self.added > 0 && withdrawn == 0)
        {
            return None;
        }
        if returned == 0 {
            return Some(Decimal::ZERO);
        }
        let allocated = self
            .opening_cost
            .checked_mul(Decimal::from(returned))?
            .checked_div(Decimal::from(opened))?;
        self.recovery_cost.checked_add(allocated)
    }
}

// Positive-duration intervals of unbalanced ACTUAL fills. Equal-time fills
// add zero duration. Waiting for an acknowledgement after balance is free.
fn measure(b: &mut Bucket, p: &Operation, fills: &[(String, Value)]) -> Option<()> {
    let first = p.first.as_ref()?;
    let parallel = p.parallel_entry.is_some();
    if p.requested_units <= 0
        || p.id.is_empty()
        || (first.id != format!("{}-v2-first", p.id) && first.id != p.id)
    {
        return None;
    }
    let mut legs = [Leg::default(), Leg::default()];
    let mut changes = BTreeMap::<u64, i128>::new();
    let mut seen = BTreeSet::new();
    for (suffix, raw) in fills {
        let f = Fill::deserialize(raw).ok()?;
        if f.units <= 0
            || f.price <= Decimal::ZERO
            || f.time_ms == 0
            || f.id.is_empty()
            || !seen.insert((f.venue.index(), f.id.clone()))
        {
            return None;
        }
        let name = if suffix.is_empty() {
            if f.venue == first.venue { "first" } else { "hedge" }
        } else {
            suffix.as_str()
        };
        legs[f.venue.index()].apply(&f, name, first, parallel)?;
        *changes.entry(f.time_ms).or_default() += i128::from(f.units) * i128::from(f.side.sign());
    }
    let a = &legs[first.venue.index()];
    let h = &legs[1 - first.venue.index()];
    let loss = a
        .reconcile(p.first_filled, p.repair_filled)?
        .checked_add(h.reconcile(p.hedge_filled, p.unwind_hedge_filled)?)?;
    if a.opened > p.requested_units
        || h.opened > p.requested_units
        || a.opened - p.repair_filled != h.opened - p.unwind_hedge_filled
    {
        return None;
    }
    if fills.is_empty() {
        b.unfilled += 1;
        return Some(());
    }
    let paired = a.initial > 0 && a.initial == h.initial;
    let completed = a.opened > a.initial || h.opened > h.initial;
    if (a.initial == 0 && h.initial == 0) || (paired && completed) {
        return None;
    }
    let (mut last, mut delta, mut elapsed) = (0, 0i128, 0u64);
    for (at, units) in changes {
        if delta != 0 {
            elapsed += at - last;
        }
        last = at;
        delta += units;
    }
    if delta != 0 {
        return None;
    }
    b.loss = b.loss.checked_add(loss)?;
    b.unhedged_ms += u128::from(elapsed);
    b.samples += 1;
    b.paired += u64::from(paired);
    b.partial += u64::from(paired && a.initial < p.requested_units);
    b.completed_by_fill += u64::from(completed);
    b.rollback += u64::from(p.repair_filled > 0 || p.unwind_hedge_filled > 0);
    Some(())
}

/// Export numeric aggregates only. No account identity, request IDs, prices,
/// raw event strings, trading settings or database paths leave the process.
pub fn read(path: &Path) -> Result<Value> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(750))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let tx = db.transaction()?;
    let body: String = tx.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))?;
    let entries = history(&tx)?;
    tx.commit()?;
    drop(db);
    let s: Ledger = serde_json::from_str(&body)?;
    ensure!(s.config.market == MarketPair::Openai, "expected OPENAI ledger");
    let mut groups = BTreeMap::<String, Vec<(String, Value)>>::new();
    let mut opening_ids = BTreeSet::new();
    for (key, f) in s.fills {
        let order = f["order_id"].as_str().context("missing fill linkage")?;
        let (op, suffix) = order.split_once("-v2-").unwrap_or((order, ""));
        if s.fill_opening.get(&key) == Some(&true)
            && matches!(suffix, "" | "first" | "hedge" | "entry-complete")
        {
            opening_ids.insert(op.to_owned());
        }
        groups
            .entry(op.to_owned())
            .or_default()
            .push((suffix.to_owned(), f));
    }
    let mut buckets = [Bucket::default(), Bucket::default()];
    let mut ids = BTreeSet::new();
    for entry in entries.values() {
        let p = &entry.last;
        ensure!(ids.insert(&p.id), "ambiguous operation identity");
        opening_ids.remove(&p.id);
        let b = &mut buckets[usize::from(entry.parallel())];
        b.started += 1;
        let pending = s.pending.as_ref().is_some_and(|v| v.id == p.id);
        if pending && !entry.finished {
            b.pending += 1;
            continue;
        }
        let rows = groups.remove(&p.id).unwrap_or_default();

        if pending
            || !entry.finished
            || !entry.dispatched
            || !entry.observed
            || entry.inconsistent
            || measure(b, p, &rows).is_none()
        {
            b.incomplete += 1;
        }
    }
    Ok(json!({"available":true,"sequential":buckets[0].report(),
        "parallel":buckets[1].report(),"unclassified":opening_ids.len()}))
}
