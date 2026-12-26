//! Production venue adapters. Constructed only by the live-enabled control-plane bootstrap.
use super::{
    venue::{BoxFuture, EntryStep, VenueBackend, timed_entry_step},
    *,
};
use crate::{
    hyperliquid,
    lighter::{
        LighterClient, LighterEnvironment, LighterExactBaseOrderRequest, LighterMarket,
        LighterOrderKind, LighterSide, build_exact_base_order_plan_with_reference,
        build_exact_base_close_plan_with_reference,
    },
    lighter_reconcile::{LighterAccountObservation, LighterOrderObservation, LighterRemoteOrderState, parse_rest_orders},
    lighter_runtime::{
        LIGHTER_NONCE_LOCK_DIR, LighterApiCredential, LighterNonceOwner, LighterNonceProcessGuard,
    },
    secrets::{ApiWalletSecret, LighterApiKeySecret},
    ws_post::WsPostClient,
};
use anyhow::{Context, Result, ensure};
use super::bootstrap_diagnostics::{checked as bootstrap_checked, validate_entropy_metadata};
use ethers::signers::{LocalWallet, Signer};
use hyperliquid_rust_sdk::{ClientLimit, ClientOrder, ClientOrderRequest, ExchangeClient};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    path::Path,
    str::FromStr,
    sync::Arc,
};

fn decimal(v: &Value) -> Result<Decimal> {
    Decimal::from_str(
        v.as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string())
            .as_str(),
    )
    .context("missing/invalid decimal field")
}
fn integer(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}
/// Account reads remain available with a bad clock; signing requires fresh server time.
fn verify_submission_clock(evidence: Option<(u64, u64, u64)>, now: u64) -> Result<()> {
    let (sent, server, received) = evidence.context("missing exchange clock evidence; sync system time before trading")?;
    ensure!(sent > 0 && server > 0 && received >= sent && received - sent <= 5_000
        && server >= sent.saturating_sub(5_000) && server <= received.saturating_add(5_000)
        && now >= received && now - received <= 15_000,
        "system clock differs from exchange or time evidence is stale; sync system time before trading");
    Ok(())
}

fn lighter_account_equity(account: &Value) -> Result<Decimal> {
    // REST collateral excludes margin allocated to isolated positions. Use the
    // venue's total valuation instead of reconstructing equity from collateral.
    // The WebSocket adapter maps user_stats.portfolio_value to `equity`.
    if let Some(total) = account.get("total_asset_value") {
        return decimal(total).context("invalid Lighter total_asset_value");
    }
    decimal(account.get("equity").context("missing Lighter account equity")?)
        .context("invalid Lighter portfolio value")
}
fn lighter_margin_fraction(v: &Value) -> Result<Decimal> {
    let reported = decimal(v)?;
    ensure!(reported > Decimal::ZERO, "missing leverage evidence");
    // Lighter deployments have returned IMR as a fraction (0.3334), a
    // percentage (33.34), and basis points (3334). Normalize all documented
    // wire representations before deriving leverage.
    let fraction = if reported <= Decimal::ONE {
        reported
    } else if reported <= Decimal::from(100) {
        reported / Decimal::from(100)
    } else {
        ensure!(reported <= Decimal::from(10_000), "invalid margin fraction");
        reported / Decimal::from(10_000)
    };
    ensure!(
        fraction > Decimal::ZERO && fraction <= Decimal::ONE,
        "invalid margin fraction"
    );
    Ok(fraction)
}
fn lighter_leverage(v: &Value) -> Result<u32> {
    (Decimal::ONE / lighter_margin_fraction(v)?)
        .round()
        .to_u32()
        .context("leverage overflow")
}

// user_stats collateral includes isolated allocations; REST account collateral
// excludes them. Normalize at the adapter boundary, across ALL positions (also
// zero-size rows retaining margin), before the shared first-leg admission gate.
// Missing or incoherent cash evidence disables entries, not position reads or exits.
fn lighter_stream_account(frame:&Value, stats:&Value)->Result<Value> {
    let positions=frame["positions"].as_object().context("missing position snapshot")?
        .values().cloned().collect::<Vec<_>>();
    let cash=(|| -> Result<Decimal> {
        let total=decimal(&stats["stats"]["collateral"])?;
        let mut allocated=Decimal::ZERO;
        let mut pnl=Decimal::ZERO;
        for p in &positions {
            let q=decimal(&p["position"])?;
            let margin=decimal(&p["allocated_margin"])?;
            ensure!(margin>=Decimal::ZERO,"negative isolated allocation");
            match integer(&p["margin_mode"]) {
                Some(1)=>allocated+=margin,
                Some(0) if q.is_zero() && margin.is_zero()=>{},
                _=>anyhow::bail!("unsupported cross or unknown margin evidence"),
            }
            pnl+=decimal(&p["unrealized_pnl"])?;
        }
        // Channels update independently. Do not spend an inconsistent combined
        // snapshot; tolerate only the per-row USDC display rounding.
        let equity=decimal(&stats["stats"]["portfolio_value"])?;
        let rounding=Decimal::new(1,5)*Decimal::from(positions.len().max(1));
        ensure!((equity-total-pnl).abs()<=rounding,"inconsistent account stream valuation");
        Ok((total-allocated).max(Decimal::ZERO))
    })().ok();
    Ok(json!({"positions":positions,"available_balance":stats["stats"]["available_balance"],
        "equity":stats["stats"]["portfolio_value"],"collateral":cash.map(|v|v.to_string())}))
}

fn lighter_entry_margin(a:&Value,p:Option<&Value>)->entry_margin::EntryMarginEvidence {
    let positions=a["positions"].as_array();
    // Account collateral is separate from isolated allocated margin and PnL.
    // For mixed cross positions we cannot reconstruct their initial requirement
    // from the simplified stream; retain unknown rather than spending it.
    let isolated_only=positions.is_some_and(|ps|ps.iter().all(|p|
        decimal(&p["position"]).is_ok_and(|q|q.is_zero() || integer(&p["margin_mode"])==Some(1))));
    let value=|key:&str|p.and_then(|p|decimal(&p[key]).ok());
    let position=value("position").map(|q|q.abs());
    let position_value=value("position_value").map(|v|v.abs());
    entry_margin::EntryMarginEvidence {
        reported_available:decimal(&a["available_balance"]).ok(),
        collateral:decimal(&a["collateral"]).ok(),
        allocated_margin:value("allocated_margin"),
        unrealized_pnl:value("unrealized_pnl"),
        position_value,
        initial_margin_fraction:p.and_then(|p|lighter_margin_fraction(&p["initial_margin_fraction"]).ok()),
        mark_price:position.zip(position_value).and_then(|(q,v)|(q>Decimal::ZERO && v>Decimal::ZERO).then(||v/q)),
        isolated_only,
    }
}

/// In unified account mode USDC collateral lives in spot state; the io DEX
/// clearinghouse summary is not the unified balance, including while a position
/// has nonzero isolated margin. Active asset data caps the
/// spendable amount after venue-level risk checks, so use the smaller value.
fn entropy_collateral(
    abstraction: &str,
    dex_equity: Decimal,
    dex_margin_used: Decimal,
    spot: &hyperliquid::SpotClearinghouseState,
    active: &Value,
) -> Result<(Decimal, Decimal)> {
    let available = active["availableToTrade"].as_array()
        .context("missing io:OAI availableToTrade")?;
    ensure!(available.len() == 2, "invalid io:OAI availableToTrade");
    let venue_available = available.iter()
        .map(decimal)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .min()
        .context("missing io:OAI trade capacity")?;
    ensure!(venue_available >= Decimal::ZERO, "negative io:OAI trade capacity");
    match abstraction {
        "unifiedAccount" => {},
        "disabled" | "default" | "dexAbstraction" =>
            return Ok((dex_equity, (dex_equity - dex_margin_used).min(venue_available))),
        _ => anyhow::bail!("unsupported account abstraction mode for collateral"),
    }
    ensure!(spot.balances.iter().all(|b| !b.coin.is_empty()), "invalid unified balance identity");
    let usdc: Vec<_> = spot.balances.iter().filter(|balance| balance.coin == "USDC").collect();
    ensure!(usdc.len() <= 1, "duplicate unified USDC balance");
    let Some(usdc) = usdc.first() else {
        // A valid empty balance array after withdrawal is zero, not a failed
        // read. Missing/malformed responses fail deserialization upstream.
        ensure!(dex_equity.is_zero() && dex_margin_used.is_zero()
            && available.iter().all(|v|decimal(v).is_ok_and(|d|d.is_zero())),
            "missing unified USDC balance conflicts with account capacity");
        return Ok((Decimal::ZERO, Decimal::ZERO));
    };
    let total = Decimal::from_str(&usdc.total)?;
    let hold = Decimal::from_str(&usdc.hold)?;
    ensure!(total >= Decimal::ZERO && hold >= Decimal::ZERO && hold <= total,
        "invalid unified USDC balance or hold");
    Ok((total, (total - hold).min(venue_available)))
}
fn timestamp(v: &Value) -> Result<u64> {
    let t = integer(v).context("missing exchange timestamp")?;
    ensure!(t > 0, "invalid timestamp");
    Ok(if t >= 100_000_000_000_000_000 {
        t as u64 / 1_000_000
    } else if t >= 10_000_000_000_000 {
        t as u64 / 1000
    } else if t < 100_000_000_000 {
        t as u64 * 1000
    } else {
        t as u64
    })
}
fn id(r: &OrderRequest) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, r.id.as_bytes())
}
fn client_id(r: &OrderRequest) -> i64 {
    let bytes = *id(r).as_bytes();
    let bits = if r.id.contains("-v2-") { 31 } else { 48 };
    ((u64::from_le_bytes(bytes[..8].try_into().unwrap()) & ((1u64 << bits) - 1)).max(1)) as i64
}

struct BoundLighterOrder {
    observation: LighterOrderObservation,
    order_index: i64,
    created_ms: u64,
    filled_units: i64,
}

/// A short client ID alone cannot authenticate a historical fill. Bind the
/// exchange order ID, owner, market, side, quantity, limit and reduction flag.
fn bound_lighter_order(page: &Value, config: &InventoryConfig, account: i64,
    r: &OrderRequest) -> Result<Option<BoundLighterOrder>> {
    let rows = page["orders"].as_array().context("missing RH orders array")?;
    let matches: Vec<_> = rows.iter().filter(|row|
        integer(&row["client_order_index"]).or_else(|| integer(&row["client_order_id"])) == Some(client_id(r))).collect();
    ensure!(matches.len() <= 1, "ambiguous RH client order identity");
    let Some(row) = matches.first() else { return Ok(None); };
    ensure!(integer(&row["owner_account_index"]) == Some(account)
        && integer(&row["market_index"]).or_else(|| integer(&row["market_id"])) == Some(config.market.lighter_market_id().into())
        && row["is_ask"].as_bool() == Some(r.side == Side::Sell)
        && row["reduce_only"].as_bool() == Some(r.reduce_only)
        && config.units(decimal(&row["initial_base_amount"])?)? == r.units,
        "RH order identity mismatch");
    let scale = Decimal::from(10u64.pow(config.market.lighter_price_decimals()));
    let price = if r.side == Side::Buy { (r.limit * scale).floor() / scale }
        else { (r.limit * scale).ceil() / scale };
    ensure!(decimal(&row["price"])? == price, "RH order limit mismatch");
    let created_ms = r.verified_exchange_created(timestamp(&row["created_at"])?)?;
    let order_index = integer(&row["order_index"]).or_else(|| integer(&row["order_id"]))
        .filter(|id| *id > 0).context("missing RH exchange order identity")?;
    let filled_units = config.units(decimal(&row["filled_base_amount"])?)?;
    let remaining = config.units(decimal(&row["remaining_base_amount"])?)?;
    ensure!(filled_units >= 0 && filled_units <= r.units && remaining >= 0 && remaining <= r.units - filled_units,
        "RH order quantity mismatch");
    let parsed = inventory_orders(&json!({"orders":[row]}))?;
    let LighterAccountObservation::Order(observation) = parsed.into_iter().next().context("missing RH order")?
        else { anyhow::bail!("invalid RH order evidence"); };
    Ok(Some(BoundLighterOrder { observation, order_index, created_ms, filled_units }))
}

fn lighter_entry_rejection(status:&str)->Option<entry_margin::EntryRejection> {
    match status {
        "canceled-margin-not-allowed" => Some(entry_margin::EntryRejection::MarginNotAllowed),
        "canceled-invalid-balance" => Some(entry_margin::EntryRejection::InvalidBalance),
        _ => None,
    }
}
fn lighter_order_summary(order: &BoundLighterOrder, r: &OrderRequest) -> String {
    format!("authenticated RH order; status: {}; requested_units={}; filled_units={}; limit={}; reduce_only={}",
        crate::crossvenue_a::safe_transport_error(&order.observation.venue_status).replace(['-', '_'], " "),
        r.units, order.filled_units, r.limit, r.reduce_only)
}

fn lighter_exact_request(config: &InventoryConfig, r: &OrderRequest) -> LighterExactBaseOrderRequest {
    LighterExactBaseOrderRequest {
        symbol: config.market.lighter_symbol().into(),
        side: if r.side == Side::Buy { LighterSide::Buy } else { LighterSide::Sell },
        base_amount: r.units,
        size_decimals: config.market.quantity_decimals(),
        kind: LighterOrderKind::Market, limit_price: None, reduce_only: r.reduce_only,
        max_slippage_bps: 0., client_order_index: client_id(r),
    }
}

