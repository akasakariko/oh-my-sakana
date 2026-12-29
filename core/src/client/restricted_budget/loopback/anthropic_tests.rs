use super::*;
use serde_json::json;
use wiremock::{
    matchers::{header, method, path},
    Mock, ResponseTemplate,
};

const KEY: &str = "oms199-fixture-anthropic-only";
const MODEL: CountedRoleModel = CountedRoleModel::AnthropicHaiku45;
const CAP: u64 = 16;
const BOUND: u64 = anthropic_haiku::MAX_INPUT_TOKENS + CAP;

#[tokio::test]
async fn anthropic_metadata_real_sealed_get_and_no_alias_or_other_credential() {
    let fixture = NativeRoleFixture::start_anthropic().await;
    let listener = fixture.server();
    Mock::given(method("GET")).and(path(anthropic_haiku::MODEL_PATH)).and(header("x-api-key",KEY))
        .and(header("anthropic-version",anthropic_haiku::VERSION)).and(header("host","localhost"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":anthropic_haiku::MODEL_ID,"type":"model","max_input_tokens":200000,"max_tokens":64000}))).expect(1).mount(&listener).await;
    let cancel = CancellationToken::new();
    assert!(fixture
        .verify_anthropic_model_metadata_fixture("not-a-fixture", &cancel, |_| panic!(
            "wrong key reached handoff"
        ))
        .await
        .is_err());
    assert!(fixture
        .verify_anthropic_model_metadata_fixture(KEY, &cancel, |_| Err("retired metadata approval"))
        .await
        .is_err());
    assert!(fixture
        .verify_anthropic_model_metadata_fixture(KEY, &cancel, |send| {
            send();
            Ok(())
        })
        .await
        .is_ok());
    let messages = listener.received_requests().await.unwrap();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].body.is_empty());
    assert!(!messages[0].headers.contains_key("authorization"));
}

#[tokio::test]
async fn anthropic_reservation_no_count_and_actual_gross_refund() {
    let fixture = NativeRoleFixture::start_anthropic().await;
    let make = |budget| {
        let (count, generation) =
            CountedHost::prepare_model_bodies(MODEL, "inert system", "inert prompt", CAP).unwrap();
        assert!(count.is_empty());
        CountedHost::new(
            Some(RoutingConsent {
                enrollment: Enrollment {
                    model: MODEL,
                    authority: MODEL.authority(),
                    revision: REVISION,
                },
                scope: InvocationScope::Exact {
                    expires: Instant::now() + Duration::from_secs(30),
                    roles: BTreeMap::from([(
                        SwarmRole::Worker,
                        ApprovedInvocation {
                            cap: CAP,
                            count,
                            generation,
                        },
                    )]),
                },
            }),
            budget,
            1,
            1,
            Carrier::AnthropicFixture(
                fixture.peer.clone(),
                anthropic_haiku::fixture_header(KEY).unwrap(),
            ),
        )
        .unwrap()
    };
    let cancel = CancellationToken::new();
    let insufficient = make(BOUND - 1);
    assert!(matches!(
        insufficient.reserve_anthropic(SwarmRole::Worker, CAP, &cancel),
        Err(Error::InsufficientBudget)
    ));
    assert_eq!(insufficient.state.lock().unwrap().remaining, BOUND - 1);
    let host = make(BOUND);
    assert!(host
        .reserve_anthropic(SwarmRole::Reviewer, CAP, &cancel)
        .is_err());
    assert!(host.reserve_count(SwarmRole::Worker, CAP, &cancel).is_err());
    let slot = host
        .reserve_anthropic(SwarmRole::Worker, CAP, &cancel)
        .unwrap();
    {
        let ledger = host.state.lock().unwrap();
        assert_eq!(ledger.remaining, 0);
        assert_eq!(ledger.count_left, 1);
        assert_eq!(ledger.send_left, 0);
        assert_eq!(ledger.roles[&SwarmRole::Worker].held_or_spent_tokens, BOUND);
    }
    let receipt = BoundUsage {
        service_tier_mismatch: false,
        attempt: slot.attempt,
        input: 12,
        output: 2,
        cached_input: 5,
        cache_pricing_incomplete: true,
    };
    let settled = host
        .settle_authenticated_usage(
            slot.attempt,
            anthropic_haiku::MAX_INPUT_TOKENS,
            receipt,
            None,
            &cancel,
        )
        .unwrap();
    assert_eq!(settled.input_tokens, 12);
    assert_eq!(settled.cached_input_tokens, 5);
    assert_eq!(settled.output_tokens, 2);
    {
        let ledger = host.state.lock().unwrap();
        assert_eq!(ledger.remaining, BOUND - 14);
        assert_eq!(ledger.count_left, 1);
        assert_eq!(ledger.send_left, 0);
        let meter = ledger.roles[&SwarmRole::Worker];
        drop(ledger);
        assert_eq!(meter.count_slots, 0);
        assert_eq!(meter.confirmed_input, 12);
        assert_eq!(meter.confirmed_sends, 1);
        assert_eq!(meter.held_or_spent_tokens, 14);
    }
    assert!(fixture
        .server()
        .received_requests()
        .await
        .unwrap()
        .is_empty());
}
