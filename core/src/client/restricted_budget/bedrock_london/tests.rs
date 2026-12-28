use super::*;
use serde_json::Value;

const JSON: &str = "application/json";

fn wire(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}
fn availability() -> Value {
    json!({"modelId":MODEL_ID, "authorizationStatus":"AUTHORIZED",
        "entitlementAvailability":"AVAILABLE","regionAvailability":"AVAILABLE",
        "agreementAvailability":{"status":"AVAILABLE"}})
}
fn metadata() -> Value {
    json!({"modelDetails":{"modelId":MODEL_ID,"modelArn":FOUNDATION_ARN,
        "modelName":"a display title, not proof","providerName":"Anthropic",
        "modelLifecycle":{"status":"ACTIVE"},"inputModalities":["TEXT","IMAGE"],
        "outputModalities":["TEXT"],"inferenceTypesSupported":["PROVISIONED","ON_DEMAND"]}})
}
fn usage() -> Value {
    json!({"input_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":2})
}
fn generation() -> Value {
    json!({"id":"msg_fixture","model":NATIVE_MODEL_ID,"role":"assistant","type":"message",
        "content":[{"type":"text","text":"  中文\nnext line\t"}],"stop_reason":"end_turn",
        "stop_sequence":null, "usage":usage()})
}
fn result(v: &Value, count: u64, cap: u64) -> Result<Completion, WireError> {
    parse_completion(200, JSON, &wire(v), count, cap)
}
fn meter(v: Value, count: u64) -> Result<ProviderAttemptUsage, WireError> {
    let mut reply = generation();
    reply["usage"] = v;
    result(&reply, count, 16).map(|c| c.usage)
}

#[test]
fn only_two_fixed_hosts_and_four_exact_routes() {
    for (route, method, host, path, size) in [
        (
            Route::Availability,
            "GET",
            "bedrock.eu-west-2.amazonaws.com",
            "/foundation-model-availability/anthropic.claude-sonnet-4-6",
            16 * 1024,
        ),
        (
            Route::FoundationModel,
            "GET",
            "bedrock.eu-west-2.amazonaws.com",
            "/foundation-models/anthropic.claude-sonnet-4-6",
            16 * 1024,
        ),
        (
            Route::CountTokens,
            "POST",
            "bedrock-runtime.eu-west-2.amazonaws.com",
            "/model/anthropic.claude-sonnet-4-6/count-tokens",
            4096,
        ),
        (
            Route::InvokeModel,
            "POST",
            "bedrock-runtime.eu-west-2.amazonaws.com",
            "/model/anthropic.claude-sonnet-4-6/invoke",
            128 * 1024,
        ),
    ] {
        assert_eq!(
            (
                route.method(),
                route.host(),
                route.path(),
                route.max_response_bytes()
            ),
            (method, host, path, size)
        );
    }
    assert_eq!(REGION, "eu-west-2");
}