/// RH order history can contain transaction_time=0 while updated_at and
/// created_at are Unix seconds. Normalize a positive fallback before using
/// the shared order parser; never substitute the local receipt time.
fn inventory_orders(value: &Value) -> Result<Vec<LighterAccountObservation>> {
    let mut normalized = value.clone();
    for row in normalized["orders"]
        .as_array_mut()
        .context("missing RH orders array")?
    {
        let time = ["transaction_time", "updated_at", "timestamp", "created_at"]
            .into_iter()
            .filter_map(|key| row.get(key))
            .find(|v| integer(v).is_some_and(|t| t > 0));
        let at = timestamp(time.context("RH order has no positive exchange timestamp")?)?;
        row["transaction_time"] = json!(at);
    }
    parse_rest_orders(&normalized)
}
fn rejected(reason: impl ToString) -> OrderResult {
    OrderResult {
        rejection: None, exchange_created_ms: None,
        terminal: true,
        fills: vec![],
        reason: reason.to_string(),
    }
}

pub fn signer_guard(private_key: &str) -> Result<File> {
    let wallet: LocalWallet = private_key.parse().context("invalid Hyperliquid signer")?;
    #[cfg(not(test))]
    let root = Path::new(".codex-longrun/hyperliquid-nonce-locks").to_path_buf();
    // Independent test fixtures reuse the same public test wallet; each test still enforces ownership.
    #[cfg(test)]
    let root = std::env::temp_dir().join(format!(
        "hyperliquid-nonce-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&root)?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(format!("{:x}.lock", wallet.address())))?;
    f.try_lock()
        .context("Hyperliquid signer is owned by another account worker")?;
    Ok(f)
}

pub async fn bootstrap(
    config: &InventoryConfig,
    lighter: LighterApiKeySecret,
    entropy: ApiWalletSecret,
    process_dry_run: bool,
) -> Result<[Box<dyn VenueBackend>; 2]> {
    ensure!(
        cfg!(feature = "openai-inventory-live") && !process_dry_run && config.mode == Mode::Live,
        "inventory live build/runtime gate closed"
    );
    build_backends(config, lighter, entropy).await
}

/// Read-only account/metadata/authentication checks. Never invokes prepare, submit, or leverage changes.
pub async fn read_only_preflight(
    config: &InventoryConfig,
    lighter: LighterApiKeySecret,
    entropy: ApiWalletSecret,
) -> Result<[AccountEvidence; 2]> {
    let [mut l, mut e] = build_backends(config, lighter, entropy).await?;
    let (l, e) = tokio::join!(l.account(), e.account());
    let accounts=[bootstrap_checked(l,"lighter_account_read","Lighter 账户、持仓或授权读取失败")?,
        bootstrap_checked(e,"entropy_account_read","Entropy 账户、持仓或授权读取失败")?];
    validate_preflight_settings(&accounts,config.leverage)?;
    Ok(accounts)
}
fn validate_preflight_settings(accounts:&[AccountEvidence;2],leverage:u32)->Result<()> {
    bootstrap_checked(require_isolated_setting(&accounts[0],leverage),
        "lighter_account_setting","Lighter 账户未确认逐仓及配置杠杆，请核对平台设置")?;
    bootstrap_checked(require_isolated_setting(&accounts[1],leverage),
        "entropy_account_setting","Entropy 账户未确认逐仓及配置杠杆，请核对平台设置")
}
async fn build_backends(
    config: &InventoryConfig,
    lighter: LighterApiKeySecret,
    entropy: ApiWalletSecret,
) -> Result<[Box<dyn VenueBackend>; 2]> {
    config.validate()?;
    config.validate_live_identity()?;
    ensure!(
        lighter.account_id == config.lighter_account
            && entropy.account_id == config.entropy_account,
        "Vault account mismatch"
    );
    ensure!(Some(lighter.account_index) == config.lighter_account_index,
        "Lighter credential account index mismatch");
    let client = bootstrap_checked(LighterClient::official(LighterEnvironment::Robinhood),
        "lighter_client", "Lighter 连接初始化失败")?;
    bootstrap_checked(async {
        if let Some(address)=&config.lighter_address {
            ensure!(client.account_by_index(lighter.account_index).await?.l1_address.eq_ignore_ascii_case(address),
                "RH account belongs to a different master address");
        }
        Ok(())
    }.await,"lighter_account_binding","Lighter 主账户绑定核验失败")?;
    let market = bootstrap_checked(async {
        let market=client.market_by_symbol(config.market.lighter_symbol()).await?;
        config.market.validate_lighter(&market)?;
        ensure!(Decimal::from_str(&market.taker_fee)?.is_zero() && config.fee_lighter.is_zero(),
            "Lighter fee contract changed");
        Ok(market)
    }.await,"lighter_contract","Lighter 合约名称、精度、最小数量或费率核验失败")?;
    let credential = Arc::new(bootstrap_checked(LighterApiCredential::from_hex(
        lighter.account_index, lighter.api_key_index, &lighter.private_key),
        "lighter_api_credential","Lighter API 凭据格式校验失败")?);
    let guard = bootstrap_checked(LighterNonceProcessGuard::acquire(
        Path::new(LIGHTER_NONCE_LOCK_DIR), lighter.account_index, lighter.api_key_index),
        "lighter_signer_lock","Lighter API 签名锁不可用，请检查其他账户占用或目录权限")?;
    bootstrap_checked(async {
        credential.verify_registered_public_key(
            &client.api_key(lighter.account_index,lighter.api_key_index).await?.public_key)
    }.await,"lighter_api_registration","Lighter API 注册公钥核验失败")?;
    let nonce = bootstrap_checked(async {
        LighterNonceOwner::from_venue(lighter.account_index,lighter.api_key_index,
            client.next_nonce(lighter.account_index,lighter.api_key_index).await?)
    }.await,"lighter_nonce","Lighter API 订单序号读取失败")?;
    let hlguard = bootstrap_checked(signer_guard(&entropy.private_key),
        "entropy_signer_lock","Entropy API 签名锁不可用，请检查其他账户占用或目录权限")?;
    bootstrap_checked(verify_entropy_fee_contract(config).await,
        "entropy_fee_contract","Entropy 合约费率或增长模式核验失败")?;
    let meta = bootstrap_checked(hyperliquid::fetch_xyz_market_snapshot_cached("mainnet","io",0).await,
        "entropy_metadata_read","Entropy 合约信息读取失败")?;
    let asset = bootstrap_checked(meta.asset(config.market.entropy_symbol()),
        "entropy_contract_lookup","Entropy 返回的合约列表中找不到当前标的")?;
    validate_entropy_metadata(config.market, &asset.meta)?;
    let wallet: LocalWallet = bootstrap_checked(entropy.private_key.parse().context("invalid Entropy API signer"),
        "entropy_api_credential","Entropy API 凭据格式校验失败")?;
    let signer_address = wallet.address();
    bootstrap_checked(async {
        let agents: Value = hyperliquid::info_client()?
            .post(hyperliquid::effective_info_url("mainnet")?)
            .json(&json!({"type":"extraAgents","user":config.entropy_address}))
            .send().await?.error_for_status()?.json().await?;
        let authorized = format!("{signer_address:#x}").eq_ignore_ascii_case(&config.entropy_address)
            || agents.as_array().is_some_and(|a| a.iter().any(|x| {
                x["address"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(&format!("{signer_address:#x}")))
                    && integer(&x["validUntil"]).is_some_and(|t| t as u64 > crate::domain::now_ms())
            }));
        ensure!(authorized,"Entropy API signer is not registered to expected master account");
        Ok(())
    }.await,"entropy_api_authorization","Entropy API 授权核验失败，请检查授权账户及有效期")?;
    let exchange = bootstrap_checked(ExchangeClient::new_offline_signing_with_asset_map(
        wallet, Some(hyperliquid::sdk_base_url("mainnet")?), meta.sdk_meta(), meta.coin_to_asset.clone(), None
    ).map_err(anyhow::Error::from),"entropy_exchange_client","Entropy 交易客户端初始化失败")?;
    let lfeed = super::feed::AccountFeed::start_for(
        Venue::Lighter,
        client.endpoints().ws_url.clone(),
        lighter.account_index.to_string(),
        Some(credential.clone()),
        config.market,
    );
    let efeed = super::feed::AccountFeed::start_for(
        Venue::Entropy,
        "wss://api.hyperliquid.xyz/ws".into(),
        config.entropy_address.clone(),
        None,
        config.market,
    );
    Ok([
        Box::new(LighterLive {
            config: config.clone(),
            client,
            market,
            credential,
            _guard: guard,
            nonce,
            feed: lfeed,
            margin_recheck: Default::default(),
            preflight_account: None,
            last_rest: 0,
            leverage_confirmed: false,
            clock_evidence: None,
        }),
        Box::new(EntropyLive {
            config: config.clone(),
            exchange,
            _guard: hlguard,
            last_nonce: 0,
            feed: efeed,
            last_rest: 0,
            leverage_confirmed: false,
            clock_evidence: None,
            abstraction: None,
            preflight_account: None,
        }),
    ])
}

#[path = "lighter_margin_recheck.rs"]
mod lighter_margin_recheck;

#[path = "live_entry_reads.rs"]
mod live_entry_reads;

struct LighterLive {
    preflight_account: Option<AccountEvidence>,
    margin_recheck: lighter_margin_recheck::MarginRecheck,
    config: InventoryConfig,
    client: LighterClient,
    market: LighterMarket,
    credential: Arc<LighterApiCredential>,
    _guard: LighterNonceProcessGuard,
    nonce: LighterNonceOwner,
    feed: super::feed::AccountFeed,
    last_rest: u64,
    leverage_confirmed: bool,
    clock_evidence: Option<(u64, u64, u64)>,
}
impl LighterLive {
    async fn inspect(&self, r: &OrderRequest, evidence: Option<&venue::LookupEvidence>, expected: Option<i64>) -> Result<OrderResult> {
        let started = crate::domain::now_ms();
        let fast = live_entry_reads::fast_lookup(&self.config, r, expected, started);
        let parallel = evidence.filter(|e| e.parallel_lighter_account.is_some());
        let auth = self.credential.auth_token(600)?;
        let cid = client_id(r);
        let index = self.credential.account_index;
        let market = self.market.market_id;
        let active_read = self.client.account_active_orders(&auth, index, market);
        let (active, mut order, mut first_trades) = if fast {
            let orders = async {
                let (active, latest) = tokio::try_join!(
                    active_read, self.client.inventory_history_page(&auth, index, market, false, None)
                )?;
                let order = live_entry_reads::latest_lighter_order(&active, &latest, &self.config, index, r)?;
                Ok((active, order))
            };
            let ((active, order), rows) = live_entry_reads::read_pair(
                orders, self.client.inventory_history_page(&auth, index, market, true, None),
                |(_, order)| order.as_ref().is_some_and(|o| o.filled_units > 0),
            ).await?;
            (active, order, rows)
        } else {
            let active = timed_entry_step(EntryStep::Orders, active_read).await?;
            let order = bound_lighter_order(&active, &self.config, index, r)?;
            (active, order, None)
        };
        let mut inactive = Vec::new();
        let mut cursor = None;
        for _ in 0..32 {
            // A just-sent IOC can still be propagating. Do not spend the
            // entry window walking old pages. A miss stays unresolved.
            if fast || order.is_some() {
                break;
            }
            let page = timed_entry_step(EntryStep::Orders,
                self.client.inventory_history_page(&auth, index, market, false, cursor)
            ).await?;
            order = bound_lighter_order(&page, &self.config, self.credential.account_index, r)?;
            cursor = page["next_cursor"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if parallel.is_some() { inactive.push(page); }
            if cursor.is_none() {
                break;
            }
        }
        let Some(order) = order else {
            if !fast && crate::domain::now_ms() > r.signed_expiry().saturating_add(30_000)
                && active["orders"].as_array().is_some_and(|a| a.is_empty())
            {
                // A temporary Lighter top-up or its exit may never fall back
                // to a generic flat-account check if its journal binding is lost.
                ensure!(parallel.is_some() || (!r.id.contains("-v2-min-")
                    && !r.id.ends_with("-v2-entry-complete")
                    && !evidence.is_some_and(|e|e.parallel_lighter_entry)),
                    "missing journal evidence for Lighter execution");
                let history = timed_entry_step(EntryStep::Fills,
                    self.client.inventory_history_page(&auth, index, market, true, None)
                ).await?;
                let mut trades = vec![history];
                if parallel.is_some() {
                    while trades.len() < 32 {
                        let Some(next) = trades.last().and_then(|page| page["next_cursor"].as_str())
                            .filter(|v| !v.is_empty()).map(str::to_owned) else { break };
                        trades.push(timed_entry_step(EntryStep::Fills,
                            self.client.inventory_history_page(&auth, index, market, true, Some(next))
                        ).await?);
                    }
                }
                let (server_ms, account) = timed_entry_step(EntryStep::Orders,
                    self.client.inventory_dated_account(index)
                ).await?;
                let absent = if let Some(proof) = parallel {
                    ensure!(self.config.market.lighter_market_id() == self.market.market_id, "RH lookup market changed");
                    verify_parallel_lighter_absence(&self.config, r, proof, self.credential.account_index,
                        &active, &inactive, &trades, &account, started, server_ms, crate::domain::now_ms())?;
                    true
                } else {
                    expired_lighter_absence_for(r, server_ms, &account, &trades[0],
                        self.credential.account_index, self.market.market_id)?
                };
                if absent {
                    return Ok(rejected(
                        "signed RH request expired; fresh account and trade history confirm no execution",
                    ));
                }
            }
            return Ok(OrderResult {
                rejection: None, exchange_created_ms: None,
                terminal: false,
                fills: vec![],
                reason: "client order id not yet found; do not resend".into(),
            });
        };
        let reported = order.filled_units;
        let mut fills = vec![];
        let mut cursor = None;
        let mut seen = std::collections::BTreeMap::new();
        let mut matched = 0i64;
        for _ in 0..32 {
            if matched == reported {
                break;
            }
            let page = match first_trades.take() {
                Some(page) => page,
                None => timed_entry_step(EntryStep::Fills,
                    self.client.inventory_history_page(&auth, index, market, true, cursor)
                ).await?,
            };
            for row in page["trades"].as_array().context("missing trades list")? {
                let ask = integer(&row["ask_account_id"]) == Some(self.credential.account_index);
                let bid = integer(&row["bid_account_id"]) == Some(self.credential.account_index);
                if !ask && !bid {
                    continue;
                }
                let key = if ask {
                    "ask_client_id"
                } else {
                    "bid_client_id"
                };
                if integer(&row[key]).or_else(|| integer(&row[format!("{key}_str")])) != Some(cid) {
                    continue;
                }
                let exchange_id_key = if ask { "ask_id" } else { "bid_id" };
                if integer(&row[exchange_id_key]).or_else(|| integer(&row[format!("{exchange_id_key}_str")])) != Some(order.order_index) {
                    continue;
                }
                ensure!(
                    integer(&row["market_id"]) == Some(self.market.market_id as i64),
                    "fill market mismatch"
                );
                let fid = integer(&row["trade_id"])
                    .or_else(|| integer(&row["trade_id_str"]))
                    .context("missing trade id")?
                    .to_string();
                let side = if ask { Side::Sell } else { Side::Buy };
                ensure!(side == r.side, "fill side mismatch");
                ensure!(
                    integer(&row["taker_fee"]).unwrap_or(0) == 0,
                    "unexpected RH execution fee; reconcile charged costs"
                );
                let fill = Fill {
                    id: fid,
                    order_id: r.id.clone(),
                    venue: Venue::Lighter,
                    side,
                    units: self.config.units(decimal(&row["size"])?)?,
                    price: decimal(&row["price"])?,
                    fee: Decimal::ZERO,
                    time_ms: timestamp(
                        row.get("timestamp")
                            .or_else(|| row.get("transaction_time"))
                            .context("missing fill timestamp")?,
                    )?,
                };
                if let Some(&i) = seen.get(&fill.id) {
                    ensure!(fills[i] == fill, "conflicting RH execution history");
                    continue;
                }
                ensure!(fill.units > 0 && fill.units <= reported - matched && fill.price > Decimal::ZERO,
                    "RH execution quantity or price inconsistent with order");
                matched += fill.units;
                seen.insert(fill.id.clone(), fills.len());
                fills.push(fill);
            }
            cursor = page["next_cursor"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            // Only continue pagination for a newly sent order when the first
            // page actually contains matching trades. Never infer a zero fill.
            if cursor.is_none() || (fast && matched == 0) {
                break;
            }
        }
        let complete = matched == reported;
        Ok(OrderResult { rejection: if complete { lighter_entry_rejection(&order.observation.venue_status) } else {None}, exchange_created_ms: Some(order.created_ms),
            terminal: complete
                && matches!(
                    order.observation.state,
                    LighterRemoteOrderState::Filled | LighterRemoteOrderState::Cancelled
                ),
            fills,
            reason: if complete {
                lighter_order_summary(&order, r)
            } else {
                format!("RH fill history incomplete; status={}; reported_units={reported}",
                    crate::crossvenue_a::safe_transport_error(&order.observation.venue_status))
            },
        })
    }
}
fn verify_lighter_minimum_position(r: &OrderRequest, expected: Option<i64>, actual: i64) -> Result<()> {
    venue::check_dispatch_position(r, expected, actual)?;
    if r.id.contains("-v2-min-") {
        let sign = if r.reduce_only { -r.side.sign() } else { r.side.sign() };
        ensure!(r.venue == Venue::Lighter && expected == Some(actual) && actual.signum() == sign
            && (if r.reduce_only { r.id.contains("-v2-min-exit-") && actual.unsigned_abs() > r.units as u64 }
                else { r.id.contains("-v2-min-add-") }),
            "Lighter position changed before minimum recovery");
    }
    Ok(())
}

// An account/nonce read is not a submission. Bound these reads separately
// so a slow preflight can return a proven no-send before the outer worker
// deadline. Once the adapter starts dispatch the outcome must be reconciled.
async fn lighter_entry_preflight<T>(
    check: impl std::future::Future<Output = Result<T>>, expires_ms: u64,
) -> Result<T> {
    let left = expires_ms.saturating_sub(crate::domain::now_ms());
    ensure!(left > 250, "entry expired before Lighter preflight; not submitted");
    tokio::time::timeout(std::time::Duration::from_millis(left-250), check)
        .await.context("Lighter entry preflight timed out; not submitted")?
}

/// A gateway can fail after forwarding a transaction. Keep the existing
/// classifier for older flows, including the older minimum-sized exits.
fn lighter_submission(r:&OrderRequest, expected:Option<i64>, reply:Result<Value>)
    -> crate::lighter_manual::LighterSubmitDisposition {
    use crate::lighter_manual::{LighterSubmitDisposition, classify_submit_result};
    let numbered = |suffix:&str| r.id.rsplit_once(suffix).is_some_and(|(prefix,n)|
        !prefix.is_empty() && n.parse::<u32>().is_ok_and(|i| i>0 && i.to_string()==n));
    let parallel = r.venue == Venue::Lighter && expected.is_some()
        && (venue::checked_entry(r,expected) || if r.reduce_only {
            numbered("-v2-unwind-hedge-") || numbered("-v2-entry-l-v2-min-exit-")
        } else {
            numbered("-v2-entry-l-v2-min-add-")
        });
    if parallel {
        let uncertain = match &reply {
            Err(e) => e.downcast_ref::<crate::lighter::LighterSubmitRejected>()
                .is_some_and(|http| http.status==408 || !(400..500).contains(&http.status)),
            Ok(body) => match body["code"].as_i64() {
                Some(200) => false,
                Some(408 | 500..=599) | None => true,
                Some(code) => code<=0 || body["tx_hash"].as_str().is_some_and(|s|!s.is_empty()),
            },
        };
        if uncertain {
            return LighterSubmitDisposition::Ambiguous(anyhow::anyhow!(
                "unconfirmed RH sendTx response; verify original order"));
        }
    }
    classify_submit_result(reply)
}

impl VenueBackend for LighterLive {
    fn prepare(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let a = self.account().await?;
            ensure!(
                a.open_orders == 0,
                "existing OPENAI orders block worker preparation"
            );
            require_isolated_setting(&a, self.config.leverage)?;
            self.leverage_confirmed = true;
            Ok(())
        })
    }
    fn reconcile_account(&mut self) -> BoxFuture<'_, AccountEvidence> {
        self.preflight_account = None;
        self.last_rest = 0;
        Box::pin(async move {
            let a = self.account().await?;
            // Only mandatory, complete account reads can be handed to a
            // following dispatch. Optional collateral rechecks never qualify.
            self.preflight_account = Some(a.clone());
            Ok(a)
        })
    }

    fn funding(&mut self, start: u64, end: u64) -> BoxFuture<'_, Vec<Funding>> {
        self.preflight_account = None;
        Box::pin(async move {
            let auth = self.credential.auth_token(600)?;
            let mut cursor = None;
            let mut out = vec![];
            for _ in 0..100 {
                let page = self
                    .client
                    .inventory_funding_page(
                        &auth,
                        self.credential.account_index,
                        self.market.market_id,
                        cursor,
                        start,
                    )
                    .await?;
                for row in page["position_fundings"]
                    .as_array()
                    .context("missing funding history")?
                {
                    let t = timestamp(&row["timestamp"])?;
                    if t < start || t > end {
                        continue;
                    }
                    ensure!(
                        integer(&row["market_id"]) == Some(self.market.market_id as i64),
                        "funding market mismatch"
                    );
                    out.push(Funding {
                        id: integer(&row["funding_id"])
                            .context("missing funding id")?
                            .to_string(),
                        venue: Venue::Lighter,
                        amount: funding_cashflow(row)?,
                        time_ms: t,
                    });
                }
                cursor = page["next_cursor"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if cursor.is_none() {
                    return Ok(out);
                }
            }
            anyhow::bail!("funding history exceeds bounded pagination; reconciliation required")
        })
    }

    fn submit(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        self.submit_checked(r, None)
    }
    fn submit_checked(&mut self, r: OrderRequest, expected: Option<i64>) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            ensure!(cfg!(feature = "openai-inventory-live"), "live gate closed");
            let entry = venue::checked_entry(&r,expected);
            let account = timed_entry_step(EntryStep::Preflight, async {
                let handoff = venue::entry_preflight_ms().filter(|_| entry);
                if let Some(a) = live_entry_reads::take_lighter_preflight(
                    &mut self.preflight_account, &self.config, &r, handoff,
                    self.clock_evidence, crate::domain::now_ms(),
                ) {
                    return Ok(a);
                }
                // Preflight fallback remains a forced server-dated REST
                // read, never a stream or a previous order's snapshot.
                self.last_rest = 0;
                if entry {
                    lighter_entry_preflight(self.account(), r.expires_ms).await
                } else { self.account().await }
            }).await;
            let a = match account {
                Ok(a) => a,
                Err(e) => return Ok(rejected(e)),
            };
            if let Err(e) = verify_lighter_minimum_position(&r,expected,a.position_units) {
                return Ok(rejected(e));
            }
            if !r.reduce_only {
                if let Err(e)=entry_funding(&self.config,&a,&r) {
                    let mut result=rejected(e);result.rejection=Some(entry_margin::EntryRejection::PreflightFunding);
                    return Ok(result);
                }
            }
            if let Err(e) = final_risk(&self.config, &a, &r) {
                return Ok(rejected(e));
            }
            if let Err(e) = verify_submission_clock(self.clock_evidence, crate::domain::now_ms()) {
                return Ok(rejected(e));
            }
            let req = lighter_exact_request(&self.config, &r);
            let scale = Decimal::from(10u64.pow(self.market.effective_price_decimals()));
            let protected = if r.side == Side::Buy {
                (r.limit * scale).floor() / scale
            } else {
                (r.limit * scale).ceil() / scale
            };
            let reference = protected.to_f64().context("price overflow")?;
            let planned = if r.reduce_only && a.position_units.checked_abs() == Some(r.units) {
                build_exact_base_close_plan_with_reference(&self.market, &req, reference, a.position_units)
            } else {
                build_exact_base_order_plan_with_reference(&self.market, &req, reference)
            };
            let plan = match planned {
                Ok(x) => x,
                Err(e) => return Ok(rejected(e)),
            };
            ensure!(plan.time_in_force == 0, "expected IOC order plan");
            let encoded = Decimal::new(plan.price as i64, plan.price_decimals);
            ensure!(
                if r.side == Side::Buy {
                    encoded <= r.limit
                } else {
                    encoded >= r.limit
                },
                "rounded price exceeds execution protection"
            );
            if self.nonce.refresh_required() {
                let read = self.client.next_nonce(self.credential.account_index, self.credential.api_key_index);
                let nonce = if entry {
                    match timed_entry_step(EntryStep::Preflight, lighter_entry_preflight(read, r.expires_ms)).await {
                        Ok(v) => v,
                        Err(_) => return Ok(rejected("Lighter nonce unavailable; entry not submitted")),
                    }
                } else { read.await? };
                self.nonce.refresh(nonce)?;
            }
            if entry && venue::entry_send_expired(&r,crate::domain::now_ms()) {
                return Ok(rejected("entry expired before signing"));
            }
            let mut reservation = self.nonce.reservation()?;
            if crate::domain::now_ms() > r.expires_ms {
                return Ok(rejected("request expired before signing"));
            }
            let signed = self.credential.sign_order(
                &plan,
                self.client.endpoints().chain_id,
                reservation.nonce(),
                r.signed_expiry() as i64,
            )?;
            tracing::info!(request_id=%r.id,tx_hash=?signed.tx_hash,"RH signed request prepared");
            use crate::lighter_manual::LighterSubmitDisposition;
            if entry && (venue::entry_send_expired(&r,crate::domain::now_ms())
                || final_risk(&self.config,&a,&r).is_err()) {
                return Ok(rejected("entry or account evidence expired before Lighter dispatch"));
            }
            reservation.dispatching();
            let reply = timed_entry_step(EntryStep::Send, self.client.submit_signed_transaction(&signed)).await;
            match lighter_submission(&r,expected,reply) {
                LighterSubmitDisposition::Accepted(_) => reservation.accepted()?,
                LighterSubmitDisposition::Rejected(e) => {
                    return Ok(rejected(e));
                }
                LighterSubmitDisposition::Ambiguous(e) => {
                    return Err(e.context("RH submission uncertain; reconcile client id"));
                }
            }
            self.inspect(&r, None, expected).await
        })
    }
    fn lookup(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        self.preflight_account = None;
        Box::pin(async move { self.inspect(&r, None, None).await })
    }
    fn lookup_reconciled(&mut self, r: OrderRequest, evidence: venue::LookupEvidence) -> BoxFuture<'_, OrderResult> {
        self.preflight_account = None;
        let expected = evidence.parallel_lighter_entry.then_some(evidence.position_units);
        Box::pin(async move { self.inspect(&r, Some(&evidence), expected).await })
    }
    fn account(&mut self) -> BoxFuture<'_, AccountEvidence> {
        self.preflight_account = None;
        Box::pin(async move {
            let streamed = (|| -> Result<Value> {
                let (_, p) = self
                    .feed
                    .get("account_all_positions", self.config.account_max_age_ms)?;
                let (_, stats) = self
                    .feed
                    .get("user_stats", self.config.account_max_age_ms)?;
                lighter_stream_account(&p,&stats)
            })();
            if self.last_rest != 0 && let Ok(a) = streamed {
                let stream = lighter_account_evidence(
                    &self.config, self.leverage_confirmed, crate::domain::now_ms(), &a,
                ).inspect_err(|_| self.margin_recheck.clear())?;
                if !lighter_margin_recheck::eligible_positions(&a) {
                    self.margin_recheck.clear();
                    return Ok(stream);
                }
                let index = self.credential.account_index;
                return Ok(self.margin_recheck.observe(&self.config, stream, || {
                    let client = self.client.clone();
                    async move { client.inventory_dated_account(index).await }
                }));
            }

            // Initial reads, lost streams, order reconciliation and submission
            // preflights always require their own server-dated REST response.
            self.margin_recheck.clear();
            let started = crate::domain::now_ms();
            ensure!(
                self.last_rest == 0 || started.saturating_sub(self.last_rest) >= 15_000,
                "account stream unavailable; bounded REST fallback cooling down"
            );
            self.last_rest = started;
            let index = self.credential.account_index;
            let (server_ms, data) = self.client.inventory_dated_account(index).await?;
            self.clock_evidence = Some((started, server_ms, crate::domain::now_ms()));
            let account = data["accounts"]
                .as_array()
                .context("missing accounts")?
                .iter()
                .find(|x| integer(&x["index"]) == Some(index))
                .context("RH account index mismatch")?;
            lighter_account_evidence(&self.config, self.leverage_confirmed, started, account)
        })
    }
}

