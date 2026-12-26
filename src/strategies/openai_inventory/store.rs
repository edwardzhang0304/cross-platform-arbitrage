use super::*;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    path::Path,
};

pub struct Store {
    db: Connection,
    _lock: Option<File>,
}

#[cfg(test)]
#[path = "quota_migration_tests.rs"]
mod quota_migration_tests;

/// rc46 did not record a separate cooldown after a drop. Only inspect the
/// journal if the last actual open proves a higher group has since closed.
/// Walk backwards to the final removal of a group above today's held maximum.
/// Later closes of cheaper groups, partial sales, and empty orders don't count.
fn legacy_rebase_ms(db: &Connection, s: &Snapshot) -> Option<u64> {
    let (opened, last) = s.last_open_completed?;
    let floor = s.remaining_time_floor()?;
    if s.time_add_rebased_ms.is_some() || last <= floor || s.last_action_ms <= opened
        || s.pending.is_some() || s.live_orphan.is_some() || s.status != Status::Stopped
        || !s.paused || !s.stop_requested {
        return None;
    }
    let find_drop = || -> Option<u64> {
        // Match non-empty closes by operation sequence as well as journal
        // order. A missing final event must not turn a partial sale into
        // the apparent completion time.
        let instance = format!("openai-{}-", s.instance_id);
        let mut expected: BTreeSet<u64> = s.closed_lot_allocations.iter()
            .filter(|(_, parts)| !parts.is_empty())
            .filter_map(|(id, _)| id.strip_prefix(&instance)?.parse().ok()).collect();
        let mut q = db.prepare("SELECT at_ms,body FROM events WHERE at_ms>?1 AND at_ms<=?2
            AND kind IN ('operation_matched','minimum_close_reconciled') ORDER BY seq DESC").ok()?;
        let mut rows = q.query(params![opened, s.last_action_ms]).ok()?;
        while let Some(row) = rows.next().ok()? {
            let at: u64 = row.get(0).ok()?;
            let event: serde_json::Value = serde_json::from_str(&row.get::<_, String>(1).ok()?).ok()?;
            let sequence = event["sequence"].as_u64()?;
            if sequence > *expected.last()? { continue; } // rolled-back entry
            if expected.pop_last()? != sequence { return None; }
            let closed = s.closed_lot_allocations.get(&format!("{instance}{sequence}"))?;
            for part in closed {
                if part.units <= 0 || s.lots.iter().any(|l| l.id == part.lot_id) { continue; }
                // Rebuild gross entry VWAPs, excluding repairs and reducing fills.
                let prefix = format!("{}-v2-", part.lot_id);
                let average = |v: Venue| {
                    let mut value = rust_decimal::Decimal::ZERO;
                    let mut units = 0_i64;
                    for f in s.fills.values().filter(|f| f.venue == v && f.side == s.direction.open_side(v)
                        && (f.order_id == part.lot_id || f.order_id.starts_with(&prefix))) {
                        units = units.checked_add(f.units)?;
                        value = value.checked_add(f.price.checked_mul(f.units.into())?)?;
                    }
                    value.checked_div(units.into())
                };
                let spread = (average(Venue::Entropy)? - average(Venue::Lighter)?)
                    * rust_decimal::Decimal::from(s.direction.sign());
                if spread > floor { return Some(at); }
            }
        }
        None
    };
    // Missing old evidence: the last settled operation bounds a proven
    // drop from above. Never start a fresh interval at install/restart.
    Some(find_drop().unwrap_or(s.last_action_ms))
}

/// Before slot recycling, the last N *completed* opens were exactly the N
/// timed additions since the last grid fill. A closed grid lot need not be
/// present in lots. Recover the opening order from immutable operation IDs,
/// never from surviving levels, reservation attempts, or the wall clock.
fn legacy_stage_owners(s: &Snapshot) -> Option<BTreeSet<String>> {
    let used = s.time_adds_used;
    let base = s.config.max_groups;
    if s.time_add_lot_ids.is_some() || !Snapshot::uses_time_slots(&s.config)
        || s.status != Status::Stopped || !s.paused || !s.stop_requested
        || s.pending.is_some() || s.live_orphan.is_some() || s.deferred_rules_recovery
        || s.close_requested || s.stop_after_close || s.loss_stop.is_some()
        || s.emergency_exit.as_ref().is_some_and(|e| e.completed_ms.is_none())
        || s.liquidation_protection.as_ref().is_some_and(|p| p.completed_ms.is_none())
        || used > s.config.accumulation.as_ref()?.max_time_adds {
        return None;
    }
    let held = s.lots.iter().try_fold(0_i64, |sum, l| {
        (l.units > 0 && l.units % s.config.common_step() == 0).then_some(())?;
        sum.checked_add(l.units)
    })?;
    for venue in [Venue::Lighter, Venue::Entropy] {
        if s.positions[venue.index()].units != s.direction.open_side(venue).sign() * held {
            return None;
        }
    }
    if used == 0 { return Some(BTreeSet::new()); }
    let last = s.last_open_completed?;
    if held == 0 || s.anchor.is_none() { return None; }
    let held_lots: BTreeMap<_, _> = s.lots.iter().map(|l| (l.id.as_str(), l)).collect();
    if held_lots.len() != s.lots.len() { return None; }
    // Very old closes may have no allocation history. No remaining timed
    // lots, or only the exact last timed fill, need no historical inference.
    let mut timed = s.lots.iter().filter(|l| l.level >= base);
    let Some(first) = timed.next() else { return Some(BTreeSet::new()); };
    if timed.next().is_none() && first.level == base + used - 1
        && (first.opened_ms, first.entry_spread) == last
        && s.lots.iter().all(|l| l.id == first.id || l.opened_ms < last.0) {
        return Some(BTreeSet::from([first.id.clone()]));
    }
    if s.closed_groups.checked_add(s.lots.len() as u64)? != s.opened_groups {
        return None;
    }
    let prefix = format!("openai-{}-", s.instance_id);
    let mut opens = BTreeMap::new();
    // Partial closes can repeat the same lot across many allocations. Count it
    // once, including when some quantity is still held.
    for id in held_lots.keys().copied().chain(s.closed_lot_allocations.values().flatten()
        .filter(|a| a.units > 0).map(|a| a.lot_id.as_str())) {
        let suffix = id.strip_prefix(&prefix)?;
        let seq: u64 = suffix.parse().ok()?;
        if seq == 0 || seq > s.sequence || seq.to_string() != suffix { return None; }
        opens.insert(seq, id);
    }
    if opens.len() as u64 != s.opened_groups || opens.len() <= used { return None; }
    let mut recent = opens.values().rev().copied();
    let mut owners = BTreeSet::new();
    for slot in (0..used).rev() {
        let id = recent.next()?;
        if let Some(lot) = held_lots.get(id) {
            if lot.level != base + slot
                || (slot == used - 1 && (lot.opened_ms, lot.entry_spread) != last) {
                return None;
            }
            owners.insert(id.to_owned());
        }
    }
    if held_lots.get(recent.next()?).is_some_and(|lot| lot.level >= base) {
        return None;
    }
    Some(owners)
}

#[cfg(test)]
mod market_notice_tests {
    use super::*;

    #[test]
    fn transport_history_persists_without_mutating_strategy_state_or_events() {
        let mut config=InventoryConfig::default();config.mode=Mode::Paper;
        let (store,_)=Store::offline_replay(&config).unwrap();
        let before:String=store.db.query_row("SELECT body FROM state",[],|r|r.get(0)).unwrap();
        let count:i64=store.db.query_row("SELECT COUNT(*) FROM events",[],|r|r.get(0)).unwrap();
        assert!(store.load_transport().unwrap()[1].history.is_empty());
        let mut health:[crate::crossvenue_a::MarketStreamHealth;2]=Default::default();
        health[1].incident(123,"ws_reconnect","websocket connect/TLS failed");
        store.save_transport(&health).unwrap();assert_eq!(store.load_transport().unwrap(),health);
        let after:String=store.db.query_row("SELECT body FROM state",[],|r|r.get(0)).unwrap();
        assert_eq!(before,after);
        assert_eq!(count,store.db.query_row("SELECT COUNT(*) FROM events",[],|r|r.get::<_,i64>(0)).unwrap());
    }
    #[test]
    fn observing_stale_quotes_only_updates_notification_tables() {
        let mut config = InventoryConfig::default(); config.mode = Mode::Paper;
        let (mut store, mut state) = Store::offline_replay(&config).unwrap();
        state.status = Status::Running;
        let original: String = store.db.query_row("SELECT body FROM state", [], |r| r.get(0)).unwrap();
        let events: i64 = store.db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        for at in (10_000..=70_000).step_by(1000) {
            store.observe_market(&state, &[Book::default(), Book::default()], at).unwrap();
        }
        let early: i64 = store.db.query_row("SELECT COUNT(*) FROM notification_outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(early, 0);
        for at in (71_000..=310_000).step_by(1000) {
            store.observe_market(&state, &[Book::default(), Book::default()], at).unwrap();
        }
        let after: String = store.db.query_row("SELECT body FROM state", [], |r| r.get(0)).unwrap();
        let after_events: i64 = store.db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        let notices: i64 = store.db.query_row("SELECT COUNT(*) FROM notification_outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(original, after); assert_eq!(events, after_events); assert_eq!(notices, 1);
    }
}
impl Store {
    /// Isolated, non-durable ledger used only by offline paper replays.
    #[cfg(test)]
    pub fn offline_replay(config: &InventoryConfig) -> Result<(Self, Snapshot)> {
        ensure!(config.mode == Mode::Paper, "offline replay requires paper mode");
        let state = Snapshot::new(config.clone())?;
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE state(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,at_ms INTEGER NOT NULL,kind TEXT NOT NULL,body TEXT NOT NULL);
            CREATE TABLE commands(id TEXT PRIMARY KEY,command TEXT NOT NULL,result TEXT NOT NULL);")?;
        db.execute_batch(alerts::SCHEMA)?;
        let mut store = Self { db, _lock: None };
        store.commit(&state, 0, "offline_replay_created")?;
        Ok((store, state))
    }
    /// Export a completed offline ledger; never replaces a running ledger.
    #[cfg(test)]
    pub fn export_replay(&self, path: &Path) -> Result<()> {
        ensure!(self._lock.is_none() && !path.exists(), "replay export requires a new path and an offline ledger");
        self.db.execute("VACUUM INTO ?1", [path.to_str().context("invalid export path")?])?;
        Ok(())
    }
    pub fn open(path: &Path, config: &InventoryConfig) -> Result<(Self, Snapshot)> {
        Self::open_inner(path, config, false)
    }
    pub fn open_with_live_limit_upgrade(path: &Path, config: &InventoryConfig) -> Result<(Self, Snapshot)> {
        Self::open_inner(path, config, true)
    }
    fn open_inner(path: &Path, config: &InventoryConfig, upgrade: bool) -> Result<(Self, Snapshot)> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .context("another inventory process owns this database")?;
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA busy_timeout=5000;
            CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY AUTOINCREMENT,at_ms INTEGER NOT NULL,kind TEXT NOT NULL,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS commands(id TEXT PRIMARY KEY,command TEXT NOT NULL,result TEXT NOT NULL);")?;
        db.execute_batch(alerts::SCHEMA)?;
        let body: Option<String> = db
            .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let mut state = if let Some(body) = body {
            let mut s: Snapshot = serde_json::from_str(&body)?;
            if upgrade && s.config != *config {
                config.validate_live_limit_upgrade(&s.config)?;
                ensure!(s.schema == 1 && s.paused && s.stop_requested
                    && s.status == Status::Stopped && s.pending.is_none()
                    && s.live_orphan.is_none() && s.loss_stop.is_none()
                    && !s.close_requested && !s.stop_after_close && s.time_adds_used == 0,
                    "live limit upgrade requires stopped inventory without unresolved operations or risk locks");
                ensure!(s.lots.iter().all(|lot| lot.level < s.config.max_groups),
                    "cannot remap existing time-add inventory");
                s.armed.resize(config.max_groups, true);
                s.config = config.clone();
                // Restart still requires explicit activation after account reconciliation.
                s.entry_attempts_remaining = Some(0);
            }
            ensure!(
                s.schema == 1 && s.config == *config,
                "database configuration/mode differs; use original configuration and database"
            );
            s
        } else {
            Snapshot::new(config.clone())?
        };
        ensure!(state.direction == Direction::LighterLong || config.direction_policy == DirectionPolicy::Both,
            "reverse inventory requires bidirectional configuration");
        // Persist together in the ordinary loaded transaction. If the old
        // history is incomplete, keep its original quota until a proven reset.
        if let Some(owners) = legacy_stage_owners(&state) {
            state.time_adds_used = owners.len();
            state.time_add_lot_ids = Some(owners);
        }
        if let Some(at) = legacy_rebase_ms(&db, &state) {
            state.time_add_rebased_ms = Some(at);
        }
        if !state.mean_initialized
            && state.last_sample_ms > 0
            && strategy::sampling_progress(&state, state.last_sample_ms).ready
        {
            state.mean_initialized = true;
        }
        if state.mean_initialized
            && state.continuity_mean.is_none()
            && state.last_sample_ms > 0
            && strategy::sampling_progress(&state, state.last_sample_ms).ready
        {
            state.continuity_mean = strategy::reference_mean(&state, state.last_sample_ms)
                .map(|m| (state.last_sample_ms, m));
        }
        state.resume_after_recovery =
            !matches!(state.status, Status::Stopped | Status::NeedsAttention);
        if state.resume_after_recovery || state.pending.is_some() || !state.lots.is_empty() {
            state.status = Status::Recovering;
        }
        if state.live_orphan.is_some() {
            state.status = Status::NeedsAttention;
            state.paused = true;
            state.stop_requested = true;
            state.resume_after_recovery = false;
        }
        let mut out = Self { db, _lock: Some(lock) };
        if state.config.decision_ms.is_some() {
            strategy::clear_decision_confirmation(&mut state);
        }
        out.commit(&state, 0, "loaded")?;
        Ok((out, state))
    }
    pub fn commit(&mut self, s: &Snapshot, at: u64, kind: &str) -> Result<()> {
        self.commit_timed(s, at, kind, None)
    }
    pub(crate) fn commit_timed(&mut self, s: &Snapshot, at: u64, kind: &str, timing: Option<&EntryTiming>) -> Result<()> {
        self.commit_inner(s, at, kind, timing)
            .context("inventory persistence failure")
    }
    fn commit_inner(&mut self, s: &Snapshot, at: u64, kind: &str, timing: Option<&EntryTiming>) -> Result<()> {
        let body = serde_json::to_string(s)?;
        let tx = self.db.transaction()?;
        tx.execute("INSERT INTO state(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body",[&body])?;
        // Full durable state in one row; compact event log avoids duplicating long fill/sample histories.
        if kind != "sample" {
            let mut event = serde_json::json!({"status":s.status,"sequence":s.sequence,"pending":s.pending,"reason":s.reason,"groups":s.lots.len()});
            if let Some(t) = timing {
                event["entry_timing"] = serde_json::to_value(t)?;
            }
            tx.execute(
                "INSERT INTO events(at_ms,kind,body) VALUES(?1,?2,?3)",
                params![at, kind, event.to_string()],
            )?;
        }
        alerts::observe(&tx,s,at)?;
        tx.commit()?;
        Ok(())
    }
    pub fn load_transport(&self) -> Result<[crate::crossvenue_a::MarketStreamHealth;2]> {
        self.db.execute_batch("CREATE TABLE IF NOT EXISTS market_transport_state(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);")?;
        let body: Option<String>=self.db.query_row("SELECT body FROM market_transport_state WHERE id=1",[],|r|r.get(0)).optional()?;
        // Previous-session timing is diagnostic history, never live quote evidence.
        Ok(body.and_then(|b|serde_json::from_str(&b).ok()).unwrap_or_default())
    }
    pub fn save_transport(&self, health: &[crate::crossvenue_a::MarketStreamHealth;2]) -> Result<()> {
        self.db.execute_batch("CREATE TABLE IF NOT EXISTS market_transport_state(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);")?;
        self.db.execute("INSERT INTO market_transport_state(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body",[serde_json::to_string(health)?])?;
        Ok(())
    }
    pub fn command_seen(&self, id: &str, command: &str) -> Result<bool> {
        let existing: Option<String> = self
            .db
            .query_row("SELECT command FROM commands WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(x) = existing {
            ensure!(x == command, "command id collision");
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Notification-only transaction; no position, execution or event-log edits.
    pub fn observe_market(&mut self, s: &Snapshot, books: &[Book; 2], at: u64) -> Result<()> {
        let tx = self.db.transaction()?;
        alerts::observe_market(&tx, s, books, at)?;
        tx.commit()?;
        Ok(())
    }
    pub fn command(&mut self, s: &Snapshot, id: &str, command: &str, at: u64) -> Result<()> {
        self.command_inner(s, id, command, at, None)
            .context("inventory persistence failure")
    }
    pub(super) fn command_with_evidence(&mut self, s: &Snapshot, id: &str, command: &str, at: u64, evidence: serde_json::Value) -> Result<()> {
        self.command_inner(s, id, command, at, Some(evidence))
            .context("inventory persistence failure")
    }
    fn command_inner(&mut self, s: &Snapshot, id: &str, command: &str, at: u64, evidence: Option<serde_json::Value>) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO commands VALUES(?1,?2,'accepted')",
            params![id, command],
        )?;
        tx.execute(
            "UPDATE state SET body=?1 WHERE id=1",
            [serde_json::to_string(s)?],
        )?;
        tx.execute(
            "INSERT INTO events(at_ms,kind,body) VALUES(?1,'command',?2)",
            params![
                at,
                serde_json::json!({"id":id,"command":command,"evidence":evidence}).to_string()
            ],
        )?;
        alerts::observe(&tx,s,at)?;
        tx.commit()?;
        Ok(())
    }
}
