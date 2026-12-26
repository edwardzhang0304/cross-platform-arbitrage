use super::*;
use tokio::time::{Duration, Instant, sleep};

const T: u64 = 1_790_000_000_000;

fn request(venue: Venue) -> OrderRequest {
    OrderRequest {
        id: format!(
            "synthetic-v2-{}",
            if venue == Venue::Lighter {
                "hedge"
            } else {
                "first"
            }
        ),
        venue,
        side: Side::Sell,
        units: 100,
        limit: 1500.into(),
        arrival_mid: None,
        reduce_only: false,
        created_ms: T + 300,
        expires_ms: T + 5300,
        signed_expires_ms: None,
    }
}

fn account(c: &InventoryConfig) -> AccountEvidence {
    let raw = json!({"available_balance":"100","collateral":"90","total_asset_value":"140",
        "positions":[{"market_id":42,"position":"0.10","sign":-1,"leverage":3,
        "margin_mode":1,"initial_margin_fraction":"3333","unrealized_pnl":"0",
        "allocated_margin":"50","position_value":"150","pending_order_count":0,
        "open_order_count":0}]});
    lighter_account_evidence(c, false, T, &raw).unwrap()
}

#[test]
fn lighter_preflight_requires_exact_one_use_reconciliation_and_clock() {
    let c = InventoryConfig::default();
    let request = request(Venue::Lighter);
    for case in 0..12 {
        let mut a = account(&c);
        let mut clock = Some((T, T, T + 200));
        let mut handoff = Some(T);
        let mut now = T + 400;
        let mut r = request.clone();
        match case {
            0 => {}
            1 => handoff = None,
            2 => handoff = Some(T - 1),
            3 => clock = None,
            4 => clock = Some((T, T - 6000, T + 200)),
            5 => clock = Some((T, T, T + 350)),
            6 => now = T + c.account_max_age_ms + 1,
            7 => a.observed_ms += 1,
            8 => a.account = "other".into(),
            9 => a.authenticated = false,
            10 => r.reduce_only = true,
            _ => now = T + 299,
        }
        let mut cache = Some(a);
        let selected = take_lighter_preflight(&mut cache, &c, &r, handoff, clock, now);
        assert!(cache.is_none());
        assert_eq!(
            selected.as_ref().map(|a| a.observed_ms),
            (case == 0).then_some(T),
            "{case}"
        );
        assert!(take_lighter_preflight(&mut cache, &c, &r, handoff, clock, now).is_none());
    }
}

#[test]
fn reused_lighter_preflight_keeps_verified_position_and_reserve_checks() {
    let c = InventoryConfig::default();
    let mut a = account(&c);
    a.entry_margin.as_mut().unwrap().collateral = Some(Decimal::ZERO);
    let r = request(Venue::Lighter);
    let reused = take_lighter_preflight(
        &mut Some(a),
        &c,
        &r,
        Some(T),
        Some((T, T, T + 200)),
        T + 400,
    )
    .unwrap();
    assert!(verify_lighter_minimum_position(&r, Some(-900), reused.position_units).is_err());
    assert!(verify_lighter_minimum_position(&r, Some(-1000), reused.position_units).is_ok());
    assert!(entry_funding(&c, &reused, &r).is_err());
}

#[test]
fn short_reads_are_only_for_fresh_openai_entries_and_completions() {
    let c = InventoryConfig::default();
    for v in [Venue::Lighter, Venue::Entropy] {
        let mut r = request(v);
        assert!(fast_lookup(&c, &r, Some(0), T + 400));
        r.id = "synthetic-v2-entry-complete".into();
        assert!(fast_lookup(&c, &r, Some(10), T + 400));
        assert!(!fast_lookup(&c, &r, None, T + 400));
        assert!(!fast_lookup(&c, &r, Some(0), T));
        assert!(!fast_lookup(&c, &r, Some(0), r.created_ms + 10_000));
        let mut other = c.clone();
        other.market = MarketPair::Anth;
        assert!(!fast_lookup(&other, &r, Some(0), T + 400));
        r.reduce_only = true;
        assert!(!fast_lookup(&c, &r, Some(0), T + 400));
        r.reduce_only = false;
        r.id = "synthetic-v2-min-add-1".into();
        assert!(!fast_lookup(&c, &r, Some(0), T + 400));
    }
}

#[tokio::test(start_paused = true)]
async fn reads_overlap_but_both_must_succeed_when_execution_is_reported() {
    for (order_ms, fill_ms) in [(100, 250), (250, 100)] {
        let orders = async {
            sleep(Duration::from_millis(order_ms)).await;
            Ok(true)
        };
        let fills = async {
            sleep(Duration::from_millis(fill_ms)).await;
            Ok(80)
        };
        let start = Instant::now();
        let (pair, elapsed) =
            venue::timing::measure(None, read_pair(orders, fills, |found| *found)).await;
        assert_eq!(pair.unwrap(), (true, Some(80)));
        assert_eq!(start.elapsed(), Duration::from_millis(250));
        let mut timing = EntryTiming::default();
        timing.record(&request(Venue::Lighter), true, elapsed);
        assert_eq!(timing.lighter.orders_ms, Some(order_ms));
        assert_eq!(timing.lighter.fills_ms, Some(fill_ms));
        assert_eq!(timing.lighter.lookup_ms, Some(250));
    }
    let failed = read_pair(
        async { Ok(true) },
        async { anyhow::bail!("missing fills") },
        |found| *found,
    );
    let checked: Result<(bool, Option<i32>)> = failed.await;
    assert!(checked.is_err());
}

#[tokio::test(start_paused = true)]
async fn no_order_cancels_speculative_fills_without_accepting_a_fill() {
    let orders = async {
        sleep(Duration::from_millis(60)).await;
        Ok(false)
    };
    let (found, rows) = read_pair(orders, std::future::pending::<Result<usize>>(), |found| {
        *found
    })
    .await
    .unwrap();
    assert!(!found && rows.is_none());
    let orders = async {
        sleep(Duration::from_millis(50)).await;
        Ok(false)
    };
    let (found, rows) = read_pair(orders, async { Ok(100) }, |found| *found)
        .await
        .unwrap();
    assert!(!found && rows.is_none());
}

#[test]
fn rh_first_pages_only_confirm_bound_orders_and_never_prove_absence() {
    let c = InventoryConfig::default();
    let r = request(Venue::Lighter);
    let missing = json!({"orders":[],"next_cursor":"more"});
    let mut row = json!({"client_order_index":client_id(&r),"order_index":71,
        "owner_account_index":6,"market_index":42,"is_ask":true,"reduce_only":false,
        "initial_base_amount":"0.0100","price":"1500.00","filled_base_amount":"0.0080",
        "remaining_base_amount":"0.0020","status":"canceled-ioc","transaction_time":T+700,
        "created_at":T+400});
    let latest = json!({"orders":[row.clone()]});
    assert!(
        latest_lighter_order(&missing, &missing, &c, 6, &r)
            .unwrap()
            .is_none()
    );
    let bound = latest_lighter_order(&missing, &latest, &c, 6, &r)
        .unwrap()
        .unwrap();
    assert_eq!(bound.filled_units, 80);
    assert_eq!(bound.order_index, 71);
    row["order_index"] = json!(72);
    assert!(latest_lighter_order(&json!({"orders":[row]}), &latest, &c, 6, &r).is_err());
    assert!(latest_lighter_order(&missing, &latest, &c, 7, &r).is_err());
}