fn lighter_account_evidence(
    config: &InventoryConfig, leverage_confirmed: bool, observed_ms: u64, a: &Value,
) -> Result<AccountEvidence> {
    let p = a["positions"]
        .as_array()
        .context("missing positions")?
        .iter()
        .find(|p| integer(&p["market_id"]) == Some(config.market.lighter_market_id() as i64));
    let (position_units, leverage, isolated) = if let Some(p) = p {
        let q = config.units(decimal(&p["position"])?)?
            * integer(&p["sign"]).context("missing position sign")?;
        (q, lighter_leverage(&p["initial_margin_fraction"])?,
            integer(&p["margin_mode"]) == Some(1))
    } else {
        (
            0,
            if leverage_confirmed {
                config.leverage
            } else {
                0
            },
            false,
        )
    };
    // Do not fabricate a leverage setting from config when the flat account lacks evidence.
    Ok(AccountEvidence {
        venue: Venue::Lighter,
        account: config.lighter_account.clone(),
        observed_ms,
        position_units,
        free_margin: decimal(&a["available_balance"])?,
        equity: lighter_account_equity(a)?,
        leverage,
        isolated,
        open_orders: p
            .map(|p| {
                integer(&p["pending_order_count"]).unwrap_or(0)
                    + integer(&p["open_order_count"]).unwrap_or(0)
            })
            .unwrap_or(0) as usize,
        authenticated: true,
        entry_margin: Some(lighter_entry_margin(a, p)),
        liquidation_price: p.and_then(|p| decimal(&p["liquidation_price"]).ok()),
    })
}

