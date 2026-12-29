//! Negative carrier boundaries and shared-ledger identity; positive London
//! sends must still go through the separately authorized native Worker.
use super::*;
use crate::swarm::{PauseReason, SwarmOutcome};

const LONDON: CountedRoleModel = CountedRoleModel::BedrockLondonSonnet46;
const PRIMARY: CountedRoleModel = CountedRoleModel::OpenAi(CountedOpenAiModel::Gpt62Sol);
const SYNTHETIC_LONDON: &str = "oms199-fixture-london-separated";

fn london_key() -> LondonFixtureCredential {
    LondonFixtureCredential::new(SYNTHETIC_LONDON).unwrap()
}

fn primary_key() -> SelectedApiCredential {
    let account = SelectedOpenAiSession::new("fixture-primary".into(), MODEL.into());
    let mut header = reqwest::header::HeaderValue::from_static("Bearer fixture-primary");
    header.set_sensitive(true);
    SelectedApiCredential::new(header, &account)
}

fn consent(model: CountedRoleModel, authority: &'static str) -> RoutingConsent {
    let call = PreparedRoleCall::prepare(model, INSTRUCTIONS, TEXT, CAP).unwrap();
    RoutingConsent {
        enrollment: Enrollment {
            model,
            authority,
            revision: REVISION,
        },
        scope: InvocationScope::Exact {
            expires: Instant::now() + Duration::from_secs(45),
            roles: BTreeMap::from([(SwarmRole::Worker, call.approval)]),
        },
    }
}

fn budget() -> NativeProjectBudget {
    NativeProjectBudget::new(
        ProviderRunLimits {
            tokens: 100,
            count_requests: 4,
            generation_requests: 3,
        },
        None,
    )
    .unwrap()
}

#[test]
fn restricted_budget_london_assignment_never_reinterprets_the_primary_or_other_aws_profiles() {
    let pairs = [
        ("openai", MODEL, Some(PRIMARY)),
        ("bedrock-eu-west-2", bedrock_london::MODEL_ID, Some(LONDON)),
        ("openai", bedrock_london::MODEL_ID, None),
        ("bedrock-eu-west-2", MODEL, None),
        ("bedrock-eu-west-2", bedrock_london::NATIVE_MODEL_ID, None),
        ("bedrock-eu-west-2", "eu.anthropic.claude-sonnet-4-6", None),
        ("bedrock-us-east-1", bedrock_london::MODEL_ID, None),
    ];
    for (provider, slug, expected) in pairs {
        assert_eq!(CountedRoleModel::from_assignment(provider, slug), expected);
    }
    assert!(CountedOpenAiModel::from_slug(bedrock_london::MODEL_ID).is_none());
    assert_eq!(
        LONDON.authority(),
        format!("https://{}", bedrock_london::Route::CountTokens.host())
    );
    assert_eq!(
        LONDON.authority(),
        format!("https://{}", bedrock_london::Route::InvokeModel.host())
    );
    assert_ne!(
        bedrock_london::Route::CountTokens.host(),
        bedrock_london::Route::Availability.host()
    );
    for invalid in [
        "",
        "Bearer x",
        "fixture-primary",
        "oms199-fixture-london-",
        "oms199-fixture-london-a\r\nX: 1",
    ] {
        assert!(LondonFixtureCredential::new(invalid).is_none());
    }
}

