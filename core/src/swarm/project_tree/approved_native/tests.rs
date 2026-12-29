//! Portable intake is pure data; these tests do not execute or enroll any
//! program. The Linux end-to-end exercises a real installed offline tool.
use super::*;

fn example() -> serde_json::Value {
    serde_json::json!({
        "program":{"path":"/usr/bin/mawk","sha256":"a".repeat(64)},
        "argv":["-f","/work/rules.awk"],"cwd":"/work","inputs":["rules.awk"],
        "runtime":[],"cases":[{"stdin":"9\n","expected_stdout":"18\n"}],"timeout_ms":800
    })
}

#[test]
fn canonical_host_oracle_is_bound_and_debug_does_not_disclose_it() {
    let v = example();
    let recipe = ApprovedNativeCheck::new("rules.awk", &v.to_string()).unwrap();
    let spaced = serde_json::to_string_pretty(&v).unwrap();
    let rest = format!("{spaced} --budget 60 fix business rule");
    let (again, next) = ApprovedNativeCheck::prefix("rules.awk", &rest).unwrap();
    assert_eq!(recipe, again);
    assert_eq!(next, "--budget 60 fix business rule");
    assert!(recipe.manifest().contains("expected_stdout"));
    assert!(!format!("{recipe:?}").contains("expected_stdout"));
    assert_eq!(recipe.case_count(), 1);
    let mut altered = v;
    altered["cases"][0]["expected_stdout"] = "17\n".into();
    let different = ApprovedNativeCheck::new("rules.awk", &altered.to_string()).unwrap();
    assert_ne!(recipe.digest(), different.digest());
}

#[test]
fn enrollment_rejects_partial_names_ambient_input_commands_and_self_attestation() {
    let base = example();
    let invalid = [
        ("/program/path", serde_json::json!("/usr/bin/sh")),
        (
            "/program/path",
            serde_json::json!("/tmp/unregistered-checker"),
        ),
        ("/program/sha256", serde_json::json!("a".repeat(63))),
        (
            "/argv",
            serde_json::json!(["-c", "run-anything", "/work/rules.awk"]),
        ),
        ("/cwd", serde_json::json!("/home")),
        ("/inputs", serde_json::json!(["secret.key", "rules.awk"])),
        ("/inputs", serde_json::json!(["other.txt"])),
        ("/inputs", serde_json::json!(["rules.awk", "RULES.awk"])),
        ("/cases", serde_json::json!([])),
        ("/cases/0/expected_stdout", serde_json::json!("")),
        ("/timeout_ms", serde_json::json!(30_001)),
        (
            "/runtime",
            serde_json::json!([{"path":"/etc/shadow","mount":"/lib/libfake.so","sha256":"b".repeat(64)}]),
        ),
    ];
    for (pointer, value) in invalid {
        let mut v = base.clone();
        *v.pointer_mut(pointer).unwrap() = value;
        assert!(
            ApprovedNativeCheck::new("rules.awk", &v.to_string()).is_err(),
            "{pointer}"
        );
    }
    let mut extra = base.clone();
    extra["allow_network"] = true.into();
    assert!(ApprovedNativeCheck::new("rules.awk", &extra.to_string()).is_err());
    assert!(ApprovedNativeCheck::prefix("rules.awk", &format!("{base}trailing")).is_err());
}

#[test]
fn primary_is_separately_bound_even_for_identical_multifile_manifest() {
    use super::super::builtin_check::BuiltinProjectCheck;
    let home = dirs::home_dir().expect("fixture needs a home identity; it does not read the home");
    let mut v = example();
    v["program"]["path"] = home
        .join(".local/lib/oms/approved-checkers/rules-test")
        .to_string_lossy()
        .into_owned()
        .into();
    v["inputs"] = serde_json::json!(["first.txt", "second.txt"]);
    v["argv"] = serde_json::json!(["/work/first.txt", "/work/second.txt"]);
    let json = v.to_string();
    let a = BuiltinProjectCheck::approved_native("first.txt".into(), &json).unwrap();
    let b = BuiltinProjectCheck::approved_native("second.txt".into(), &json).unwrap();
    // Same displayed canonical manifest SHA, but never interchangeable offers
    // or completed records: accept_check_job matches both name AND command.
    assert_ne!(a, b);
    assert_eq!(
        a.native_manifest().unwrap().1,
        b.native_manifest().unwrap().1
    );
    assert_ne!(a.planned().name, b.planned().name);
    assert_ne!(a.planned().command, b.planned().command);
}

#[test]
fn only_same_directory_version_spellings_are_eligible_for_soname_validation() {
    let image = |mount: &str| RuntimeImage {
        path: "/usr/lib/x86_64-linux-gnu/libexample.so.1.2.3".into(),
        mount: mount.into(),
        sha256: "a".repeat(64),
    };
    assert!(permitted_image_mount(&image(
        "/lib/x86_64-linux-gnu/libexample.so.1"
    )));
    for other in [
        "/lib/other/libexample.so.1",
        "/lib/x86_64-linux-gnu/libwrong.so.1",
        "/lib/x86_64-linux-gnu/libexample.so.2",
        "/home/libexample.so.1",
    ] {
        assert!(!permitted_image_mount(&image(other)));
    }
}
