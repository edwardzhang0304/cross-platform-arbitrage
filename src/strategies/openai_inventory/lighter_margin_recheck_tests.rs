use super::*;

fn config() -> InventoryConfig {
    InventoryConfig {
        lighter_account_index: Some(123),
        ..Default::default()
    }
}

fn position() -> Value {
    json!({"market_id":42,"symbol":"OPENAI","sign":-1,"position":"0.10",
        "position_value":"150","allocated_margin":"50","unrealized_pnl":"-1",
        "margin_mode":1,"initial_margin_fraction":"3333","open_order_count":0,
        "pending_order_count":0,"liquidation_price":"1800"})
}

fn response() -> Value {
    json!({"code":200,"accounts":[{"index":123,"account_index":"123","positions":[position()],
        "available_balance":"510","collateral":"500","total_asset_value":"549"}]})
}

fn stream() -> AccountEvidence {
    // The valuation and position channels disagree by more than display rounding.
    let raw = lighter_stream_account(&json!({"positions":{"42":position()}}),
        &json!({"stats":{"available_balance":"520","portfolio_value":"549.001","collateral":"550"}})).unwrap();
    assert!(eligible_positions(&raw));
    assert!(raw["collateral"].is_null());
    lighter_account_evidence(&config(), false, crate::domain::now_ms(), &raw).unwrap()
}

fn cash(a: &AccountEvidence) -> Option<Decimal> {
    a.entry_margin.as_ref().unwrap().spendable()
}
fn allowed(a: &AccountEvidence) -> bool {
    entry_margin::check_account(a, &config(), 100, 1499.into(), Side::Sell).is_ok()
}
fn no_request() -> std::future::Ready<Result<(u64, Value)>> {
    panic!("unexpected Lighter REST query")
}
async fn elapse(ms: u64) {
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(ms)).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn incoherent_cash_recovers_without_delaying_or_replacing_current_position() {
    let mut probe = MarginRecheck::default();
    let pending = probe.observe(&config(), stream(), || async {
        Ok((crate::domain::now_ms(), response()))
    });
    assert_eq!(pending.position_units, -1000);
    assert!(!allowed(&pending));
    assert_eq!(cash(&probe.observe(&config(), stream(), no_request)), None);
    elapse(1000).await;
    let current = stream();
    let checked = probe.observe(&config(), current.clone(), no_request);
    assert!(allowed(&checked));
    assert_eq!(cash(&checked), Some(500.into()));
    assert_eq!(checked.free_margin, Decimal::from(510));
    assert_eq!(checked.equity, current.equity);
    assert_eq!(checked.position_units, current.position_units);
    assert!(checked.observed_ms <= current.observed_ms);

    let mut risky = stream();
    risky.liquidation_price = Some(1510.into());
    let blocked = probe.observe(&config(), risky, no_request);
    assert_eq!(cash(&blocked), Some(500.into()));
    assert!(!allowed(&blocked));
    let mut lower = stream();
    lower.free_margin = 8.into();
    lower.entry_margin.as_mut().unwrap().reported_available = Some(8.into());
    let reduced = probe.observe(&config(), lower, no_request);
    assert_eq!(cash(&reduced), Some(8.into()));
    assert!(!allowed(&reduced));
    assert_eq!(reduced.observed_ms, checked.observed_ms);
}

#[test]
fn incomplete_conflicting_or_unsettled_rest_never_authorizes_entries() {
    let c = config();
    let now = crate::domain::now_ms();
    assert!(verified_rest(&c, now, &response()).is_ok());
    for (pointer, value) in [
        ("/code", json!(429)),
        ("/accounts/0/index", json!(124)),
        ("/accounts/0/account_index", json!(456)),
        ("/accounts/0/available_balance", Value::Null),
        ("/accounts/0/collateral", Value::Null),
        ("/accounts/0/total_asset_value", json!("0")),
        ("/accounts/0/positions/0/market_id", json!(41)),
        ("/accounts/0/positions/0/symbol", json!("OTHER")),
        ("/accounts/0/positions/0/open_order_count", Value::Null),
        ("/accounts/0/positions/0/pending_order_count", json!(1)),
        ("/accounts/0/positions/0/margin_mode", json!(0)),
        (
            "/accounts/0/positions/0/initial_margin_fraction",
            json!("0.5"),
        ),
        ("/accounts/0/positions/0/allocated_margin", json!("-1")),
        ("/accounts/0/positions/0/unrealized_pnl", Value::Null),
        ("/accounts/0/positions/0/sign", json!(0)),
        ("/accounts/0/positions/0/position_value", json!("0")),
    ] {
        let mut data = response();
        *data.pointer_mut(pointer).unwrap() = value;
        assert!(verified_rest(&c, now, &data).is_err(), "{pointer}");
    }
    for other in [
        position(),
        json!({"market_id":44,"position":"1","unrealized_pnl":"1","allocated_margin":"1","margin_mode":0}),
    ] {
        let mut data = response();
        data["accounts"][0]["positions"]
            .as_array_mut()
            .unwrap()
            .push(other);
        assert!(verified_rest(&c, now, &data).is_err());
    }
    let mut data = response();
    data["accounts"][0]["positions"][0]["position_tied_order_count"] = json!(1);
    assert!(!eligible_positions(&data["accounts"][0]));
    assert!(verified_rest(&c, now, &data).is_err());
}

