use super::*;

#[test]
fn entry_gateway_errors_and_malformed_acknowledgments_require_lookup() {
    use crate::lighter::LighterSubmitRejected;
    use crate::lighter_manual::LighterSubmitDisposition::{Accepted, Ambiguous, Rejected};
    let http = |status| {
        Err(LighterSubmitRejected {
            status,
            body: String::new(),
        }
        .into())
    };
    let request = |suffix: &str, reduce: bool| OrderRequest {
        id: format!("p-v2-{suffix}"),
        venue: Venue::Lighter,
        side: if reduce { Side::Buy } else { Side::Sell },
        units: 100,
        limit: 1500.into(),
        arrival_mid: None,
        reduce_only: reduce,
        created_ms: 10,
        expires_ms: 5010,
        signed_expires_ms: Some(599010),
    };
    for (suffix, reduce) in [
        ("hedge", false),
        ("entry-complete", false),
        ("unwind-hedge-1", true),
        ("entry-l-v2-min-add-1", false),
        ("entry-l-v2-min-exit-2", true),
    ] {
        let r = request(suffix, reduce);
        for error in [
            http(408),
            http(500),
            http(502),
            http(504),
            Ok(json!({})),
            Ok(json!({"code":502})),
            Ok(json!({"code":"200"})),
            Ok(json!({"code":400,"tx_hash":"conflicting"})),
            Err(anyhow::anyhow!("connection lost")),
        ] {
            assert!(
                matches!(lighter_submission(&r, Some(-500), error), Ambiguous(_)),
                "{suffix}"
            );
        }
        assert!(matches!(
            lighter_submission(&r, Some(-500), Ok(json!({"code":200}))),
            Accepted(_)
        ));
        assert!(matches!(
            lighter_submission(&r, Some(-500), Ok(json!({"code":400}))),
            Rejected(_)
        ));
        assert!(matches!(
            lighter_submission(&r, Some(-500), http(400)),
            Rejected(_)
        ));
    }
    for (suffix, reduce, expected) in [
        ("hedge", false, None),
        ("unwind-hedge-1", true, None),
        ("min-add-1", false, Some(-500)),
        ("min-exit-1", true, Some(-500)),
        ("first", true, None),
        ("align-close-1", true, None),
    ] {
        assert!(matches!(
            lighter_submission(&request(suffix, reduce), expected, http(502)),
            Rejected(_)
        ));
    }
}

#[tokio::test]
async fn entry_preflight_never_uses_the_last_dispatch_margin_for_another_read() {
    let expired =
        lighter_entry_preflight::<()>(async { panic!("must not read") }, crate::domain::now_ms() + 100).await;
    assert!(expired.is_err());
    let ok = lighter_entry_preflight(async { Ok(17) }, crate::domain::now_ms() + 5000).await;
    assert_eq!(ok.unwrap(), 17);
}

