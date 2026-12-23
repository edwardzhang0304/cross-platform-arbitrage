//! The same stopped-ledger rule migration is used by both runtimes.
use super::*;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{fs::OpenOptions, path::Path};

/// Change only the approved grid/time-add and OPENAI entry guard. Account binding,
/// size, fees, exit policy, risk limits and every other setting are retained.
pub fn current_config(previous: &InventoryConfig) -> Result<InventoryConfig> {
    previous.validate()?;
    let mut next = previous.clone();
    if next.market == MarketPair::Openai { next.entry_slippage_bps = Some(Decimal::from(4)); next.moving_spread = next.exit_policy == ExitPolicy::PerGroup;
        if next.moving_spread { next.entry_confirmation_ms = Some(5_000); }
    }
    let rules = next.accumulation.as_mut().context("升级需要现有同价加仓策略配置")?;
    if next.grid == Decimal::from(5) && rules.quota_scope == TimeAddQuotaScope::GridStage
        && [1_800_000, 3_600_000, CURRENT_TIME_ADD_INTERVAL_MS].contains(&rules.interval_ms) {
        // Preserve smaller quotas and every held lot while migrating the schedule.
        rules.interval_ms = CURRENT_TIME_ADD_INTERVAL_MS;
        next.grid_spacing = GridSpacing::CappedDoubling;
        next.validate()?;
        return Ok(next);
    }
    ensure!([Decimal::from(2), Decimal::from(5)].contains(&next.grid)
        && [900_000, 3_600_000].contains(&rules.interval_ms)
        && rules.max_time_adds <= 5,
        "无法识别旧网格参数，需先核对配置，不能直接覆盖");
    next.grid = Decimal::from(5);
    next.grid_spacing = GridSpacing::CappedDoubling;
    rules.interval_ms = CURRENT_TIME_ADD_INTERVAL_MS;
    rules.max_time_adds = 5;
    rules.quota_scope = TimeAddQuotaScope::GridStage;
    next.validate()?;
    Ok(next)
}

pub fn migrate_snapshot(state: &mut Snapshot, desired: &InventoryConfig) -> Result<bool> {
    // Also makes an interrupted DB/config-file upgrade safe to retry.
    ensure!(current_config(&state.config)? == *desired, "新配置与原账本账户、标的或其他参数不一致");
    if state.config == *desired { return Ok(false); }
    ensure!(state.schema == 1 && state.status == Status::Stopped && state.paused
        && state.stop_requested && state.pending.is_none() && state.live_orphan.is_none()
        && state.loss_stop.is_none() && !state.close_requested && !state.stop_after_close,
        "请先在旧程序停止交易并完成双腿配平，再升级新规则");
    let held = state.paired_units();
    ensure!([Venue::Lighter, Venue::Entropy].into_iter().all(|v|
        state.positions[v.index()].units == state.direction.open_side(v).sign() * held),
        "原账本双腿数量与持仓组数不匹配，不能迁移");
    ensure!(state.time_adds_used <= 5 && state.armed.len() == desired.max_groups,
        "旧加仓计数或网格长度异常，不能迁移");
    // Map old fixed grid slots into the new cumulative schedule. Historical groups may
    // occupy one new slot; all of their IDs, sizes and actual fill prices stay.
    // Interval-only upgrades retain slot state; schedule upgrades merge consumed slots.
    if state.config.grid != desired.grid || state.config.grid_spacing != desired.grid_spacing {
        let level = |old: usize| -> Result<usize> {
            (0..desired.max_groups).rev().find(|n| desired.grid_offset(*n) <= state.config.grid_offset(old))
                .context("invalid migrated grid slot")
        };
        let mut armed = vec![true; desired.max_groups];
        for (old, ready) in state.armed.iter().enumerate() {
            if !ready { armed[level(old)?] = false; }
        }
        let mut lots = state.lots.clone();
        for lot in &mut lots {
            if lot.level < state.config.max_groups {
                lot.level = level(lot.level)?;
                armed[lot.level] = false;
            }
        }
        state.lots = lots;
        state.armed = armed;
    }
    if !state.lots.is_empty() {
        state.entry_high_water = state.entry_high_water.into_iter()
            .chain(state.last_open_completed.map(|(_, spread)| spread))
            .chain(state.lots.iter().map(|l| l.entry_spread)).max();
    } else { state.entry_high_water = None; }
    if !Snapshot::uses_time_slots(&state.config) && Snapshot::uses_time_slots(desired) {
        // Earlier round-wide counters cannot be attributed to a single grid stage.
        state.time_add_lot_ids = Some(Default::default());
    }
    state.config = desired.clone();
    state.deferred_rules_recovery = false;
    // Installing an update does not itself award extra same-price entries.
    // The next completed paired grid entry renews the stage quota normally.
    strategy::clear_decision_confirmation(state);
    strategy::clear_entry_confirmation(state);
    state.entry_attempts_remaining = Some(0);
    state.resume_after_recovery = false;
    let guard = if execution::dynamic_entry(desired) { "0.01% 至 0.05%".to_owned() }
        else { format!("{}%", desired.entry_slippage()/Decimal::from(100)) };
    state.reason = format!("已升级，开仓滑点 {guard}，网格间距5/10/20U后固定20U，同价至少4小时，每档上限{}组。逐组24小时止盈衰减。原持仓和计时保留，等待账户核对后启动",
        desired.accumulation.as_ref().unwrap().max_time_adds);
    if desired.moving_spread {
        state.reason = "已升级，4小时趋势、回落1U开仓、逐组移动止盈。原持仓与计时保留，等待账户核对后启动".into();
    }
    Ok(true)
}