#[tokio::test]
async fn restricted_budget_london_mismatched_credentials_peers_and_control_host_refuse_before_reservation(
) {
    let primary = NativeRoleFixture::start().await;
    let london = NativeRoleFixture::start_london().await;
    assert_ne!(primary.server().address(), london.server().address());
    let ledger = budget();
    let cases = [
        // Even an available ordinary production credential cannot enroll
        // this route, including in the test build.
        (
            LONDON,
            LONDON.authority(),
            Carrier::Official(primary_key()),
            Error::TransportUnavailable,
        ),
        (
            LONDON,
            LONDON.authority(),
            Carrier::NativeFixture(primary.peer.clone(), primary_key()),
            Error::TransportUnavailable,
        ),
        (
            LONDON,
            LONDON.authority(),
            Carrier::NativeFixture(london.peer.clone(), primary_key()),
            Error::TransportUnavailable,
        ),
        (
            LONDON,
            LONDON.authority(),
            Carrier::LondonFixture(primary.peer.clone(), london_key()),
            Error::TransportUnavailable,
        ),
        (
            PRIMARY,
            PRIMARY.authority(),
            Carrier::LondonFixture(london.peer.clone(), london_key()),
            Error::TransportUnavailable,
        ),
        (
            LONDON,
            "https://bedrock.eu-west-2.amazonaws.com",
            Carrier::LondonFixture(london.peer.clone(), london_key()),
            Error::UnsupportedScope,
        ),
    ];
    for (model, authority, carrier, expected) in cases {
        assert!(
            matches!(CountedHost::from_run(Some(consent(model, authority)), &ledger, carrier), Err(err) if err == expected)
        );
    }
    let host = CountedHost::from_run(
        Some(consent(LONDON, LONDON.authority())),
        &ledger,
        Carrier::LondonFixture(london.peer.clone(), london_key()),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    for role in [
        SwarmRole::Verifier,
        SwarmRole::Coordinator,
        SwarmRole::Reviewer,
    ] {
        assert_eq!(
            host.attempt_role(role, INSTRUCTIONS, TEXT, CAP, &cancel)
                .await,
            Err(Error::UnsupportedScope)
        );
    }
    // Even the matching synthetic key and exact bytes without a native
    // lease are not a billing or disclosure grant.
    assert_eq!(
        host.attempt(INSTRUCTIONS, TEXT, CAP, &cancel).await,
        Err(Error::NoConsent)
    );
    assert_eq!(ledger.balance().unwrap(), ledger.limits().beginning());
    assert!(primary
        .server()
        .received_requests()
        .await
        .unwrap()
        .is_empty());
    assert!(london
        .server()
        .received_requests()
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn restricted_budget_london_sealed_request_checks_origin_route_headers_and_bytes() {
    let native = NativeRoleFixture::start_london().await;
    let ledger = budget();
    let host = CountedHost::from_run(
        Some(consent(LONDON, LONDON.authority())),
        &ledger,
        Carrier::LondonFixture(native.peer.clone(), london_key()),
    )
    .unwrap();
    let call = PreparedRoleCall::prepare(LONDON, INSTRUCTIONS, TEXT, CAP).unwrap();
    let cancel = CancellationToken::new();
    let mut held = host.reserve_count(SwarmRole::Worker, CAP, &cancel).unwrap();
    let mut request = host
        .wire
        .build(held.count.take().unwrap(), call.approval.count.clone())
        .unwrap();
    assert_eq!(request.request.url().as_str(), "https://bedrock-runtime.eu-west-2.amazonaws.com/model/anthropic.claude-sonnet-4-6/count-tokens");
    assert_eq!(
        request.request.body().unwrap().as_bytes(),
        Some(call.approval.count.as_slice())
    );
    let original = request.request.url().clone();
    for wrong in [
        PRIMARY.url(Lane::Count),
        LONDON.url(Lane::Generation),
        format!(
            "https://{}{}",
            bedrock_london::Route::Availability.host(),
            bedrock_london::Route::CountTokens.path()
        ),
    ] {
        *request.request.url_mut() = reqwest::Url::parse(&wrong).unwrap();
        assert_eq!(request.check(Lane::Count), Err(Error::InvalidRequest));
    }
    *request.request.url_mut() = original;
    assert_eq!(request.check(Lane::Count), Ok(()));
    request.request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_static("Bearer forged"),
    );
    assert_eq!(request.check(Lane::Count), Err(Error::InvalidRequest));
    request
        .request
        .headers_mut()
        .remove(reqwest::header::AUTHORIZATION);
    *request.request.body_mut() = Some(reqwest::Body::from(call.approval.generation));
    assert_eq!(request.check(Lane::Count), Err(Error::InvalidRequest));
    assert!(native
        .server()
        .received_requests()
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn restricted_budget_shared_first_freeze_keeps_london_worker_identity_or_the_earlier_primary()
{
    let london_peer = NativeRoleFixture::start_london().await;
    let open_peer = NativeRoleFixture::start().await;
    for london_first in [true, false] {
        let ledger = budget();
        let london = CountedHost::from_run(
            Some(consent(LONDON, LONDON.authority())),
            &ledger,
            Carrier::LondonFixture(london_peer.peer.clone(), london_key()),
        )
        .unwrap();
        let primary = CountedHost::from_run(
            Some(consent(PRIMARY, PRIMARY.authority())),
            &ledger,
            Carrier::NativeFixture(open_peer.peer.clone(), primary_key()),
        )
        .unwrap();
        let open = (&primary, SwarmRole::Coordinator, 429);
        let foreign = (&london, SwarmRole::Worker, 403);
        let (first, later) = if london_first {
            (foreign, open)
        } else {
            (open, foreign)
        };
        // Explicit primitive-level interleaving. End-to-end receipt origin
        // is separately exercised by the owned native dispatch fixture.
        for (host, role, status) in [first, later] {
            assert_eq!(
                host.observe_wire_result::<()>(role, Err(Error::UnexpectedHttpStatus(status))),
                Err(Error::UnexpectedHttpStatus(status))
            );
        }
        let cause = ledger.first_freeze().unwrap();
        assert_eq!((cause.role, cause.model), (first.1, first.0.model));
        let outcome = cause.terminal_outcome(SwarmOutcome::Blocked {
            reason: "later sibling".into(),
        });
        assert!(
            matches!(outcome, SwarmOutcome::Paused { reason: PauseReason::ProviderRefused {role, provider_id, http_status} } if role == first.1 && provider_id == first.0.model.provider_id() && http_status == first.2)
        );
        assert!(ledger.publication_gate().is_err());
        assert!(matches!(
            later
                .0
                .reserve_count(SwarmRole::Worker, CAP, &CancellationToken::new()),
            Err(Error::Frozen)
        ));
    }
}