// Absence is a stronger assertion than finding a positive order match. Every
// available representation of an identifier must agree, including string IDs.
fn rh_identity(row: &Value, aliases: &[&str]) -> Result<i64> {
    let mut ids = aliases.iter().filter_map(|&name| row.get(name));
    let id = ids.next().and_then(integer).context("missing RH identity")?;
    ensure!(ids.all(|v| integer(v) == Some(id)), "conflicting RH identities");
    Ok(id)
}

fn complete_rh_rows<'a>(pages: &'a [Value], field: &str) -> Result<Vec<&'a Value>> {
    let mut rows = Vec::new();
    let mut cursors = std::collections::BTreeSet::new();
    ensure!(!pages.is_empty(), "missing RH history");
    for (i, page) in pages.iter().enumerate() {
        ensure!(integer(&page["code"]) == Some(200), "RH history rejected");
        let part = page[field].as_array().context("missing RH history rows")?;
        let more = i+1 < pages.len();
        let cursor = match page.get("next_cursor") {
            None | Some(Value::Null) => "",
            Some(v) => v.as_str().context("invalid RH cursor")?,
        };
        // inventory_history_page requests 100 rows. A full last page without
        // continuation or an orphan cursor is not proof of the end of history.
        ensure!((i == 0 || !part.is_empty()) && part.len() <= 100 && if more {
            !part.is_empty() && !cursor.trim().is_empty() && cursors.insert(cursor)
        } else { cursor.is_empty() && part.len() < 100 }, "incomplete RH history");
        ensure!(page.get("has_more").is_none_or(|v| v.as_bool() == Some(more)), "RH page conflict");
        rows.extend(part);
    }
    Ok(rows)
}

/// A missing client order ID alone is inconclusive. This read-only proof is
/// available solely on recovery of an exact journaled parallel request.
fn verify_parallel_lighter_absence(config: &InventoryConfig, r: &OrderRequest,
    proof: &venue::LookupEvidence, account: i64, active: &Value, inactive: &[Value], trades: &[Value],
    dated: &Value, started: u64, server_ms: u64, now: u64) -> Result<()> {
    use std::collections::{BTreeMap, BTreeSet};
    let market = i64::from(config.market.lighter_market_id());
    let topup = r.id.rsplit_once("-v2-min-add-").is_some_and(|(op,n)|
        !op.is_empty() && n.parse::<u32>().is_ok_and(|i| i > 0 && i.to_string() == n));
    let opening = proof.parallel_lighter_entry
        && (r.id.ends_with("-v2-hedge") || r.id.ends_with("-v2-entry-complete"));
    ensure!(r.venue == Venue::Lighter && r.reduce_only != (topup || opening) && !r.id.is_empty() && r.units > 0
        && r.limit > Decimal::ZERO && r.created_ms > 0 && r.expires_ms >= r.created_ms
        && r.signed_expires_ms.is_some_and(|end| end == r.created_ms.saturating_add(599_000)
            && r.expires_ms <= end)
        && config.market == MarketPair::Openai && proof.request_id == r.id && proof.market == config.market
        && account >= 0 && proof.parallel_lighter_account == Some(account)
        && config.lighter_account_index == Some(account), "unbound RH order evidence");
    let elapsed = now.checked_sub(started).context("RH lookup clock moved backwards")?;
    let after = r.signed_expiry().saturating_add(30_000);
    ensure!(elapsed <= 10_000 && started > after && server_ms.abs_diff(now) <= 15_000
        && server_ms.saturating_sub(elapsed) > after, "RH server time does not prove expiry");
    ensure!(complete_rh_rows(std::slice::from_ref(active), "orders")?.is_empty(),
        "active RH orders prevent absence proof");
    let accounts = dated["accounts"].as_array().context("missing RH accounts")?;
    ensure!(integer(&dated["code"]) == Some(200) && accounts.len() == 1
        && rh_identity(&accounts[0], &["account_index","index"])? == account
        && config.lighter_address.as_ref().is_none_or(|address|
            accounts[0]["l1_address"].as_str().is_some_and(|a| a.eq_ignore_ascii_case(address))),
        "RH account binding mismatch");
    let positions = accounts[0]["positions"].as_array().context("missing RH positions")?;
    let mut matched = 0;
    for p in positions {
        let index = rh_identity(p, &["market_id","market_index"])?;
        let symbol = p["symbol"].as_str().context("missing RH position symbol")?;
        ensure!((index == market) == (symbol == config.market.lighter_symbol()), "RH symbol mismatch");
        if index != market { continue; }
        let size = config.units(decimal(&p["position"])?)?;
        let sign = integer(&p["sign"]).context("missing RH position sign")?;
        let matches_order = if topup || opening {
            (opening && size == 0) || (size > 0 && sign == r.side.sign())
        }
            else { size >= r.units && sign == -r.side.sign() };
        ensure!(matches_order && size * sign == proof.position_units
            && integer(&p["open_order_count"]) == Some(0) && integer(&p["pending_order_count"]) == Some(0),
            "RH position or order counts disagree with ledger");
        matched += 1;
    }
    ensure!(matched == 1, "missing or duplicate RH position");

    let from = r.created_ms.saturating_sub(300_000);
    let cid = client_id(r);
    let mut known = BTreeMap::new();
    for f in &proof.known_fills {
        ensure!(f.venue == Venue::Lighter && !f.order_id.is_empty() && f.order_id != r.id
            && (from..=server_ms).contains(&f.time_ms) && f.units > 0 && f.price > Decimal::ZERO
            && f.fee.is_zero() && known.insert(f.id.as_str(), f).is_none(),
            "RH request already filled or ledger inconsistent");
    }
    let mut orders = BTreeMap::new();
    for row in complete_rh_rows(inactive, "orders")? {
        let owner = rh_identity(row, &["owner_account_index"])?;
        let order = rh_identity(row, &["order_index","order_id"])?;
        let client = rh_identity(row, &["client_order_index","client_order_id"])?;
        let ask = row["is_ask"].as_bool().context("missing RH order side")?;
        let time = timestamp(&row["created_at"])?;
        let filled = config.units(decimal(&row["filled_base_amount"])?)?;
        let status = row["status"].as_str().context("missing RH order status")?;
        ensure!(owner == account && rh_identity(row, &["market_index","market_id"])? == market
            && ((status == "filled" && filled > 0) || status.starts_with("canceled") || status == "cancelled")
            && order > 0 && client >= 0 && client != cid && time <= server_ms && filled >= 0
            && orders.insert(order, (client, ask, time, filled, 0i64)).is_none(),
            "unverified RH inactive order");
    }
    let mut seen = BTreeSet::new();
    let mut previous = server_ms;
    for row in complete_rh_rows(trades, "trades")? {
        let time = timestamp(row.get("timestamp").or_else(||row.get("transaction_time"))
            .context("missing RH trade time")?)?;
        let tid = rh_identity(row, &["trade_id","trade_id_str"])?;
        let ask = rh_identity(row, &["ask_account_id"])? == account;
        let bid = rh_identity(row, &["bid_account_id"])? == account;
        ensure!(ask != bid && rh_identity(row, &["market_id","market_index"])? == market
            && tid > 0 && time <= previous && seen.insert(tid), "ambiguous RH trade history");
        previous = time;
        if time < from { continue; }
        let f = known.remove(tid.to_string().as_str()).context("unknown RH trade in lookup window")?;
        let client = rh_identity(row, if ask { &["ask_client_id","ask_client_id_str"] }
            else { &["bid_client_id","bid_client_id_str"] })?;
        let oid = rh_identity(row, if ask { &["ask_id","ask_id_str"] } else { &["bid_id","bid_id_str"] })?;
        let (owner_client, selling, _, _, recorded) = orders.get_mut(&oid).context("missing RH trade order")?;
        let other = OrderRequest { id: f.order_id.clone(), ..r.clone() };
        ensure!(client != cid && client == client_id(&other) && client == *owner_client && ask == *selling
            && f.time_ms == time && (f.side == Side::Sell) == ask
            && config.units(decimal(&row["size"])?)? == f.units && decimal(&row["price"])? == f.price
            && integer(&row["taker_fee"]) == Some(0), "RH trade differs from ledger");
        *recorded = recorded.checked_add(f.units).context("RH trade quantity overflow")?;
    }
    ensure!(known.is_empty() && orders.values().all(|&(_, _, time, filled, recorded)|
        (time < from && recorded == 0) || filled == recorded), "incomplete RH trade evidence");
    Ok(())
}