#[test]
fn parallel_entry_rh_absence_is_bound_to_the_exact_pending_request_and_reconciled_position() {
    let now = 1_799_000_000_000u64;
    let start = now - 650_000;
    let first = OrderRequest {
        id: "p-v2-first".into(),
        venue: Venue::Entropy,
        side: Side::Buy,
        units: 100,
        limit: Decimal::from(1470),
        arrival_mid: None,
        reduce_only: false,
        created_ms: start,
        expires_ms: start + 5000,
        signed_expires_ms: None,
    };
    let hedge = OrderRequest {
        id: "p-v2-hedge".into(),
        venue: Venue::Lighter,
        side: Side::Sell,
        limit: Decimal::from(1500),
        signed_expires_ms: Some(start + 599_000),
        ..first.clone()
    };
    let config = InventoryConfig {
        lighter_account_index: Some(55),
        ..Default::default()
    };
    let orders = json!({"code":200, "orders":[]});
    let trades = json!({"code":200, "trades":[]});
    for suffix in [
        "hedge",
        "entry-complete",
        "unwind-hedge-1",
        "entry-l-v2-min-add-1",
        "entry-l-v2-min-exit-1",
    ] {
        let original = suffix == "hedge";
        let complete = suffix == "entry-complete";
        let rollback = !original && !complete;
        let reduce = suffix == "unwind-hedge-1" || suffix == "entry-l-v2-min-exit-1";
        let created = if original { start } else { start + 2000 };
        let r = OrderRequest {
            id: format!("p-v2-{suffix}"),
            side: if reduce { Side::Buy } else { Side::Sell },
            reduce_only: reduce,
            created_ms: created,
            signed_expires_ms: Some(created + 599_000),
            units: if suffix == "entry-l-v2-min-add-1" { 80 } else { 100 },
            ..hedge.clone()
        };
        let mut s = Snapshot::new(config.clone()).unwrap();
        s.direction = Direction::LighterShort;
        let mut op: Operation = serde_json::from_value(json!({
            "id":"p","action":"open","level":0,"requested_units":100,"created_ms":start-100,
            "first_venue":"entropy","first":first,"hedge":hedge,"repair":null,"first_terminal":true,
            "hedge_terminal":!original,"repair_terminal":false,"first_filled":100,"hedge_filled":0,
            "repair_filled":0,"first_value":"147000","hedge_value":"0","failed":false,
            "parallel_entry":{"started_ms":start,"observed_ms":created,"completion":null,
                "completion_terminal":false,"rollback":rollback,"reason":"","rejected_minimum":null}
        }))
        .unwrap();
        if complete {
            op.parallel_entry.as_mut().unwrap().completion = Some(r.clone());
        } else if suffix == "unwind-hedge-1" {
            op.repair_attempt = 1;
            op.unwind_hedge = Some(r.clone());
        } else if suffix.contains("-v2-min-") {
            op.minimum_recovery = Some(MinimumRecovery {
                lighter: true,
                original_units: 20,
                added_units: if reduce { 80 } else { 0 },
                add_attempts: 1,
                exit_attempts: if reduce { 1 } else { 0 },
                current: Some(r.clone()),
                ..Default::default()
            });
        }
        s.pending = Some(op);
        s.positions[0].units = if original { 0 } else { -1000 };
        let account = json!({"code":200,"accounts":[{"index":55,"positions":[{
            "market_id":42,"symbol":"OPENAI","position":config.quantity(-s.positions[0].units).to_string(),
            "sign":-1,"open_order_count":0,"pending_order_count":0
        }]}]});
        let absent = |e: &venue::LookupEvidence, time: u64| {
            verify_parallel_lighter_absence(
                &config,
                &r,
                e,
                55,
                &orders,
                std::slice::from_ref(&orders),
                std::slice::from_ref(&trades),
                &account,
                time - 100,
                time,
                time,
            )
            .is_ok()
        };
        let mut proof = venue::LookupEvidence::from_snapshot(&s, &r);
        assert!(proof.parallel_lighter_entry && absent(&proof, now), "{suffix}");
        assert!(!absent(&proof, r.expires_ms + 1000));
        proof.position_units -= 1;
        assert!(!absent(&proof, now));
        proof.position_units += 1;
        proof.known_fills.push(Fill {
            id: "123".into(),
            order_id: r.id.clone(),
            venue: r.venue,
            side: r.side,
            units: 10,
            price: r.limit,
            fee: Decimal::ZERO,
            time_ms: r.created_ms,
        });
        assert!(!absent(&proof, now));
        let changed = OrderRequest {
            limit: r.limit + Decimal::ONE,
            ..r.clone()
        };
        assert!(
            venue::LookupEvidence::from_snapshot(&s, &changed)
                .parallel_lighter_account
                .is_none()
        );
        let op = s.pending.as_mut().unwrap();
        if original {
            op.hedge_terminal = true;
        } else if complete {
            op.parallel_entry.as_mut().unwrap().completion_terminal = true;
        } else {
            op.first_terminal = false;
        }
        let unbound = venue::LookupEvidence::from_snapshot(&s, &r);
        assert!(unbound.parallel_lighter_entry && unbound.parallel_lighter_account.is_none());
        assert!(!absent(&unbound, now));
    }
}