#[test]
fn count_wraps_identical_final_native_bytes_without_added_capabilities() {
    let system = "  SYSTEM=\nhello\u{2603}  ";
    let text = "a\\\"}]\n{\"tools\":[\"not syntax\"]}\0\t北京";
    let q = PreparedCall::new(system, text, 32).unwrap();
    let count: Value = serde_json::from_str(q.count_json()).unwrap();
    let decoded = STANDARD
        .decode(count["input"]["invokeModel"]["body"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        count,
        json!({"input":{"invokeModel":{"body":STANDARD.encode(&decoded)}}})
    );
    assert_eq!(decoded, q.invoke_json().as_bytes());
    let actual: Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(
        actual,
        json!({"anthropic_version":"bedrock-2023-05-31","system":system,"max_tokens":32,
        "messages":[{"role":"user","content":[{"type":"text","text":text}]}]})
    );
    assert_eq!(q.cap(), 32);
    let expected_count = q.count_json().as_bytes().to_vec();
    let (c, g) = q.into_bodies();
    assert_eq!((c, g), (expected_count, decoded));
    for other in [
        PreparedCall::new(system, text, 33).unwrap(),
        PreparedCall::new(system, "different", 32).unwrap(),
        PreparedCall::new("different", text, 32).unwrap(),
    ] {
        assert_ne!(
            other.count_json(),
            PreparedCall::new(system, text, 32).unwrap().count_json()
        );
    }
}

#[test]
fn reject_empty_inputs_oversize_and_unbounded_output() {
    for (a, b, max) in [
        (" ", "hello", 1),
        ("role", "\t", 1),
        ("x", "y", 0),
        ("x", "y", 64_001),
        ("x", "y", u64::MAX),
    ] {
        assert_eq!(
            PreparedCall::new(a, b, max).err(),
            Some(WireError::InvalidRequest)
        );
    }
    let t = "x".repeat(MAX_TEXT_BYTES - 1);
    assert!(PreparedCall::new("i", &t, 1).is_ok());
    assert!(PreparedCall::new("i", &t, 64_000).is_ok());
    assert!(PreparedCall::new("双", &t, 8).is_err());
}

#[test]
fn exact_http_success_mime_and_size_precede_model_data() {
    for route in [
        Route::Availability,
        Route::FoundationModel,
        Route::CountTokens,
        Route::InvokeModel,
    ] {
        for status in [201, 206, 301, 400, 403, 429, 500] {
            assert_eq!(
                route.check_response_head(status, JSON),
                Err(WireError::HttpStatus(status))
            );
        }
        for media in [
            "text/event-stream",
            "application/x-amz-json-1.1",
            "application/json; charset=latin1",
            "application/json,text/html",
            "application/json; charset=utf-8; charset=utf-8",
            "application/json\r\n",
            "application/json;",
        ] {
            assert_eq!(
                route.check_response_head(200, media),
                Err(WireError::MediaType)
            );
        }
        for media in [
            JSON,
            " application/json ",
            "APPLICATION/JSON; CHARSET = \"UTF-8\"",
        ] {
            assert_eq!(route.check_response_head(200, media), Ok(()));
        }
        let bytes = vec![b' '; route.max_response_bytes() + 1];
        assert!(matches!(
            route.decode::<CountReply>(200, JSON, &bytes, WireError::InvalidCount),
            Err(WireError::BodyTooLarge)
        ));
    }
    assert_eq!(
        check_availability(403, JSON, &wire(&availability())),
        Err(WireError::HttpStatus(403))
    );
    assert_eq!(
        parse_completion(429, JSON, &wire(&generation()), 3, 16).err(),
        Some(WireError::HttpStatus(429))
    );
}

#[test]
fn availability_requires_each_same_model_fact_and_rejects_ambiguous_rows() {
    assert_eq!(
        check_availability(200, JSON, &wire(&availability())),
        Ok(())
    );
    for (k, bad) in [
        ("modelId", json!("eu.anthropic.claude-sonnet-4-6")),
        ("authorizationStatus", json!("NOT_AUTHORIZED")),
        ("entitlementAvailability", json!("NOT_AVAILABLE")),
        ("regionAvailability", json!("NOT_AVAILABLE")),
        ("agreementAvailability", json!({"status":"PENDING"})),
        (
            "agreementAvailability",
            json!({"status":"AVAILABLE","errorMessage":"opaque private error"}),
        ),
        ("agreementAvailability", json!(["AVAILABLE", null])),
    ] {
        let mut data = availability();
        data[k] = bad;
        assert_eq!(
            check_availability(200, JSON, &wire(&data)),
            Err(WireError::InvalidControl)
        );
        data.as_object_mut().unwrap().remove(k);
        assert_eq!(
            check_availability(200, JSON, &wire(&data)),
            Err(WireError::InvalidControl)
        );
    }
    let dup = availability().to_string().replace(
        "\"AUTHORIZED\"",
        "\"NOT_AUTHORIZED\",\"authorizationStatus\":\"AUTHORIZED\"",
    );
    assert_eq!(
        check_availability(200, JSON, dup.as_bytes()),
        Err(WireError::InvalidControl)
    );
    assert_eq!(
        check_availability(200, JSON, &wire(&metadata())),
        Err(WireError::InvalidControl)
    );
}

#[test]
fn require_matching_london_foundation_arn_active_lifecycle_and_on_demand_text() {
    assert_eq!(
        check_foundation_model(200, JSON, &wire(&metadata())),
        Ok(())
    );
    for (field, bad) in [
        (
            "modelArn",
            json!(FOUNDATION_ARN.replace("eu-west-2", "eu-west-1")),
        ),
        (
            "modelArn",
            json!(FOUNDATION_ARN.replace("::foundation-model", ":123456789012:inference-profile")),
        ),
        ("modelId", json!("global.anthropic.claude-sonnet-4-6")),
        ("modelLifecycle", json!({"status":"LEGACY"})),
        ("modelLifecycle", json!(["ACTIVE"])),
        ("inferenceTypesSupported", json!(["PROVISIONED"])),
        ("inferenceTypesSupported", json!("ON_DEMAND")),
        ("inputModalities", json!(["IMAGE"])),
        ("outputModalities", json!([])),
        ("providerName", json!("a display claim")),
    ] {
        let mut v = metadata();
        v["modelDetails"][field] = bad;
        assert_eq!(
            check_foundation_model(200, JSON, &wire(&v)),
            Err(WireError::InvalidControl)
        );
    }
    for field in [
        "modelArn",
        "modelId",
        "modelLifecycle",
        "inferenceTypesSupported",
        "inputModalities",
        "outputModalities",
    ] {
        let mut v = metadata();
        v["modelDetails"].as_object_mut().unwrap().remove(field);
        assert_eq!(
            check_foundation_model(200, JSON, &wire(&v)),
            Err(WireError::InvalidControl)
        );
    }
}

#[test]
fn token_count_is_a_single_bounded_named_positive_integer() {
    assert_eq!(parse_count(200, JSON, br#"{"inputTokens":7}"#), Ok(7));
    for bad in [
        "{}",
        "[7]",
        r#"{"inputTokens":1.5}"#,
        r#"{"inputTokens":0}"#,
        r#"{"inputTokens":"7"}"#,
        r#"{"inputTokens":-1}"#,
        r#"{"inputTokens":936001}"#,
        r#"{"inputTokens":2,"inputTokens":7}"#,
        r#"{"inputTokens":3}{}"#,
        r#"{"object":"response.input_tokens","input_tokens":3}"#,
        r#"{"inputTokens":7"#,
    ] {
        assert_eq!(
            parse_count(200, JSON, bad.as_bytes()),
            Err(WireError::InvalidCount)
        );
    }
}

#[test]
fn only_one_complete_inert_text_block_from_the_pinned_native_model() {
    let c = result(&generation(), 3, 2).unwrap();
    assert_eq!(
        (c.id.as_str(), c.text.as_str()),
        ("msg_fixture", "  中文\nnext line\t")
    );
    assert_eq!(
        c.usage,
        ProviderAttemptUsage {
            input_tokens: 3,
            output_tokens: 2,
            ..ProviderAttemptUsage::default()
        }
    );
    for (k, bad) in [
        ("type", json!("error")),
        ("role", json!("user")),
        ("id", json!("line\nbreak")),
        ("stop_reason", json!("refusal")),
        ("stop_reason", json!("max_tokens")),
        ("stop_reason", json!("tool_use")),
        ("stop_reason", json!("stop_sequence")),
        ("stop_reason", json!("model_context_window_exceeded")),
        ("stop_sequence", json!("stop")),
        ("stop_details", json!({"type":"refusal"})),
        ("content", json!([{"type":"tool_use","input":{}}])),
        ("content", json!([])),
        (
            "content",
            json!([{"type":"text","text":"yes"},{"type":"text","text":"two"}]),
        ),
        ("content", json!([{"type":"text","text":"  "}])),
        ("content", json!([["text", "positional"]])),
        (
            "content",
            json!([{"type":"text","text":"x","input":{"tool":"not allowed"}}]),
        ),
    ] {
        let mut reply = generation();
        reply[k] = bad;
        assert_eq!(
            result(&reply, 3, 16).err(),
            Some(WireError::InvalidCompletion)
        );
    }
    for other in [
        MODEL_ID,
        "claude-sonnet-latest",
        "eu.anthropic.claude-sonnet-4-6",
    ] {
        let mut reply = generation();
        reply["model"] = json!(other);
        assert_eq!(result(&reply, 3, 16).err(), Some(WireError::InvalidUsage));
    }
    let mut reply = generation();
    reply["content"][0]["text"] = "x".repeat(MAX_OUTPUT_BYTES + 1).into();
    assert_eq!(result(&reply, 3, 16).err(), Some(WireError::OversizedText));
    assert_eq!(
        parse_completion(200, JSON, b"[]", 3, 16).err(),
        Some(WireError::InvalidCompletion)
    );
    let mut doubled = generation().to_string();
    doubled.push_str(&generation().to_string());
    assert_eq!(
        parse_completion(200, JSON, doubled.as_bytes(), 3, 16).err(),
        Some(WireError::InvalidCompletion)
    );
}

#[test]
fn gross_usage_counts_reads_and_writes_once_and_never_invents_a_write_price() {
    let u = json!({"input_tokens":3,"output_tokens":2,"cache_creation_input_tokens":6,"cache_read_input_tokens":9,
        "cache_creation":{"ephemeral_5m_input_tokens":2,"ephemeral_1h_input_tokens":4}});
    assert_eq!(
        meter(u.clone(), 18),
        Ok(ProviderAttemptUsage {
            input_tokens: 18,
            output_tokens: 2,
            cached_input_tokens: 9,
            cache_pricing_incomplete: true
        })
    );
    // Treating either the hits as an input subset or the TTLs as a second charge is wrong.
    for wrong in [3, 9, 12, 15, 24] {
        assert_eq!(meter(u.clone(), wrong), Err(WireError::InvalidUsage));
    }
    let mut read = usage();
    read["cache_read_input_tokens"] = 9.into();
    let s = meter(read, 12).unwrap();
    assert_eq!(
        (
            s.input_tokens,
            s.cached_input_tokens,
            s.cache_pricing_incomplete
        ),
        (12, 9, false)
    );
    for field in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
        let mut v = usage();
        v.as_object_mut().unwrap().remove(field);
        assert!(meter(v.clone(), 3).unwrap().cache_pricing_incomplete);
        assert_eq!(meter(v, 4), Err(WireError::InvalidUsage));
    }
    // Absent gross write telemetry: never manufacture a tariff or impute the unexplained gap.
    let missing = json!({"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":0,
        "cache_creation":{"ephemeral_5m_input_tokens":4}});
    assert!(meter(missing.clone(), 7).unwrap().cache_pricing_incomplete);
    assert_eq!(meter(missing, 8), Err(WireError::InvalidUsage));
}

#[test]
fn reject_bad_usage_shape_tier_contradictions_overflow_unknown_charges_and_hard_cap() {
    for u in [
        json!([3, 0, 0, 2]),
        json!({}),
        json!({"input_tokens":"3","output_tokens":2}),
        json!({"input_tokens":3,"output_tokens":0}),
        json!({"input_tokens":3,"output_tokens":17}),
        json!({"input_tokens":3,"output_tokens":2,"cache_creation":[0,0]}),
        json!({"input_tokens":3,"output_tokens":2,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1}}),
        json!({"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":2,"cache_creation":{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":0}}),
        json!({"input_tokens":3,"output_tokens":2,"cache_creation":{"ephemeral_5m_input_tokens":u64::MAX,"ephemeral_1h_input_tokens":2}}),
        json!({"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":u64::MAX}),
        json!({"input_tokens":3,"output_tokens":2,"service_tier":"priority"}),
        json!({"input_tokens":3,"output_tokens":2,"server_tool_use":{"web_search_requests":99}}),
    ] {
        assert_eq!(meter(u, 3), Err(WireError::InvalidUsage));
    }
    for (count, cap) in [(3, 1), (3, 0), (3, 64_001), (0, 2)] {
        assert_eq!(
            result(&generation(), count, cap).err(),
            Some(WireError::InvalidUsage)
        );
    }
    let mut reply = generation();
    reply.as_object_mut().unwrap().remove("usage");
    assert_eq!(result(&reply, 3, 16).err(), Some(WireError::UsageMissing));
    reply["usage"] = Value::Null;
    assert_eq!(result(&reply, 3, 16).err(), Some(WireError::UsageMissing));
    let dup = generation().to_string().replace(
        "\"input_tokens\":3",
        "\"input_tokens\":999,\"input_tokens\":3",
    );
    assert_eq!(
        parse_completion(200, JSON, dup.as_bytes(), 3, 16).err(),
        Some(WireError::InvalidUsage)
    );
}