/// No worker or network calls. State + migration event commit atomically.
/// Callers save the config file afterwards; retries accept an already migrated DB.
pub fn migrate_ledger(path: &Path, desired: &InventoryConfig) -> Result<bool> {
    Ok(matches!(prepare_ledger(path, desired, None)?, Preparation::Migrated))
}

/// Until a verified minimum-size incident is settled, open the same ledger
/// under the exact stored rules. Neither the config file nor lot levels change.
pub fn prepare_for_load(path: &Path, source: &InventoryConfig) -> Result<InventoryConfig> {
    let desired = current_config(source)?;
    match prepare_ledger(path, &desired, Some(source))? {
        Preparation::Deferred => Ok(source.clone()),
        Preparation::Migrated | Preparation::Unchanged => Ok(desired),
    }
}

enum Preparation { Unchanged, Migrated, Deferred }
const DEFERRED_CLOSE: &str = "rules_deferred_minimum_close_v1";

// Retries can change the repair request and its fills, never the original
// two legs or the lots whose exposure the account is allowed to reduce.
fn close_identity(state: &Snapshot, p: &Operation) -> serde_json::Value {
    serde_json::json!({
        "operation_id": p.id, "requested_units": p.requested_units, "direction": state.direction,
        "first": p.first, "hedge": p.hedge, "allocations": p.close_allocations, "lot": p.close_lot_id,
    })
}