fn expired_lighter_absence_for(
    r: &OrderRequest,
    server_ms: u64,
    account: &Value,
    history: &Value,
    account_index: i64,
    market_id: i32,
) -> Result<bool> {
    let now = crate::domain::now_ms();
    if r.venue != Venue::Lighter
        || server_ms <= r.signed_expiry().saturating_add(30_000)
        || now.abs_diff(server_ms) > 15_000
    {
        return Ok(false);
    }
    let accounts = account["accounts"].as_array().context("missing accounts")?;
    let a = accounts
        .iter()
        .find(|a| {
            integer(&a["account_index"]).or_else(|| integer(&a["index"])) == Some(account_index)
        })
        .context("account identity missing")?;
    let ps = a["positions"].as_array().context("missing positions")?;
    let p = ps
        .iter()
        .find(|p| integer(&p["market_id"]) == Some(i64::from(market_id)))
        .context("missing OPENAI position")?;
    if !decimal(&p["position"])?.is_zero()
        || integer(&p["open_order_count"]) != Some(0)
        || integer(&p["pending_order_count"]) != Some(0)
    {
        return Ok(false);
    }
    ensure!(
        history["code"].as_i64() == Some(200),
        "trade history rejected"
    );
    // Descending history is complete for the interval only if the page has no
    // continuation. Be conservative when there is any pagination ambiguity.
    if history["next_cursor"]
        .as_str()
        .is_some_and(|c| !c.is_empty())
    {
        return Ok(false);
    }
    for row in history["trades"].as_array().context("missing trades")? {
        let t = timestamp(
            row.get("timestamp")
                .or_else(|| row.get("transaction_time"))
                .context("missing trade time")?,
        )?;
        if t >= r.created_ms.saturating_sub(300_000) {
            return Ok(false);
        }
    }
    Ok(true)
}

struct EntropyLive {
    config: InventoryConfig,
    exchange: ExchangeClient,
    _guard: File,
    last_nonce: u64,
    feed: super::feed::AccountFeed,
    last_rest: u64,
    leverage_confirmed: bool,
    clock_evidence: Option<(u64, u64, u64)>,
    abstraction: Option<(String, u64)>,
    preflight_account: Option<AccountEvidence>,
}

/// Consume once, preserve the original observation time, and never carry
/// evidence across a submission or an order lookup.
fn take_entropy_preflight(cache: &mut Option<AccountEvidence>, c: &InventoryConfig, now: u64) -> Option<AccountEvidence> {
    cache.take().filter(|a| a.venue == Venue::Entropy && a.account == c.entropy_account
        && a.authenticated && a.observed_ms <= now && now - a.observed_ms <= c.account_max_age_ms)
}

fn entropy_price(r: &OrderRequest) -> Result<Decimal> {
    let magnitude = r.limit.to_f64().context("invalid price")?.log10().floor() as i32;
    let scale = Decimal::from(10u64.pow((4 - magnitude).clamp(0, 3) as u32));
    Ok(if r.side == Side::Buy { (r.limit * scale).floor() / scale }
        else { (r.limit * scale).ceil() / scale })
}

fn bound_entropy_created(config: &InventoryConfig, r: &OrderRequest,
    order: &hyperliquid::OrderStatusInfo) -> Result<u64> {
    let cloid = format!("0x{}", id(r).simple());
    ensure!(order.order.coin == config.market.entropy_symbol()
        && order.order.oid > 0 && order.order.cloid.as_deref() == Some(cloid.as_str())
        && config.units(Decimal::from_str(&order.order.orig_sz)?)? == r.units
        && order.order.side == (if r.side == Side::Buy { "B" } else { "A" })
        && order.order.reduce_only == r.reduce_only
        && Decimal::from_str(&order.order.limit_px)? == entropy_price(r)?,
        "Entropy order identity mismatch");
    r.verified_exchange_created(order.order.timestamp)
}

fn entropy_result(config: &InventoryConfig, r: &OrderRequest,
    order: &hyperliquid::OrderStatusInfo, rows: &[hyperliquid::UserFill]) -> Result<OrderResult> {
    let created_ms = bound_entropy_created(config, r, order)?;
    let mut fills = Vec::new();
    for f in rows.iter().filter(|f| f.oid == order.order.oid && f.coin == config.market.entropy_symbol()) {
        let side = match f.side.as_str() { "B" => Side::Buy, "A" => Side::Sell,
            _ => anyhow::bail!("invalid Entropy fill side") };
        ensure!(side == r.side, "Entropy fill side mismatch");
        fills.push(Fill {
            id: hyperliquid::user_fill_identity(f), order_id: r.id.clone(), venue: Venue::Entropy,
            side, units: config.units(Decimal::from_str(&f.sz)?)?, price: Decimal::from_str(&f.px)?,
            fee: Decimal::from_str(&f.fee)?, time_ms: f.time,
        });
    }
    let terminal = matches!(order.status.as_str(), "filled" | "canceled" | "rejected" | "scheduledCancel")
        || order.status.ends_with("Rejected") || order.status.ends_with("Canceled");
    let remaining = config.units(Decimal::from_str(&order.order.sz)?)?;
    ensure!((0..=r.units).contains(&remaining), "invalid remaining size");
    // IOC may report "filled" with a nonzero unfilled remainder. The status
    // proves termination, not full quantity. Older full-fill responses retain
    // origSz in sz; that shape still requires authentic fills for EVERY unit.
    let expected = if order.status == "filled" && remaining == r.units { r.units }
        else { r.units - remaining };
    let mut identities = std::collections::BTreeSet::new();
    ensure!(fills.iter().all(|f| f.units > 0 && identities.insert(f.id.clone())),
        "invalid or duplicate Entropy fills");
    let enough = fills.iter().map(|f| f.units).sum::<i64>() == expected;
    let summary = format!("status={} requested={} remaining={} expected={} observed={} rows={}",
        order.status, r.units, remaining, expected, fills.iter().map(|f| f.units).sum::<i64>(), rows.len());
    let margin_rejected = matches!(order.status.as_str(), "perpMarginRejected" | "marginCanceled");
    Ok(OrderResult { rejection: (terminal && enough && margin_rejected)
        .then_some(entry_margin::EntryRejection::MarginNotAllowed), exchange_created_ms: Some(created_ms), terminal: terminal && enough,
        fills, reason: if terminal && !enough { format!("Entropy fill history incomplete: {summary}") }
            else { format!("Entropy order {summary}") } })
}
impl EntropyLive {
    async fn inspect(&self, r: &OrderRequest, evidence: Option<&venue::LookupEvidence>, expected: Option<i64>) -> Result<OrderResult> {
        let fast = live_entry_reads::fast_lookup(&self.config, r, expected, crate::domain::now_ms());
        hyperliquid::trading_info(true, self.inspect_inner(r, evidence, fast)).await
    }
    async fn inspect_inner(&self, r: &OrderRequest, evidence: Option<&venue::LookupEvidence>, fast: bool) -> Result<OrderResult> {
        let cloid = format!("0x{}", id(r).simple());
        let status = hyperliquid::fetch_order_status_by_cloid(
            "mainnet",
            &self.config.entropy_address,
            &cloid,
        );
        let (status, prefetched) = if fast {
            // The actual creation time must be within 300 s of local creation.
            // Query the superset in parallel, then apply the original lower
            // bound only after authenticating the exchange order.
            live_entry_reads::read_pair(
                status, hyperliquid::fetch_user_fills_by_time_unfiltered(
                    "mainnet", &self.config.entropy_address, r.created_ms.saturating_sub(301_000),
                ),
                |status| status.order.is_some(),
            ).await?
        } else {
            (timed_entry_step(EntryStep::Orders, status).await?, None)
        };
        let Some(order) = status.order else {
            if !fast && status.status == "unknownOid"
                && crate::domain::now_ms() > r.expires_ms.saturating_add(30_000)
            {
                // Unknown cloid alone is never a rejection. Bind fresh chain
                // position and complete fill history to the durable ledger.
                let ((chain, orders), fills) = tokio::try_join!(
                    timed_entry_step(EntryStep::Orders, async {
                        tokio::try_join!(
                            hyperliquid::fetch_clearinghouse_state("mainnet","io",&self.config.entropy_address),
                            hyperliquid::fetch_open_orders("mainnet","io",&self.config.entropy_address),
                        )
                    }),
                    timed_entry_step(EntryStep::Fills, hyperliquid::fetch_user_fills_by_time_unfiltered(
                        "mainnet",
                        &self.config.entropy_address,
                        r.created_ms.saturating_sub(300_000),
                    ))
                )?;
                return Ok(match entropy_absence_result(&self.config, r, evidence, &chain,
                    &orders, &fills, crate::domain::now_ms()) {
                    Ok(result) => result,
                    Err(error) => OrderResult { rejection: None, exchange_created_ms: None, terminal: false,
                        fills: vec![], reason: format!("Entropy absence not verified: {error}") },
                });
            }
            return Ok(OrderResult {
                rejection: None, exchange_created_ms: None,
                terminal: false,
                fills: vec![],
                reason: "Entropy cloid not yet found".into(),
            });
        };
        let created_ms = bound_entropy_created(&self.config, r, &order)?;
        let from = created_ms.saturating_sub(1000);
        // A full page may exclude the latest executions. Retry with the
        // exact window instead of treating a truncated prefetch as complete.
        let rows = match prefetched.filter(|rows| rows.len() < 2000) {
            Some(mut rows) => {
                rows.retain(|f| f.time >= from);
                rows
            }
            None => timed_entry_step(EntryStep::Fills, hyperliquid::fetch_user_fills_by_time_unfiltered(
                "mainnet", &self.config.entropy_address, from,
            )).await?,
        };
        ensure!(!fast || rows.len() < 2000, "fill history page is full; completeness is unknown");
        entropy_result(&self.config, r, &order, &rows)
    }
}
impl VenueBackend for EntropyLive {
    fn prepare(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Establish and validate the submission connection before a live
            // order consumes its short execution deadline. This is read-only.
            let warm=WsPostClient::for_environment("mainnet").post_info(json!({"type":"clearinghouseState","user":self.config.entropy_address,"dex":"io"})).await?;
            ensure!(
                entropy_warm_response(&warm),
                "Entropy submission channel not ready"
            );
            let a = self.account().await?;
            ensure!(
                a.open_orders == 0,
                "existing OAI orders block worker preparation"
            );
            require_isolated_setting(&a, self.config.leverage)?;
            self.leverage_confirmed = true;
            Ok(())
        })
    }
    fn reconcile_account(&mut self) -> BoxFuture<'_, AccountEvidence> {
        self.last_rest = 0;
        Box::pin(async move { hyperliquid::trading_info(true, self.account()).await })
    }

    fn funding(&mut self, start: u64, end: u64) -> BoxFuture<'_, Vec<Funding>> {
        Box::pin(hyperliquid::trading_info(false, async move {
            let mut from = start;
            let mut out = vec![];
            for _ in 0..100 {
                let rows=hyperliquid::fetch_user_funding("mainnet",&self.config.entropy_address,from,end).await?;
                let rows = rows.as_array().context("invalid funding history")?;
                for row in rows {
                    let t = timestamp(&row["time"])?;
                    if row["delta"]["coin"] != self.config.market.entropy_symbol() || t < start || t > end {
                        continue;
                    }
                    out.push(Funding {
                        id: format!("{}:{}", t, row["hash"]),
                        venue: Venue::Entropy,
                        amount: decimal(&row["delta"]["usdc"])?,
                        time_ms: t,
                    });
                }
                if rows.len() < 500 {
                    return Ok(out);
                }
                let last = rows
                    .iter()
                    .map(|r| timestamp(&r["time"]))
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .max()
                    .context("empty page")?;
                ensure!(last > from, "funding pagination stalled");
                from = last;
            }
            anyhow::bail!("funding history exceeds bounded pagination")
        }))
    }

    fn submit(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        self.submit_checked(r, None)
    }
    fn submit_checked(&mut self, r: OrderRequest, expected: Option<i64>) -> BoxFuture<'_, OrderResult> {
        Box::pin(async move {
            ensure!(
                cfg!(feature = "openai-inventory-live") && r.units % self.config.common_step() == 0,
                "Entropy live/precision gate"
            );
            if !r.reduce_only && self.config.quantity(r.units) * r.limit < Decimal::from(10) {
                return Ok(rejected("below Entropy minimum"));
            }
            // Perp prices: at most 6-sizeDecimals decimal places and five significant figures.
            // Reserve time for signing/dispatch. A read-only preflight timeout
            // is a proven non-submission, not an unknown exchange order.
            let remaining = r.expires_ms.saturating_sub(crate::domain::now_ms());
            let account = timed_entry_step(EntryStep::Preflight, async {
                if let Some(a) = take_entropy_preflight(&mut self.preflight_account, &self.config, crate::domain::now_ms()) {
                    return Ok(a);
                }
                let result = entropy_preflight(self.reconcile_account(), remaining).await;
                self.preflight_account = None;
                result
            }).await;
            let a = match account {
                Ok(a) => a,
                Err(e) => return Ok(rejected(format!("{e:#}"))),
            };
            if let Err(e) = venue::check_dispatch_position(&r,expected,a.position_units) {
                return Ok(rejected(e));
            }
            let entry = venue::checked_entry(&r,expected);
            if !r.reduce_only {
                if let Err(e)=entry_funding(&self.config,&a,&r) {
                    let mut result=rejected(e);result.rejection=Some(entry_margin::EntryRejection::PreflightFunding);
                    return Ok(result);
                }
            }
            if let Err(e) = final_risk(&self.config, &a, &r) {
                return Ok(rejected(e));
            }
            if let Err(e) = verify_submission_clock(self.clock_evidence, crate::domain::now_ms()) {
                return Ok(rejected(e));
            }
            let price = entropy_price(&r)?;
            let request = ClientOrderRequest {
                asset: self.config.market.entropy_symbol().into(),
                is_buy: r.side == Side::Buy,
                reduce_only: r.reduce_only,
                limit_px: price.to_f64().context("price overflow")?,
                sz: self.config.quantity(r.units).to_f64().context("size overflow")?,
                cloid: Some(id(&r)),
                order_type: ClientOrder::Limit(ClientLimit { tif: "Ioc".into() }),
            };
            let now = crate::domain::now_ms();
            if now > r.expires_ms || (entry && venue::entry_send_expired(&r,now)) {
                return Ok(rejected("request expired before signing"));
            }
            let nonce = crate::domain::now_ms().max(self.last_nonce + 1);
            self.last_nonce = nonce;
            let payload = self
                .exchange
                .signed_bulk_order_payload_with_grouping_nonce_and_expiry(
                    vec![request],
                    None,
                    "na",
                    nonce,
                    r.expires_ms,
                )?;
            let channel = WsPostClient::for_environment("mainnet");
            if entry && (venue::entry_send_expired(&r,crate::domain::now_ms())
                || final_risk(&self.config,&a,&r).is_err()) {
                return Ok(rejected("entry or account evidence expired before Entropy dispatch"));
            }
            let response = if entry {
                // A reconnect must not turn stale risk evidence into a late opening.
                let fresh_until = a.observed_ms.saturating_add(self.config.account_max_age_ms).saturating_add(1);
                match timed_entry_step(EntryStep::Send,
                    channel.post_action_before(payload,r.expires_ms.min(fresh_until))
                ).await {
                    Err(e) if e.is::<crate::ws_post::WsPostNotDispatched>() => return Ok(rejected(e)),
                    other => other?,
                }
            } else {
                timed_entry_step(EntryStep::Send, channel.post_action(payload)).await?
            };
            if response["status"] == "err" {
                return Ok(entropy_rejection(&response["response"]));
            }
            if let Some(error) = response.pointer("/response/data/statuses/0/error") {
                return Ok(entropy_rejection(error));
            }
            self.inspect(&r, None, expected).await
        })
    }
    fn lookup(&mut self, r: OrderRequest) -> BoxFuture<'_, OrderResult> {
        self.preflight_account = None;
        Box::pin(async move { self.inspect(&r, None, None).await })
    }
    fn lookup_reconciled(&mut self, r: OrderRequest, evidence: venue::LookupEvidence) -> BoxFuture<'_, OrderResult> {
        self.preflight_account = None;
        Box::pin(async move { self.inspect(&r, Some(&evidence), Some(evidence.position_units)).await })
    }
    fn account(&mut self) -> BoxFuture<'_, AccountEvidence> {
        self.preflight_account = None;
        Box::pin(hyperliquid::trading_info(false, async move {
            let now = crate::domain::now_ms();
            if self.abstraction.as_ref().is_none_or(|(_, at)| now.saturating_sub(*at) >= 60_000) {
                let mode = hyperliquid::fetch_user_abstraction("mainnet", &self.config.entropy_address).await?;
                self.abstraction = Some((mode, crate::domain::now_ms()));
            }
            let stream = (|| -> Result<(crate::hyperliquid::ClearinghouseState, usize, Value, crate::hyperliquid::SpotClearinghouseState)> {
                let (_, state) = self
                    .feed
                    .get("clearinghouseState", self.config.account_max_age_ms)?;
                let (_, orders) = self
                    .feed
                    .get("openOrders", self.config.account_max_age_ms)?;
                let (_, active) = self
                    .feed
                    .get("activeAssetData", self.config.account_max_age_ms)?;
                let (_, spot) = self
                    .feed
                    .get("spotState", self.config.account_max_age_ms)?;
                let state = state.get("clearinghouseState").unwrap_or(&state).clone();
                let spot = spot.get("spotState").unwrap_or(&spot).clone();
                let count = orders["orders"]
                    .as_array()
                    .context("missing streamed orders")?
                    .iter()
                    .filter(|o| o["coin"] == self.config.market.entropy_symbol())
                    .count();
                Ok((serde_json::from_value(state)?, count, active, serde_json::from_value(spot)?))
            })();
            let (a, order_count, active, spot, rest_started) = if self.last_rest != 0 && stream.is_ok() {
                let (a,n,active,spot)=stream?;
                (a,n,active,spot,None)
            } else {
                let now = crate::domain::now_ms();
                ensure!(
                    self.last_rest == 0 || now.saturating_sub(self.last_rest) >= 15_000,
                    "account stream unavailable; bounded REST fallback cooling down"
                );
                self.last_rest = now;
                let started = crate::domain::now_ms();
                // Independent read-only evidence used to run serially and
                // consume the entire submit preflight deadline in latency.
                let (a,orders,active,spot)=tokio::try_join!(
                    hyperliquid::fetch_clearinghouse_state("mainnet","io",&self.config.entropy_address),
                    hyperliquid::fetch_open_orders("mainnet","io",&self.config.entropy_address),
                    hyperliquid::fetch_active_asset_data("mainnet",&self.config.entropy_address,self.config.market.entropy_symbol()),
                    hyperliquid::fetch_spot_clearinghouse_state("mainnet",&self.config.entropy_address)
                )?;
                self.clock_evidence = a.time.map(|server| (started, server, crate::domain::now_ms()));
                (a, orders.iter().filter(|o| o.coin == self.config.market.entropy_symbol()).count(), active, spot, Some(started))
            };
            let p = a
                .asset_positions
                .iter()
                .find(|p| p.position.coin == self.config.market.entropy_symbol());
            let (position_units, leverage, isolated) = if let Some(p) = p {
                let l = p
                    .position
                    .leverage
                    .as_ref()
                    .context("missing isolated leverage")?;
                (
                    self.config.units(Decimal::from_str(&p.position.szi)?)?,
                    l.value.context("missing leverage value")?,
                    l.leverage_type == "isolated",
                )
            } else {
                (
                    0,
                    integer(&active["leverage"]["value"])
                        .and_then(|v| u32::try_from(v).ok())
                        .context("missing io:OAI configured leverage")?,
                    active["leverage"]["type"] == "isolated",
                )
            };
            let (equity, free) = entropy_collateral(
                &self.abstraction.as_ref().context("missing account abstraction")?.0,
                Decimal::from_str(&a.margin_summary.account_value)?,
                Decimal::from_str(&a.margin_summary.total_margin_used)?,
                &spot,
                &active,
            )?;
            let evidence=AccountEvidence {
                venue: Venue::Entropy,
                account: self.config.entropy_account.clone(),
                observed_ms: rest_started.unwrap_or_else(crate::domain::now_ms),
                position_units,
                free_margin: free,
                equity,
                leverage,
                isolated,
                open_orders: order_count,
                authenticated: true,
                entry_margin: None, liquidation_price: p
                    .and_then(|p| p.position.liquidation_px.as_ref())
                    .and_then(|p| Decimal::from_str(p).ok()),
            };
            // Only a complete REST snapshot is eligible. Failed/cancelled
            // queries and stream-only updates never populate this cache.
            if rest_started.is_some() { self.preflight_account=Some(evidence.clone()); }
            Ok(evidence)
        }))
    }
}