#[test]
fn known_balance_orders_or_mixed_exposure_never_initiate_a_probe() {
    for case in 0..6 {
        let mut a = stream();
        let m = a.entry_margin.as_mut().unwrap();
        match case {
            0 => m.collateral = Some(Decimal::ZERO),
            1 => m.collateral = Some(100.into()),
            2 => m.isolated_only = false,
            3 => a.open_orders = 1,
            4 => a.leverage = 5,
            _ => a.authenticated = false,
        }
        let expected = cash(&a);
        assert_eq!(
            cash(&MarginRecheck::default().observe(&config(), a, no_request)),
            expected
        );
    }
}

#[tokio::test(start_paused = true)]
async fn no_reuse_after_position_change_staleness_or_forced_reconciliation() {
    for case in 0..5 {
        let mut probe = MarginRecheck::default();
        probe.observe(&config(), stream(), || async {
            Ok((crate::domain::now_ms(), response()))
        });
        elapse(1000).await;
        let first = probe.observe(&config(), stream(), no_request);
        assert!(allowed(&first));
        let mut a = stream();
        match case {
            0 => a.position_units += 10,
            1 => a.entry_margin.as_mut().unwrap().allocated_margin = Some(60.into()),
            2 => a.observed_ms = first.observed_ms + config().account_max_age_ms + 1,
            3 => probe.clear(),
            _ => a.observed_ms = first.observed_ms - 1,
        }
        assert_eq!(cash(&probe.observe(&config(), a, no_request)), None);
        assert!(probe.verified.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn failure_timeout_clock_skew_and_cancellation_keep_exits_readable_and_limit_retries() {
    for case in 0..4 {
        let mut probe = MarginRecheck::default();
        probe.observe(&config(), stream(), || async move {
            match case {
                0 => anyhow::bail!("simulated rate limit"),
                1 => std::future::pending().await,
                2 => Ok((1, response())),
                _ => Ok((crate::domain::now_ms(), response())),
            }
        });
        if case == 3 {
            probe.clear();
        }
        elapse(700).await;
        elapse(1000).await;
        let a = probe.observe(&config(), stream(), no_request);
        assert_eq!(cash(&a), None);
        assert_eq!(a.position_units, -1000);
        assert!(probe.task.is_none());
        if case != 3 {
            elapse(2500).await;
            assert_eq!(cash(&probe.observe(&config(), stream(), no_request)), None);
        }
        elapse(5000).await;
        probe.observe(&config(), stream(), || async {
            Ok((crate::domain::now_ms(), response()))
        });
        assert!(probe.task.is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn valid_but_insufficient_rest_cash_never_bypasses_reserve() {
    for amount in ["0", "12"] {
        let mut data = response();
        data["accounts"][0]["collateral"] = json!(amount);
        let mut probe = MarginRecheck::default();
        probe.observe(&config(), stream(), || async move {
            Ok((crate::domain::now_ms(), data))
        });
        elapse(1000).await;
        let a = probe.observe(&config(), stream(), no_request);
        assert_eq!(cash(&a), Some(decimal(&json!(amount)).unwrap()));
        assert!(!allowed(&a));
    }
}

#[tokio::test(start_paused = true)]
async fn intermittent_healthy_updates_do_not_discard_a_fresh_matching_read_or_hide_less_cash() {
    let mut probe = MarginRecheck::default();
    probe.observe(&config(), stream(), || async {
        Ok((crate::domain::now_ms(), response()))
    });
    elapse(1251).await;
    let mut healthy = stream();
    healthy.entry_margin.as_mut().unwrap().collateral = Some(505.into());
    let valid = probe.observe(&config(), healthy.clone(), no_request);
    assert_eq!(cash(&valid), Some(505.into()));
    let sent = probe.verified.as_ref().unwrap().observed_ms;
    // Tokio's paused clock advances independently of the wall-clock wire times.
    elapse(1251).await;
    let mut gap = stream();
    gap.observed_ms = sent + 2 * 1251 - 650;
    let checked = probe.observe(&config(), gap, || async {
        Ok((crate::domain::now_ms(), response()))
    });
    assert!(allowed(&checked));
    assert_eq!(checked.observed_ms, sent);
    assert!(probe.task.is_some());
    elapse(1251).await;
    healthy.observed_ms = crate::domain::now_ms();
    healthy.entry_margin.as_mut().unwrap().collateral = Some(2.into());
    assert_eq!(
        cash(&probe.observe(&config(), healthy, no_request)),
        Some(2.into())
    );
    assert_eq!(cash(&probe.observe(&config(), stream(), no_request)), None);
}