// Before moving windows, a cold start itself covered the flat cooldown.
// When importing warm quotes, carry forward only a real recent final close,
// never a later zero-fill attempt or the time of installation.
fn legacy_flat_until(db: &Connection, state: &Snapshot, now: u64) -> Result<u64> {
    let cutoff = now.saturating_sub(moving::FLAT_WAIT);
    let mut flat = state.emergency_exit.as_ref().and_then(|p| p.completed_ms)
        .into_iter().chain(state.liquidation_protection.as_ref().and_then(|p| p.completed_ms))
        .filter(|ms| *ms > cutoff).max();
    if state.last_action_ms > cutoff && !state.closed_lot_allocations.is_empty() {
        let mut query = db.prepare("SELECT at_ms,body FROM events WHERE at_ms>?1
            AND kind IN ('operation_matched','minimum_close_reconciled') ORDER BY seq DESC")?;
        let mut rows = query.query([cutoff])?;
        while let Some(row) = rows.next()? {
            let Ok(body) = serde_json::from_str::<serde_json::Value>(&row.get::<_,String>(1)?) else { continue; };
            let Some(seq) = body["sequence"].as_u64() else { continue; };
            let key = format!("openai-{}-{seq}", state.instance_id);
            if body["groups"].as_u64() == Some(0) &&
                state.closed_lot_allocations.get(&key).is_some_and(|v| v.iter().any(|a| a.units > 0)) {
                flat = flat.max(Some(row.get(0)?));
                break;
            }
        }
    }
    Ok(flat.map_or(0, |t| t.saturating_add(moving::FLAT_WAIT)))
}

fn prepare_ledger(path: &Path, desired: &InventoryConfig, source: Option<&InventoryConfig>) -> Result<Preparation> {
    if !path.exists() { return Ok(Preparation::Unchanged); }
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(path.with_extension("lock"))?;
    lock.try_lock().context("旧程序仍占用账本，请先退出旧后台")?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA busy_timeout=5000;")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let body: Option<String> = tx.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0)).optional()?;
    let Some(body) = body else { return Ok(Preparation::Unchanged); };
    let mut state: Snapshot = serde_json::from_str(&body)?;
    if let Some(source) = source.filter(|_| state.config != *desired &&
        (state.pending.is_some() || state.deferred_rules_recovery)) {
        let protected_stop = state.deferred_rules_recovery && state.loss_stop.is_some()
            && state.stop_after_close && state.close_requested;
        ensure!(state.schema == 1 && state.config == *source && state.paused
            && (state.stop_requested || protected_stop),
            "接续旧平仓需要原配置和已停止接单的原账本，请先核对");
        if state.deferred_rules_recovery {
            // A retry can already be on the wire after a crash. Preserve its ID
            // and terminal flags so the execution worker can look it up first.
            let event: String = tx.query_row(
                "SELECT body FROM events WHERE kind=?1 ORDER BY seq DESC LIMIT 1",
                [DEFERRED_CLOSE], |row| row.get(0)).context("缺少旧平仓接续记录")?;
            let event: serde_json::Value = serde_json::from_str(&event)?;
            let id = event["operation_id"].as_str().context("旧平仓接续编号缺失")?;
            // A loss latch persists across power loss, including subsequent
            // reducing slices after the inherited close has been accounted.
            if state.loss_stop.is_some() && state.closed_lot_allocations.contains_key(id)
                && state.pending.as_ref().is_none_or(|p|p.action==Action::Close) {
                return Ok(Preparation::Deferred);
            }
            if let Some(p) = &state.pending {
                let initial=format!("{}-v2-repair",p.id);
                // A depth-only retry advances the counter without sending
                // anything, so only terminal requests may have earlier IDs.
                let owned_retry=|r:&OrderRequest| {
                    if r.id==initial {return p.repair_terminal;}
                    r.id.strip_prefix(&format!("{initial}-")).and_then(|n|n.parse::<u32>().ok())
                        .is_some_and(|n|n>0 && n<=p.repair_attempt && (p.repair_terminal || n==p.repair_attempt)
                            && r.id==format!("{initial}-{n}"))
                };
                ensure!(event == close_identity(&state, p) && p.action == Action::Close
                    && p.first_venue == Venue::Lighter && p.first_terminal && p.hedge_terminal
                    && p.first_filled == p.requested_units && p.hedge_filled == 0
                    && (0..=p.first_filled).contains(&p.repair_filled)
                    && p.align_close.is_none() && p.unwind_hedge.is_none() && p.entry_hedge_retry.is_none()
                    && p.repair.as_ref().map_or(p.repair_terminal && !p.recovery_wait_reason.is_empty(),
                        |r| r.venue == Venue::Entropy && r.reduce_only
                        && r.side == state.direction.side(Venue::Entropy, Action::Close)
                        && r.units > 0 && r.units <= p.requested_units && owned_retry(r)),
                    "未完成操作与原平仓接续记录不匹配");
                return Ok(Preparation::Deferred);
            }
            // A crash after settlement but before the operator acknowledged
            // the stop must not strand the account or silently enable entries.
            if state.closed_lot_allocations.contains_key(id)
                && matches!(state.status, Status::NeedsAttention | Status::Recovering) {
                return Ok(Preparation::Deferred);
            }
        } else {
            ensure!(execution::minimum_close_resume_eligible(&state),
                "请先在旧程序停止交易并完成双腿配平，再升级新规则");
            let p = state.pending.as_ref().context("缺少待接续的平仓操作")?;
            let event = close_identity(&state, p);
            state.deferred_rules_recovery = true;
            tx.execute("UPDATE state SET body=?1 WHERE id=1", [serde_json::to_string(&state)?])?;
            tx.execute("INSERT INTO events(at_ms,kind,body) VALUES(?1,?2,?3)",
                params![crate::domain::now_ms(), DEFERRED_CLOSE, event.to_string()])?;
            tx.commit()?;
            return Ok(Preparation::Deferred);
        }
    }
    let old_grid = state.config.grid;
    let old_spacing = state.config.grid_spacing;
    let old_interval = state.config.accumulation.as_ref().map(|r| r.interval_ms);
    let old_entry_slippage = state.config.entry_slippage();
    let legacy_flat = !state.config.moving_spread && desired.moving_spread && state.lots.is_empty();
    if !migrate_snapshot(&mut state, desired)? { return Ok(Preparation::Unchanged); }
    if legacy_flat {
        state.moving.flat_until_ms = state.moving.flat_until_ms.max(
            legacy_flat_until(&tx, &state, crate::domain::now_ms())?);
    }
    let after = serde_json::to_string(&state)?;
    tx.execute("UPDATE state SET body=?1 WHERE id=1", [&after])?;
    let event = serde_json::json!({"from_grid":old_grid,"to_grid":desired.grid,
        "from_grid_spacing":old_spacing,"to_grid_spacing":desired.grid_spacing,
        "moving_spread":desired.moving_spread,"profit_decay_ms":(!desired.moving_spread).then_some(strategy::PROFIT_DECAY_MS),"entry_high_water":state.entry_high_water,
        "from_entry_slippage_bps":old_entry_slippage,"to_entry_slippage_bps":desired.entry_slippage(),
        "from_interval_ms":old_interval,"to_interval_ms":CURRENT_TIME_ADD_INTERVAL_MS,
        "quota_scope":"grid_stage","time_adds_used":state.time_adds_used,
        "groups":state.lots.len(),"kept_positions":true});
    let kind = if desired.moving_spread { "rules_moving_spread_v1" } else { "rules_capped_grid_24h_v1" };
    tx.execute("INSERT INTO events(at_ms,kind,body) VALUES(?1,?2,?3)",
        params![crate::domain::now_ms(),kind,event.to_string()])?;
    tx.commit()?;
    Ok(Preparation::Migrated)
}