fn require_isolated_setting(account: &AccountEvidence, leverage: u32) -> Result<()> {
    ensure!(
        account.isolated && account.leverage == leverage,
        "venue isolated leverage differs from the configured setting; change it manually before live trading"
    );
    Ok(())
}

fn entropy_rejection(error: &Value) -> OrderResult {
    let mut result = rejected(error);
    if error.as_str().is_some_and(|s| s.split(" asset=").next()
        .is_some_and(|message| message.trim_end_matches('.') == "Insufficient margin to place order")) {
        result.rejection = Some(entry_margin::EntryRejection::MarginNotAllowed);
    }
    result
}

// Proven pre-dispatch funding failure has a different recovery policy from a
// price miss. Never classify transport errors or unknown submissions this way.
fn entry_funding(c:&InventoryConfig,a:&AccountEvidence,r:&OrderRequest)->Result<()> {
    entry_margin::check_account(a,c,r.units,r.limit,r.side)?;
    let notional=c.quantity(r.units)*r.limit;
    let fee=if r.venue==Venue::Lighter {c.fee_lighter}else{c.fee_entropy};
    ensure!(a.free_margin>=notional/Decimal::from(c.leverage)+notional*fee+c.min_free_margin,
        "insufficient free margin for entry and reserve");
    Ok(())
}

fn final_risk(c: &InventoryConfig, a: &AccountEvidence, r: &OrderRequest) -> Result<()> {
    ensure!(
        a.authenticated && a.venue == r.venue && a.open_orders == 0,
        "final account evidence rejected"
    );
    ensure!(
        crate::domain::now_ms().saturating_sub(a.observed_ms) <= c.account_max_age_ms,
        "final account stale"
    );
    if r.reduce_only {
        ensure!(
            a.position_units.signum() != r.side.sign() && a.position_units.abs() >= r.units,
            "reduce-only exceeds actual position"
        );
    } else {
        ensure!(
            a.leverage == c.leverage && a.isolated,
            "final leverage gate"
        );
        ensure!(
            a.position_units == 0 || a.position_units.signum() == r.side.sign(),
            "unexpected opposite position"
        );
        entry_margin::check_account(a,c,r.units,r.limit,r.side)?;
        let notional = c.quantity(r.units) * r.limit;
        ensure!(
            c.quantity(a.position_units.abs() + r.units) * r.limit <= c.max_notional_per_venue,
            "final notional cap"
        );
        let fee = if a.venue == Venue::Lighter {
            c.fee_lighter
        } else {
            c.fee_entropy
        };
        ensure!(
            a.free_margin - notional / Decimal::from(c.leverage) - notional * fee
                >= c.min_free_margin,
            "final free margin gate"
        );
    }
    Ok(())
}

fn funding_cashflow(row: &Value) -> Result<Decimal> {
    let amount = decimal(&row["change"])?.abs();
    let rate = decimal(&row["rate"])?;
    let side = match row["position_side"].as_str() {
        Some("long") => Decimal::ONE,
        Some("short") => -Decimal::ONE,
        _ => anyhow::bail!("invalid funding side"),
    };
    ensure!(
        !rate.is_zero() || amount.is_zero(),
        "nonzero funding with zero rate"
    );
    // Normalize the cash-flow direction from the documented funding formula, never from UI sign conventions.
    Ok(-side
        * if rate.is_sign_negative() {
            -amount
        } else {
            amount
        })
}

fn entropy_warm_response(v: &Value) -> bool {
    v["type"] == "clearinghouseState"
        && v.pointer("/data/time").and_then(Value::as_u64).is_some()
        && v.pointer("/data/assetPositions")
            .is_some_and(Value::is_array)
}

async fn entropy_preflight<T>(check: impl std::future::Future<Output = Result<T>>, remaining_ms: u64) -> Result<T> {
    ensure!(remaining_ms > 500, "Entropy request expired before preflight; not submitted");
    tokio::time::timeout(std::time::Duration::from_millis((remaining_ms - 500).min(4000)), check)
        .await.context("Entropy account preflight timed out; request not submitted")?
}

/// Only exact, previously authenticated fills for OTHER requests can be
/// excluded. Position equality alone, a side difference, or an empty/truncated
/// API page can never prove this request did not fill.
pub(super) fn entropy_absence_result(
    config: &InventoryConfig, r: &OrderRequest, evidence: Option<&venue::LookupEvidence>,
    chain: &hyperliquid::ClearinghouseState, orders: &[hyperliquid::OpenOrder],
    fills: &[hyperliquid::UserFill], now: u64,
) -> Result<OrderResult> {
    let market = config.market.entropy_symbol();
    ensure!(r.created_ms > 0 && r.expires_ms >= r.created_ms,
        "invalid persisted request lifetime");
    ensure!(expired_entropy_absence(r, chain.time,
        orders.iter().any(|o| o.coin == market), false),
        "signed expiry or open-order evidence incomplete");
    let chain_time = chain.time.context("missing chain time")?;
    ensure!(chain_time.abs_diff(now) <= 15_000, "chain time is stale or local clock differs");
    ensure!(fills.len() < 2000, "fill history page is full; completeness is unknown");
    let evidence = evidence.context("missing durable lookup evidence")?;
    ensure!(evidence.request_id == r.id && evidence.market == config.market,
        "lookup evidence belongs to another request or market");
    let positions: Vec<_> = chain.asset_positions.iter().filter(|p| p.position.coin == market).collect();
    ensure!(positions.len() <= 1, "duplicate market position evidence");
    let actual = positions.first().map(|p| Decimal::from_str(&p.position.szi)
        .map_err(anyhow::Error::from).and_then(|q| config.units(q))).transpose()?.unwrap_or(0);
    ensure!(actual == evidence.position_units, "chain position differs from durable ledger");
    let from = r.created_ms.saturating_sub(300_000);
    ensure!(evidence.known_fills.iter().all(|f| f.venue == Venue::Entropy
        && !f.order_id.is_empty() && f.order_id != r.id
        && f.time_ms >= from && f.time_ms <= chain_time),
        "request already has fills or durable history is inconsistent");
    let known: std::collections::BTreeMap<_, _> = evidence.known_fills.iter().map(|f| (f.id.as_str(), f)).collect();
    ensure!(known.len() == evidence.known_fills.len(), "duplicate durable fill identity");
    let mut seen = std::collections::BTreeSet::new();
    for f in fills.iter().filter(|f| f.coin == market) {
        let identity = hyperliquid::user_fill_identity(f);
        let old = known.get(identity.as_str()).context("unattributed market fill in query window")?;
        ensure!(seen.insert(identity.clone()), "duplicate exchange fill identity");
        let side = match f.side.as_str() { "B" => Side::Buy, "A" => Side::Sell,
            _ => anyhow::bail!("invalid exchange fill side") };
        ensure!(f.oid > 0 && f.time == old.time_ms && side == old.side
            && config.units(Decimal::from_str(&f.sz)?)? == old.units
            && Decimal::from_str(&f.px)? == old.price
            && Decimal::from_str(&f.fee)? == old.fee,
            "exchange fill differs from authenticated durable fill");
    }
    ensure!(seen.len() == known.len(), "exchange history omits known fills; completeness is unknown");
    Ok(OrderResult { rejection: None, exchange_created_ms: None, terminal: true, fills: vec![],
        reason: "signed request expired; chain position and complete known-fill history confirm no fill for this request".into() })
}

