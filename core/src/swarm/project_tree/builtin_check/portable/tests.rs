use super::super::{
    portable_record_parts, BuiltinCheckKind, BuiltinProjectCheck, CheckDeadline, CheckStatus,
};
use super::*;
use tokio_util::sync::CancellationToken;

#[test]
fn actual_json_parser_rejects_invalid_and_missing_documents_without_echoing_bytes() {
    let owner = CancellationToken::new();
    let external = CancellationToken::new();
    let deadline = CheckDeadline::new(Instant::now() + Duration::from_secs(5));
    let stopping = ProjectCheckCancellation {
        owner: &owner,
        external: &external,
        session: None,
        deadline: Some(&deadline),
    };
    for (source, wanted) in [
        (
            Some(r#"{"name":"ordinary","array":[1,true,null]}"#),
            CheckStatus::Passed,
        ),
        (Some("42"), CheckStatus::Passed),
        (Some(""), CheckStatus::Failed),
        (Some("{\"private-synthetic-marker\":}"), CheckStatus::Failed),
        (Some("{} {}"), CheckStatus::Failed),
        (Some("[1,]"), CheckStatus::Failed),
        (None, CheckStatus::Failed),
    ] {
        let (actual, output) =
            portable_record_parts(PortableRecipe::json().run(source, &stopping).unwrap());
        assert_eq!(actual, wanted);
        assert!(!output.contains("private-synthetic-marker"));
    }
    external.cancel();
    assert!(PortableRecipe::json().run(Some("{}"), &stopping).is_err());
}

#[test]
fn pure_js_numbers_are_precise_or_explicitly_refused() {
    for raw in [
        "1",
        "1.0",
        "1e0",
        "-0.00",
        "0.125",
        "9007199254740991",
        "-9007199254740991",
    ] {
        assert!(supported_number(raw), "{raw}");
    }
    for raw in [
        "9007199254740992",
        "9007199254740993",
        "-9007199254740992",
        "9007199254740990.9",
        "1.00000000000000001",
        "1e-400",
    ] {
        assert!(!supported_number(raw), "{raw}");
        assert!(
            BuiltinProjectCheck::javascript(
                "logic.js".into(),
                &format!("[{{\"input\":0,\"expected\":{{\"n\":[{raw}]}}}}]")
            )
            .is_err(),
            "{raw}"
        );
    }
    let a = serde_json::from_str(r#"{"nested":[1.0,{"n":1e0},0.125,-0.0]}"#).unwrap();
    let b = serde_json::from_str(r#"{"nested":[1,{"n":1},0.125,0]}"#).unwrap();
    assert!(equal_json(&a, &b));
    assert!(supported_json_numbers(
        r#"{"string":"9007199254740993 \"text\" -9e500","number":1.0}"#
    ));
    let owner = CancellationToken::new();
    let external = CancellationToken::new();
    let deadline = CheckDeadline::new(Instant::now() + Duration::from_secs(30));
    let stopping = ProjectCheckCancellation {
        owner: &owner,
        external: &external,
        session: None,
        deadline: Some(&deadline),
    };
    let recipe = BuiltinProjectCheck::javascript(
        "logic.js".into(),
        r#"[{"input":1e0,"expected":{"n":[1.0,9007199254740991]}}]"#,
    )
    .unwrap();
    let BuiltinCheckKind::Portable(portable) = recipe.kind else {
        panic!("JS recipe")
    };
    for (source, expected_status) in [
        (
            "raw => JSON.stringify({n:[JSON.parse(raw),Number.MAX_SAFE_INTEGER]})",
            CheckStatus::Passed,
        ),
        (
            r#"raw => '{"n":[1e0,9007199254740991]}'"#,
            CheckStatus::Passed,
        ),
        (
            r#"raw => '{"n":[1.00000000000000001,9007199254740991]}'"#,
            CheckStatus::Failed,
        ),
        (
            r#"raw => '{"n":[1,9007199254740992]}'"#,
            CheckStatus::Failed,
        ),
    ] {
        let (status, report) =
            portable_record_parts(portable.run(Some(source), &stopping).unwrap());
        assert_eq!(status, expected_status, "{source}: {report}");
    }
}

#[test]
fn actual_pure_js_vectors_use_fresh_vm_and_reject_spurious_passes() {
    let owner = CancellationToken::new();
    let external = CancellationToken::new();
    let check = BuiltinProjectCheck::javascript(
        "logic.js".into(),
        r#"[{"input":2,"expected":4},{"input":5,"expected":10}]"#,
    )
    .unwrap();
    let BuiltinCheckKind::Portable(portable) = check.kind else {
        panic!("JS recipe")
    };
    for (source, wanted) in [
        ("raw => JSON.stringify(JSON.parse(raw) * 2)", CheckStatus::Passed),
        ("raw => JSON.stringify(JSON.parse(raw) + 2)", CheckStatus::Failed),
        ("raw => 4", CheckStatus::Failed),
        ("async raw => JSON.stringify(JSON.parse(raw) * 2)", CheckStatus::Failed),
        ("raw => { throw new Error('private-marker') }", CheckStatus::Failed),
        ("raw => 'x'.repeat(4097)", CheckStatus::Failed),
        ("raw => { Promise.resolve().then(() => 1); return JSON.stringify(JSON.parse(raw)*2) }", CheckStatus::Failed),
        ("raw => { globalThis.seen = (globalThis.seen || 0) + 1; return JSON.stringify(JSON.parse(raw)*2*seen) }", CheckStatus::Passed),
        ("raw => { if (typeof tools !== 'undefined' || typeof require !== 'undefined' || typeof process !== 'undefined' || typeof fetch !== 'undefined') throw new Error('unavailable capability'); return JSON.stringify(JSON.parse(raw)*2) }", CheckStatus::Passed),
    ] {
        let deadline = CheckDeadline::new(Instant::now() + Duration::from_secs(30));
        let stopping = ProjectCheckCancellation { owner: &owner, external: &external, session: None, deadline: Some(&deadline) };
        let (status, report) = portable_record_parts(portable.run(Some(source), &stopping).unwrap());
        assert_eq!(status, wanted, "{source}: {report}");
        assert!(!report.contains("private-marker"));
    }
    let deadline = CheckDeadline::new(Instant::now() + Duration::from_millis(100));
    let stopping = ProjectCheckCancellation {
        owner: &owner,
        external: &external,
        session: None,
        deadline: Some(&deadline),
    };
    let started = Instant::now();
    assert!(portable
        .run(Some("raw => { while(true) {} }"), &stopping)
        .is_err());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "infinite guest joined too late"
    );
    let deadline = CheckDeadline::new(Instant::now() + Duration::from_secs(30));
    let stopping = ProjectCheckCancellation {
        owner: &owner,
        external: &external,
        session: None,
        deadline: Some(&deadline),
    };
    let token = external.clone();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        token.cancel();
    });
    let started = Instant::now();
    assert!(portable
        .run(Some("raw => { while(true) {} }"), &stopping)
        .is_err());
    cancel.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancelled guest joined too late"
    );
}

