use super::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

const HASH: &str = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
const BINARY: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

fn input() -> Input<'static> {
    Input {
        op: "check",
        schema: 1,
        id: "1234567890abcdef1234567890abcdef",
        base: BASE,
        snapshot: HASH,
        path: PATH,
        source_sha: BINARY,
        source: "private code",
    }
}
fn report(q: &Input<'_>) -> Value {
    json!({"v":1,"op":"result","id":q.id,"snapshot":q.snapshot,"source_sha":q.source_sha,
        "base":BASE,"outcome":"passed","code":"passed","artifact":BINARY})
}
fn classified(v: &Value) -> FixedLoginResult {
    classify(&serde_json::to_vec(v).unwrap(), &input())
}
fn is_blocked(r: &FixedLoginResult) -> bool {
    matches!(r, FixedLoginResult::Blocked(_))
}

#[test]
fn metadata_probe_has_no_project_or_source_and_requires_exact_enrollment() {
    assert_eq!(
        serde_json::from_slice::<Value>(HELLO).unwrap(),
        json!({"op":"hello","schema":1})
    );
    let ready = json!({"v":1,"op":"ready","recipe":"oms-login-v1","base":BASE,"runtime_s":2880});
    assert!(matches_ready(&serde_json::to_vec(&ready).unwrap()));
    for (key, value) in [
        ("v", json!(2)),
        ("op", json!("result")),
        ("base", json!("main")),
        ("recipe", json!("user-script")),
        ("runtime_s", json!(120)),
        ("extra", json!(true)),
    ] {
        let mut bad = ready.clone();
        bad[key] = value;
        assert!(!matches_ready(&serde_json::to_vec(&bad).unwrap()), "{key}");
    }
}

#[test]
fn fake_transport_proves_wire_binding_only_never_native_rust_behavior() {
    let r = report(&input());
    let FixedLoginResult::Passed(msg) = classified(&r) else {
        panic!("not parsed")
    };
    assert!(msg.contains(BINARY) && msg.contains(input().id) && !msg.contains(input().source));
    for (key, value) in [
        ("id", json!("00000000000000000000000000000000")),
        ("snapshot", json!(BINARY)),
        ("source_sha", json!(HASH)),
        ("base", json!("another base")),
        ("v", json!(0)),
        ("op", json!("ready")),
        ("code", json!("lost-startup-preference")),
        ("artifact", json!("process said ok")),
        ("artifact", Value::Null),
        ("stdout", json!("arbitrary project text")),
    ] {
        let mut bad = r.clone();
        bad[key] = value;
        assert!(is_blocked(&classified(&bad)), "{key}");
    }
    let missing = |key: &str| {
        let mut bad = r.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert!(is_blocked(&classified(&bad)), "missing {key}");
    };
    for key in ["id", "snapshot", "artifact", "code", "base", "source_sha"] {
        missing(key);
    }
    let dup = serde_json::to_string(&r)
        .unwrap()
        .replacen('{', "{\"id\":\"first\",", 1);
    assert!(is_blocked(&classify(dup.as_bytes(), &input())));
}

#[test]
fn application_failure_is_not_infrastructure_failure() {
    let mut v = report(&input());
    v["outcome"] = json!("failed");
    v["code"] = json!("lost-startup-preference");
    assert!(matches!(classified(&v), FixedLoginResult::Failed(_)));
    v["artifact"] = Value::Null;
    assert!(is_blocked(&classified(&v)));
    v["code"] = json!("compile-failed");
    assert!(matches!(classified(&v), FixedLoginResult::Failed(_)));
    for code in [
        "invalid",
        "oracle-failed",
        "timeout",
        "unavailable",
        "unknown",
    ] {
        v["outcome"] = json!("blocked");
        v["code"] = json!(code);
        assert!(is_blocked(&classified(&v)), "{code}");
    }
    v["code"] = json!("cancelled");
    assert_eq!(classified(&v), FixedLoginResult::Cancelled);
}

#[test]
fn unix_frame_is_one_capped_terminated_line_and_a_joined_eof() {
    fn framed(bytes: Vec<u8>) -> Result<Vec<u8>, WireError> {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || {
            let mut req = [0u8; 3];
            peer.read_exact(&mut req).unwrap();
            assert_eq!(&req, b"hi\n");
            // EOF only after full response; a reply never ends on a chunk boundary.
            for chunk in bytes.chunks(7) {
                if peer.write_all(chunk).is_err() {
                    break;
                }
            }
        });
        let res = exchange(
            &mut client,
            b"hi\n",
            Instant::now() + Duration::from_secs(2),
            &|| false,
        );
        drop(client);
        t.join().unwrap();
        res
    }
    assert_eq!(
        framed(b"{\"ok\":true}\n".to_vec()).unwrap(),
        b"{\"ok\":true}"
    );
    for bytes in [
        vec![],
        b"{}".to_vec(),
        b"{}\n{}\n".to_vec(),
        b"{}\n ".to_vec(),
        vec![b'x'; 4097],
    ] {
        assert_eq!(framed(bytes), Err(WireError::Invalid));
    }
}

#[test]
fn candidate_is_not_sent_on_precancel_and_revocation_closes_pending_stream() {
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    assert_eq!(
        exchange(
            &mut client,
            b"secret\n",
            Instant::now() + Duration::from_secs(1),
            &|| true
        ),
        Err(WireError::Stopped)
    );
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0; 8]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    peer.set_nonblocking(false).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let worker = Arc::clone(&stop);
    let t = thread::spawn(move || {
        let mut data = [0; 4];
        peer.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"run\n");
        worker.store(true, Ordering::Release);
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    });
    let start = Instant::now();
    assert_eq!(
        exchange(
            &mut client,
            b"run\n",
            start + Duration::from_secs(4),
            &|| stop.load(Ordering::Acquire)
        ),
        Err(WireError::Stopped)
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    client.shutdown(Shutdown::Both).unwrap();
    drop(client);
    t.join().unwrap();
}