fn expired_entropy_absence(
    r: &OrderRequest,
    chain_time: Option<u64>,
    has_orders: bool,
    has_fills: bool,
) -> bool {
    r.venue == Venue::Entropy
        && chain_time.is_some_and(|t| t > r.signed_expiry().saturating_add(30_000))
        && !has_orders
        && !has_fills
}

async fn verify_entropy_fee_contract(c: &InventoryConfig) -> Result<()> {
    let meta: Value = hyperliquid::info_client()?
        .post(hyperliquid::effective_info_url("mainnet")?)
        .json(&json!({"type":"meta","dex":"io"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let asset = meta["universe"]
        .as_array()
        .context("missing universe")?
        .iter()
        .find(|x| x["name"] == c.market.entropy_symbol())
        .context("OAI metadata missing")?;
    ensure!(
        asset["growthMode"] == "enabled",
        "OAI growth-mode fee contract changed"
    );
    // Growth mode caps deployer share at 100%; undiscounted tier-zero taker is an upper bound.
    ensure!(
        c.fee_entropy >= Decimal::new(9, 5),
        "configured Entropy exit fee below verified conservative bound"
    );
    Ok(())
}

#[cfg(test)]
fn expired_lighter_absence(r:&OrderRequest,server_ms:u64,account:&Value,history:&Value,account_index:i64)->Result<bool> {
    expired_lighter_absence_for(r,server_ms,account,history,account_index,42)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_unified_usdc_is_zero_only_with_confirming_zero_capacity() {
        let zero=json!({"availableToTrade":["0","0"]});
        for balances in [json!([]),json!([{"coin":"HYPE","total":"1","hold":"0"}]),
            json!([{"coin":"USDC","total":"0","hold":"0"}])] {
            let spot=serde_json::from_value(json!({"balances":balances})).unwrap();
            assert_eq!(entropy_collateral("unifiedAccount",Decimal::ZERO,Decimal::ZERO,&spot,&zero).unwrap(),
                (Decimal::ZERO,Decimal::ZERO));
        }
        let empty=serde_json::from_value(json!({"balances":[]})).unwrap();
        for (equity,margin,active) in [(Decimal::ONE,Decimal::ZERO,zero.clone()),
            (Decimal::ZERO,Decimal::ONE,zero.clone()),
            (Decimal::ZERO,Decimal::ZERO,json!({"availableToTrade":["1","1"]})),
            (Decimal::ZERO,Decimal::ZERO,json!({"availableToTrade":["0","1"]}))] {
            assert!(entropy_collateral("unifiedAccount",equity,margin,&empty,&active).is_err());
        }
        let duplicate=serde_json::from_value(json!({"balances":[
            {"coin":"USDC","total":"0","hold":"0"},{"coin":"USDC","total":"10","hold":"0"}]})).unwrap();
        assert!(entropy_collateral("unifiedAccount",Decimal::ZERO,Decimal::ZERO,&duplicate,&zero).is_err());
        let deposited=serde_json::from_value(json!({"balances":[{"coin":"USDC","total":"100","hold":"0"}]})).unwrap();
        assert_eq!(entropy_collateral("unifiedAccount",Decimal::ZERO,Decimal::ZERO,&deposited,
            &json!({"availableToTrade":["100","100"]})).unwrap(),(Decimal::from(100),Decimal::from(100)));
    }
    #[test]
    fn lighter_equity_rest_includes_isolated_margin_without_double_counting_pnl() {
        let account = json!({
            "collateral":"40", "available_balance":"41", "total_asset_value":"101.5",
            "positions":[{"margin_mode":1,"allocated_margin":"60","unrealized_pnl":"1.5"}]
        });
        assert_eq!(lighter_account_equity(&account).unwrap(), Decimal::new(1015, 1));
        assert_eq!(decimal(&account["available_balance"]).unwrap(), Decimal::from(41));
    }
    #[test]
    fn lighter_equity_stream_and_rest_use_total_valuation() {
        let rest = json!({"total_asset_value":"101.5","collateral":"40"});
        let stream = json!({"equity":"101.5","collateral":"40"});
        assert_eq!(lighter_account_equity(&rest).unwrap(), lighter_account_equity(&stream).unwrap());
        for total in [json!("0"), json!("-2.5"), json!(100)] {
            assert_eq!(lighter_account_equity(&json!({"total_asset_value":total})).unwrap(), decimal(&total).unwrap());
        }
    }
    #[test]
    fn lighter_equity_missing_or_invalid_total_cannot_fall_back_to_collateral() {
        let missing = json!({"collateral":"40","positions":[{"unrealized_pnl":"1.5"}]});
        assert!(lighter_account_equity(&missing).is_err());
        for total in [Value::Null, json!("NaN"), json!("bad"), json!({})] {
            assert!(lighter_account_equity(&json!({"total_asset_value":total,"equity":"101.5","collateral":"40"})).is_err());
        }
        assert!(lighter_account_equity(&json!({"equity":null,"collateral":"40"})).is_err());
    }
    #[test]
    fn unified_collateral_uses_spot_usdc_capped_by_active_asset_capacity() {
        let spot: hyperliquid::SpotClearinghouseState = serde_json::from_value(json!({
            "balances":[{"coin":"USDC","token":0,"total":"101.0","hold":"1.0"}]
        })).unwrap();
        let active = json!({"leverage":{"type":"isolated","value":3},
            "availableToTrade":["95.0","97.0"]});
        assert_eq!(entropy_collateral("unifiedAccount", Decimal::ZERO, Decimal::ZERO, &spot, &active).unwrap(),
            (Decimal::from(101), Decimal::from(95)));
        assert_eq!(entropy_collateral("disabled", Decimal::from(80), Decimal::from(5), &spot, &active).unwrap(),
            (Decimal::from(80), Decimal::from(75)));
        assert!(entropy_collateral("unifiedAccount", Decimal::ZERO, Decimal::ZERO, &spot,
            &json!({"availableToTrade":["95.0"]})).is_err());
    }
    #[test]
    fn unified_open_position_does_not_hide_unallocated_collateral() {
        let d = |s| Decimal::from_str(s).unwrap();
        let spot: hyperliquid::SpotClearinghouseState = serde_json::from_value(json!({
            "balances":[{"coin":"USDC","token":0,"total":"101.004427","hold":"4.532693"}]
        })).unwrap();
        let active = json!({"availableToTrade":["96.265333","105.3256"]});
        assert_eq!(entropy_collateral("unifiedAccount", d("4.532693"), d("4.532693"), &spot, &active).unwrap(),
            (d("101.004427"), d("96.265333")));
        assert_eq!(entropy_collateral("disabled", d("4.532693"), d("4.532693"), &spot, &active).unwrap(),
            (d("4.532693"), Decimal::ZERO));
        assert!(entropy_collateral("portfolioMargin", d("4.532693"), d("4.532693"), &spot, &active).is_err());
        let bad: hyperliquid::SpotClearinghouseState = serde_json::from_value(json!({
            "balances":[{"coin":"USDC","token":0,"total":"100","hold":"101"}]
        })).unwrap();
        assert!(entropy_collateral("unifiedAccount", d("4.532693"), d("4.532693"), &bad, &active).is_err());
    }
    #[test]
    fn live_open_rejects_cross_margin_even_with_matching_leverage() {
        let now = crate::domain::now_ms();
        let config = InventoryConfig::default();
        let request = OrderRequest {
            id: "isolated-check".into(), venue: Venue::Lighter, side: Side::Buy,
            units: 100, limit: Decimal::from(1700), arrival_mid: None,
            reduce_only: false, created_ms: now, expires_ms: now + 5_000,
            signed_expires_ms: None,
        };
        let mut account = AccountEvidence {
            venue: Venue::Lighter, account: "o1".into(), observed_ms: now,
            position_units: 0, free_margin: Decimal::from(100),
            equity: Decimal::from(100), leverage: 3, isolated: false,
            open_orders: 0, authenticated: true, entry_margin: None, liquidation_price: None,
        };
        assert!(require_isolated_setting(&account, 3).is_err());
        assert!(final_risk(&config, &account, &request).is_err());
        account.isolated = true;
        assert!(require_isolated_setting(&account, 3).is_ok());
        assert!(require_isolated_setting(&account, 2).is_err());
        assert!(final_risk(&config, &account, &request).is_ok());
    }
    #[test]
    fn minimum_dispatch_refuses_flat_changed_or_unbound_positions() {
        for (reduce, side, suffix) in [(false,Side::Sell,"add"),(true,Side::Buy,"exit")] {
            let r=OrderRequest {
                id:format!("synthetic-v2-min-{suffix}-1"), venue:Venue::Lighter, side, units:80,
                limit:1500.into(), arrival_mid:None, reduce_only:reduce, created_ms:10,
                expires_ms:5010, signed_expires_ms:Some(599010),
            };
            assert!(verify_lighter_minimum_position(&r,Some(-780),-780).is_ok());
            for actual in [0,-779,-781,780] {
                assert!(verify_lighter_minimum_position(&r,Some(-780),actual).is_err());
            }
            assert!(verify_lighter_minimum_position(&r,None,-780).is_err());
            assert!(verify_lighter_minimum_position(&r,Some(0),0).is_err());
            if reduce { assert!(verify_lighter_minimum_position(&r,Some(-80),-80).is_err()); }
        }
    }
    #[test]
    fn rh_zero_transaction_time_uses_real_seconds_fallback() {
        // o1 order 939931406: exact production field shapes, no credentials.
        let raw = json!({"code":200,"orders":[{"client_order_index":939931406,"market_index":42,"status":"filled","filled_base_amount":"0.0090","remaining_base_amount":"0.0000","transaction_time":0,"updated_at":1788838838,"timestamp":1788838838,"created_at":1788838838}]});
        let parsed = inventory_orders(&raw).unwrap();
        let LighterAccountObservation::Order(order) = &parsed[0] else {
            panic!("missing order")
        };
        assert_eq!(order.exchange_time_ms, 1788838838000);
        assert_eq!(order.client_order_index, 939931406);
        assert_eq!(
            units(Decimal::from_str(&order.filled_base_size.to_string()).unwrap()).unwrap(),
            90
        );
        assert!(order.exchange_time_ms >= 1788838838026_i64 - 1000);
        assert_eq!(raw["orders"][0]["transaction_time"], json!(0));
        for wire in [1788838838567_i64, 1788838838567000, 1788838838567000000] {
            let mut value = raw.clone();
            value["orders"][0]["transaction_time"] = json!(wire);
            let LighterAccountObservation::Order(o) = inventory_orders(&value).unwrap().remove(0)
            else {
                panic!()
            };
            assert_eq!(o.exchange_time_ms, 1788838838567);
        }
        let mut missing = raw.clone();
        for k in ["transaction_time", "updated_at", "timestamp", "created_at"] {
            missing["orders"][0][k] = json!(0);
        }
        assert!(inventory_orders(&missing).is_err());
        assert_eq!(
            timestamp(&json!(1788838838598914_i64)).unwrap(),
            1788838838598
        );
    }
    #[test]
    fn parallel_rh_absence_requires_complete_other_fills_and_bound_signed_position() {
        let now = 1_799_000_000_000u64;
        let config = InventoryConfig { lighter_account_index: Some(55), ..Default::default() };
        for align in [false, true] {
            let request = OrderRequest {
                id: if align { "p-v2-align-close-2" } else { "p-v2-first" }.into(),
                venue: Venue::Lighter, side: Side::Buy, units: 100, limit: Decimal::from(1500),
                arrival_mid: None, reduce_only: true, created_ms: now-640_000,
                expires_ms: now-635_000, signed_expires_ms: Some(now-41_000),
            };
            let mut s = Snapshot::new(config.clone()).unwrap();
            s.direction = Direction::LighterShort;
            let mut op: Operation = serde_json::from_value(json!({
                "id":"p","action":"close","level":0,"requested_units":100,"created_ms":request.created_ms,
                "first":null,"hedge":null,"repair":null,"first_terminal":align,"hedge_terminal":align,
                "repair_terminal":false,"first_filled":0,"hedge_filled":0,"repair_filled":0,
                "first_value":"0","hedge_value":"0","failed":false,"repair_attempt":2
            })).unwrap();
            if align { op.align_close = Some(request.clone()); } else { op.first = Some(request.clone()); }
            s.pending = Some(op);
            assert!(venue::LookupEvidence::from_snapshot(&s,&request).parallel_lighter_account.is_none());
            s.pending.as_mut().unwrap().parallel_close = Some(Default::default());
            let unrelated = OrderRequest { id: "old-v2-hedge".into(), ..request.clone() };
            assert!(venue::LookupEvidence::from_snapshot(&s,&unrelated).parallel_lighter_account.is_none());
            let previous = client_id(&unrelated);
            s.record_fill(&Fill { id: "432".into(), order_id: unrelated.id, venue: Venue::Lighter,
                side: Side::Sell, units: 1000, price: Decimal::from(1499),
                fee: Decimal::ZERO, time_ms: now-650_000 }, None).unwrap();
            let proof = venue::LookupEvidence::from_snapshot(&s,&request);
            assert_eq!(proof.parallel_lighter_account,Some(55));
            for case in 0..31 {
                let mut r = request.clone();
                let mut e = proof.clone();
                let mut server = now;
                let mut active = json!({"code":200,"orders":[]});
                let mut account = json!({"code":200,"accounts":[{"index":55,"positions":[
                    {"market_id":42,"symbol":"OPENAI","position":"0.1000","sign":-1,
                     "open_order_count":0,"pending_order_count":0}]}]});
                let mut orders = vec![json!({"code":200,"orders":[{"owner_account_index":55,"market_index":42,
                    "client_order_index":previous,"order_index":752,"created_at":now-651_000,
                    "filled_base_amount":"0.1000","is_ask":true,"status":"filled"}]})];
                let mut trades = vec![json!({"code":200,"trades":[{"market_id":42,"trade_id":432,
                    "ask_account_id":55,"bid_account_id":108,"ask_id":752,"ask_client_id":previous,
                    "size":"0.1000","price":"1499","taker_fee":0,"timestamp":now-650_000}]})];
                match case {
                    0 => {}
                    1 => r.reduce_only = false,
                    2 => e.parallel_lighter_account = None,
                    3 => e.parallel_lighter_account = Some(777),
                    4 => account["accounts"][0]["index"] = json!(999),
                    5 => account["accounts"][0]["positions"][0]["sign"] = json!(1),
                    6 => account["accounts"][0]["positions"][0]["position"] = json!("0"),
                    7 => account["accounts"][0]["positions"][0]["symbol"] = json!("ANTHROPIC"),
                    8 => account["accounts"][0]["positions"][0]["pending_order_count"] = json!(1),
                    9 => active["orders"] = json!([{}]),
                    10 => orders[0]["next_cursor"] = json!("missing"),
                    11 => trades[0]["next_cursor"] = json!("missing"),
                    12 => e.known_fills[0].order_id = r.id.clone(),
                    13 => e.known_fills.clear(),
                    14 => trades[0]["trades"] = json!([]),
                    15 => trades[0]["trades"][0]["price"] = json!("1498"),
                    16 => trades[0]["trades"][0]["bid_account_id"] = json!(55),
                    17 => trades[0]["trades"][0]["ask_client_id"] = json!(client_id(&r)),
                    18 => trades[0]["trades"][0]["ask_id"] = json!(800),
                    19 => trades[0]["trades"][0]["trade_id_str"] = json!("999"),
                    20 => orders[0]["orders"][0]["client_order_index"] = json!(client_id(&r)),
                    21 => orders[0]["orders"][0]["filled_base_amount"] = json!("0.2000"),
                    22 => server = r.signed_expiry()+30_000,
                    23 => server = now+16_000,
                    24 => r.signed_expires_ms = None,
                    25 => e.position_units = -999,
                    26 => trades[0]["trades"][0]["taker_fee"] = json!(1),
                    27 => trades[0]["trades"][0]["size"] = json!("0.1001"),
                    28 => e.market = MarketPair::Anth,
                    29 => trades[0]["trades"][0]["timestamp"] = json!(now-650_001),
                    _ => { e.known_fills.clear(); trades[0]["trades"] = json!([]); }
                }
                let result = verify_parallel_lighter_absence(&config,&r,&e,55,&active,&orders,&trades,
                    &account,now-100,server,now);
                assert_eq!(result.is_ok(), case == 0, "align={align} case={case}: {result:?}");
            }
        }
    }

    #[test]
    fn rh_minimum_absence_only_for_the_journaled_attempt_and_unchanged_exposure() {
        let now = 1_799_000_000_000u64;
        let config = InventoryConfig { lighter_account_index: Some(55), ..Default::default() };
        let orders = json!({"code":200, "orders":[]});
        let trades = json!({"code":200, "trades":[]});
        for reduce in [false, true] {
            let r = OrderRequest {
                id: if reduce { "p-v2-min-exit-1" } else { "p-v2-min-add-2" }.into(),
                venue: Venue::Lighter, side: if reduce { Side::Buy } else { Side::Sell },
                units: if reduce { 100 } else { 80 }, limit: Decimal::from(1500),
                arrival_mid: None, reduce_only: reduce, created_ms: now-640_000,
                expires_ms: now-635_000, signed_expires_ms: Some(now-41_000),
            };
            let mut s = Snapshot::new(config.clone()).unwrap();
            s.direction = Direction::LighterShort;
            let mut op: Operation = serde_json::from_value(json!({
                "id":"p","action":"close","level":0,"requested_units":100,"created_ms":r.created_ms-10_000,
                "first":null,"hedge":null,"repair":null,"first_terminal":true,"hedge_terminal":true,
                "repair_terminal":true,"first_filled":80,"hedge_filled":100,"repair_filled":0,
                "first_value":"120000","hedge_value":"148000","failed":true
            })).unwrap();
            op.parallel_close = Some(Default::default());
            op.minimum_recovery = Some(MinimumRecovery {
                lighter: true, original_units: 20, added_units: if reduce {80} else {0},
                add_attempts: 2, exit_attempts: if reduce {1} else {0}, current: Some(r.clone()),
                ..Default::default()
            });
            s.pending = Some(op);
            s.positions[0].units = if reduce { -680 } else { -600 };
            let account = json!({"code":200,"accounts":[{"index":55,"positions":[{
                "market_id":42,"symbol":"OPENAI","position":config.quantity(-s.positions[0].units).to_string(),
                "sign":-1,"open_order_count":0,"pending_order_count":0
            }]}]});
            let absent = |e: &venue::LookupEvidence| {
                verify_parallel_lighter_absence(&config,&r,e,55,&orders,std::slice::from_ref(&orders),
                    std::slice::from_ref(&trades),&account,now-100,now,now).is_ok()
            };
            let mut proof = venue::LookupEvidence::from_snapshot(&s, &r);
            assert!(absent(&proof));
            proof.position_units -= 1;
            assert!(!absent(&proof));
            proof.position_units += 1;
            proof.known_fills.push(Fill { id: "123".into(), order_id: r.id.clone(), venue: r.venue,
                side: r.side, units: 10, price: r.limit, fee: Decimal::ZERO, time_ms: r.created_ms });
            assert!(!absent(&proof));
            let changed = OrderRequest { units: r.units + 1, ..r.clone() };
            assert!(venue::LookupEvidence::from_snapshot(&s, &changed).parallel_lighter_account.is_none());
            let m = s.pending.as_mut().unwrap().minimum_recovery.as_mut().unwrap();
            if reduce { m.exit_attempts += 1; } else { m.add_attempts += 1; }
            assert!(!absent(&venue::LookupEvidence::from_snapshot(&s, &r)));
        }
    }

    #[test]
    fn rh_parallel_history_rejects_full_terminal_pages_and_cursor_gaps() {
        let page = json!({"code":200,"trades":vec![json!({});100]});
        assert!(complete_rh_rows(&[page.clone()], "trades").is_err());
        let mut first = page;
        first["next_cursor"] = json!("another");
        let last = json!({"code":200,"trades":[{}]});
        assert!(complete_rh_rows(&[first.clone(),last.clone()], "trades").is_ok());
        assert!(complete_rh_rows(&[first.clone(),first,last], "trades").is_err());
    }

    #[test]
    fn rh_expired_absence_requires_fresh_time_flat_account_and_complete_history() {
        let now = crate::domain::now_ms();
        let r = OrderRequest {
            id: "x-v2-hedge".into(),
            venue: Venue::Lighter,
            side: Side::Buy,
            units: 100,
            limit: Decimal::from(1500),
            arrival_mid: None,
            reduce_only: false,
            created_ms: now - 60000,
            expires_ms: now - 55000,
            signed_expires_ms: None,
        };
        let a = json!({"accounts":[{"account_index":14629,"positions":[{"market_id":42,"position":"0","open_order_count":0,"pending_order_count":0}]}]});
        let h = json!({"code":200,"trades":[]});
        assert!(expired_lighter_absence(&r, now, &a, &h, 14629).unwrap());
        let mut still_signed = r.clone();
        still_signed.signed_expires_ms = Some(now + 500_000);
        assert!(!expired_lighter_absence(&still_signed, now, &a, &h, 14629).unwrap());
        assert!(!expired_lighter_absence(&r, now - 20000, &a, &h, 14629).unwrap());
        let mut position = a.clone();
        position["accounts"][0]["positions"][0]["position"] = json!("0.01");
        assert!(!expired_lighter_absence(&r, now, &position, &h, 14629).unwrap());
        let mut orders = a.clone();
        orders["accounts"][0]["positions"][0]["pending_order_count"] = json!(1);
        assert!(!expired_lighter_absence(&r, now, &orders, &h, 14629).unwrap());
        assert!(
            !expired_lighter_absence(
                &r,
                now,
                &a,
                &json!({"code":200,"trades":[{"timestamp":now}]}),
                14629
            )
            .unwrap()
        );
        assert!(
            !expired_lighter_absence(
                &r,
                now,
                &a,
                &json!({"code":200,"trades":[],"next_cursor":"more"}),
                14629
            )
            .unwrap()
        );
        assert!(expired_lighter_absence(&r, now, &a, &h, 1).is_err());
    }
    #[test]
    fn expired_unknown_order_requires_post_expiry_chain_evidence() {
        assert!(entropy_warm_response(
            &json!({"type":"clearinghouseState","data":{"time":123,"assetPositions":[]}})
        ));
        assert!(!entropy_warm_response(
            &json!({"type":"clearinghouseState","data":{"time":123}})
        ));
        let r = OrderRequest {
            id: "x".into(),
            venue: Venue::Entropy,
            side: Side::Sell,
            units: 100,
            limit: Decimal::from(1500),
            arrival_mid: None,
            reduce_only: false,
            created_ms: 1000,
            expires_ms: 6000,
            signed_expires_ms: None,
        };
        assert!(expired_entropy_absence(&r, Some(36001), false, false));
        let legacy = client_id(&r);
        let mut modern = r.clone();
        modern.id = "openai-instance-25-v2-hedge".into();
        assert!((1..=i32::MAX as i64).contains(&client_id(&modern)));
        assert_eq!(client_id(&r), legacy);
        for (t, o, f) in [
            (None, false, false),
            (Some(36000), false, false),
            (Some(36001), true, false),
            (Some(36001), false, true),
        ] {
            assert!(!expired_entropy_absence(&r, t, o, f));
        }
    }
    #[test]
    fn funding_direction_is_normalized_from_rate_and_position() {
        for (side, rate, expected) in [
            ("long", "0.001", "-0.5"),
            ("short", "0.001", "0.5"),
            ("long", "-0.001", "0.5"),
            ("short", "-0.001", "-0.5"),
        ] {
            assert_eq!(
                funding_cashflow(&json!({"position_side":side,"rate":rate,"change":"0.5"}))
                    .unwrap(),
                Decimal::from_str(expected).unwrap()
            );
        }
        assert!(
            funding_cashflow(&json!({"position_side":"long","rate":"0","change":"0.5"})).is_err()
        );
    }
    #[test]
    fn exchange_timestamp_units_are_normalized() {
        assert_eq!(timestamp(&json!(1788770000)).unwrap(), 1788770000000);
        assert_eq!(timestamp(&json!(1788770000000u64)).unwrap(), 1788770000000);
        assert_eq!(
            timestamp(&json!(1788770000000000u64)).unwrap(),
            1788770000000
        );
        assert!(timestamp(&json!(-1)).is_err());
    }
    #[test]
    fn lighter_margin_fraction_wire_formats_produce_same_leverage() {
        for reported in [json!("0.3334"), json!("33.34"), json!("3334")] {
            assert_eq!(lighter_leverage(&reported).unwrap(), 3);
        }
        assert_eq!(lighter_leverage(&json!("50.00")).unwrap(), 2);
        assert!(lighter_leverage(&json!("0")).is_err());
        assert!(lighter_leverage(&json!("10001")).is_err());
    }
}

#[cfg(test)]
#[path = "live_entry_tests.rs"]
mod live_entry_tests;

#[cfg(test)]
#[path = "live_clock_tests.rs"]
mod clock_tests;

#[cfg(test)]
#[path = "entropy_absence_tests.rs"]
mod entropy_absence_tests;

#[cfg(test)]
#[path="live_transport_tests.rs"]
mod transport_tests;

#[cfg(test)]
#[path="live_margin_tests.rs"]
mod margin_tests;