#[test]
fn portable_check_rejects_retired_owner_session_operation_and_absolute_deadline() {
    for recipe in [
        PortableRecipe::json(),
        PortableRecipe::javascript(r#"[{"input":1,"expected":1}]"#).unwrap(),
    ] {
        let source = if recipe.javascript_oracle().is_some() {
            "raw => raw"
        } else {
            "{}"
        };
        for reason in 0..4 {
            let owner = CancellationToken::new();
            let operation = CancellationToken::new();
            let session = CancellationToken::new();
            let deadline = CheckDeadline::new(if reason == 3 {
                Instant::now()
            } else {
                Instant::now() + Duration::from_secs(30)
            });
            match reason {
                0 => owner.cancel(),
                1 => operation.cancel(),
                2 => session.cancel(),
                _ => {}
            }
            let stopping = ProjectCheckCancellation {
                owner: &owner,
                external: &operation,
                session: Some(&session),
                deadline: Some(&deadline),
            };
            assert!(
                recipe.run(Some(source), &stopping).is_err(),
                "reason {reason}"
            );
        }
        let owner = CancellationToken::new();
        let operation = CancellationToken::new();
        let deadline = CheckDeadline::new(Instant::now() + Duration::from_secs(30));
        let stopping = ProjectCheckCancellation {
            owner: &owner,
            external: &operation,
            session: None,
            deadline: Some(&deadline),
        };
        assert!(recipe
            .run(Some(&"x".repeat(MAX_FILE_BYTES + 1)), &stopping)
            .is_err());
    }
}