#[test]
fn slow_partial_response_without_retirement_cannot_succeed() {
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    peer.write_all(b"{}\n").unwrap();
    let deadline = Instant::now() + Duration::from_millis(90);
    assert_eq!(
        exchange(&mut client, b"x\n", deadline, &|| false),
        Err(WireError::Timeout)
    );
}

#[test]
fn project_enrollment_matches_exact_bounded_directory_identity_not_a_lookalike() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let m = fs::symlink_metadata(root.path()).unwrap();
    let mut record = json!({"path":root.path(),"device":m.dev(),"inode":m.ino()});
    let matches = |record: &Value, p: &Path| {
        registration_matches(&serde_json::to_vec(record).unwrap(), p, (m.dev(), m.ino()))
    };
    assert!(matches(&record, root.path()));
    assert!(!matches(&record, other.path()));
    record["inode"] = json!(m.ino().wrapping_add(1));
    assert!(!matches(&record, root.path()));
    record["inode"] = json!(m.ino());
    record["extra"] = json!("project cannot enroll itself");
    assert!(!matches(&record, root.path()));
    let link = other.path().join("alias");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    let record = json!({"path":link,"device":m.dev(),"inode":m.ino()});
    assert!(!matches(&record, &link));
}

#[test]
fn same_connection_requires_fresh_recipe_and_current_enrollment_before_disclosure() {
    use std::io::{BufRead, BufReader};
    for (bad_field, still_enrolled) in [
        (Some(("base", "main")), true),
        (Some(("id", "expired")), true),
        (Some(("recipe", "other")), true),
        (None, false),
        (None, true),
    ] {
        let (mut client, peer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            // This is only a local wire unit test, not an application checker.
            let mut reader = BufReader::new(peer);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let hello: Value = serde_json::from_str(&first).unwrap();
            let q = input();
            assert_eq!(hello, json!({"op":"begin","schema":1,"id":q.id}));
            assert!(!first.contains(q.source) && !first.contains(q.snapshot));
            let mut ack = json!({"v":1,"op":"admitted","id":q.id,"recipe":"oms-login-v1",
                "base":BASE,"runtime_s":RUNTIME_S});
            if let Some((key, val)) = bad_field {
                ack[key] = json!(val);
            }
            writeln!(reader.get_mut(), "{ack}").unwrap();
            let mut second = String::new();
            let n = reader.read_line(&mut second).unwrap();
            if bad_field.is_some() || !still_enrolled {
                assert_eq!(n, 0, "source reached unadmitted/retired endpoint");
            } else {
                let received: Value = serde_json::from_str(&second).unwrap();
                assert_eq!(received, serde_json::to_value(&q).unwrap());
                writeln!(reader.get_mut(), "{}", report(&q)).unwrap();
            }
        });
        let result = admitted(
            &mut client,
            &input(),
            &|| false,
            || still_enrolled,
            Instant::now() + Duration::from_secs(2),
            Instant::now() + Duration::from_secs(3),
        );
        drop(client);
        worker.join().unwrap();
        if bad_field.is_some() || !still_enrolled {
            assert_eq!(result, Err(WireError::Invalid));
        } else {
            assert!(matches!(
                classify(&result.unwrap(), &input()),
                FixedLoginResult::Passed(_)
            ));
        }
    }
}

#[test]
fn admission_cannot_extend_short_launch_authorization() {
    use std::io::{BufRead, BufReader};
    let (mut client, peer) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        let mut reader = BufReader::new(peer);
        let mut meta = String::new();
        reader.read_line(&mut meta).unwrap();
        let first: Value = serde_json::from_str(&meta).unwrap();
        assert_eq!(first["op"], "begin");
        assert!(!meta.contains(input().source));
        // Reply ready immediately. The registration read below deliberately
        // occupies the rest of the initial, short dispatch window.
        let ack = json!({"v":1,"op":"admitted","id":input().id,"recipe":"oms-login-v1",
            "base":BASE,"runtime_s":RUNTIME_S});
        writeln!(reader.get_mut(), "{ack}").unwrap();
        let mut unapproved = String::new();
        assert_eq!(reader.read_line(&mut unapproved).unwrap(), 0);
    });
    let start = Instant::now();
    let launch = start + Duration::from_millis(150);
    let r = admitted(
        &mut client,
        &input(),
        &|| false,
        || {
            thread::sleep(Duration::from_millis(170));
            true
        },
        launch,
        start + Duration::from_secs(4),
    );
    assert_eq!(r, Err(WireError::Timeout));
    drop(client);
    worker.join().unwrap();
}

#[test]
fn registering_a_replacement_at_the_same_path_cannot_admit_earlier_private_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("project");
    // These must be two freshly created directory identities, not existing
    // directories silently accepted by recursive creation.
    fs::DirBuilder::new().create(&path).unwrap();
    let original = File::open(&path).unwrap(); // held from the user's original permit
    let before = original.metadata().unwrap();
    fs::rename(&path, temp.path().join("original")).unwrap();
    fs::DirBuilder::new().create(&path).unwrap();
    let after = fs::symlink_metadata(&path).unwrap();
    let record =
        serde_json::to_vec(&json!({"path":path,"device":after.dev(),"inode":after.ino()})).unwrap();
    assert!(registration_matches(
        &record,
        &path,
        (after.dev(), after.ino())
    ));
    assert!(!registration_matches(
        &record,
        &path,
        (before.dev(), before.ino())
    ));
}
