//! Positive witness for the actual native terminal transaction. This entire
//! module and its sealed local HTTP peer are absent from release. The parent
//! PTY drives the terminal; this module cannot generate approval input.
use super::{Options, Surface, Wire};
use crate::client::restricted_budget::{NativeRoleFixture, MINI_MODEL, MODEL};
use crate::swarm::{BuiltinProjectCheck, ProjectSelection, SwarmRunOverrides};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use wiremock::{
    matchers::{method, path},
    Mock, Request, Respond, ResponseTemplate,
};

const FILE: &str = "logic.js";
const VECTORS: &str = r#"[{"input":2,"expected":4},{"input":5,"expected":10},{"input":"PRIVATE_ORACLE_INPUT_199","expected":"ok"}]"#;
const INERT: &str = "inert-oms199-driver-never-a-provider-key";
const BAD: &str = "raw => JSON.stringify(9)\n";
const FIXED: &str = "raw => { const n = JSON.parse(raw); return JSON.stringify(typeof n === 'number' ? n * 2 : 'ok'); }\n";

const AWK: &str = "rules.awk";
const AWK_BAD: &str = "{ print $1 * 3 }\n";
const AWK_GOOD: &str = "{ print $1 * 2 }\n";
fn native(mode: &str) -> bool {
    matches!(
        mode,
        "native_repair" | "native_old-approval" | "native_missing-runtime" | "native_fork-repair"
    )
}

fn awk_selection(home: &std::path::Path, mode: &str) -> ProjectSelection {
    // Pure fixture construction. No host path, library or project file is
    // opened here. The exact fixed paths and cases are not routing options.
    let raw = std::env::var("OMS199_DRIVER_AWK_SPEC").unwrap();
    assert!(raw.len() <= 16 * 1024);
    let doc: Value = serde_json::from_str(&raw).unwrap();
    let installed = home.join(".local/lib/oms/approved-checkers");
    let forked = mode == "native_fork-repair";
    let program = if forked {
        installed.join("numeric-rule-driver")
    } else {
        "/usr/bin/mawk".into()
    };
    assert_eq!(doc["program"]["path"], json!(program));
    assert_eq!(doc["argv"], json!(["-f", "/work/rules.awk"]));
    assert_eq!(doc["inputs"], json!([AWK]));
    assert_eq!(doc["cwd"], "/work");
    assert_eq!(doc["timeout_ms"], 5000);
    assert_eq!(
        doc["cases"],
        json!([{"stdin":"2\n","expected_stdout":"4\n"},
        {"stdin":"-3 OMS199_HOST_ONLY_INPUT_83641\n7\n","expected_stdout":"-6\n14\n"}])
    );
    let mut files = Vec::new();
    for name in ["libm.so.6", "libc.so.6", "ld-linux-x86-64.so.2"] {
        if mode == "native_missing-runtime" && name == "libm.so.6" {
            continue;
        }
        let to = if name == "ld-linux-x86-64.so.2" {
            format!("/lib64/{name}")
        } else {
            format!("/lib/x86_64-linux-gnu/{name}")
        };
        files.push((format!("/usr/lib/x86_64-linux-gnu/{name}"), to));
    }
    if forked {
        files.push((
            installed.join("mawk").to_str().unwrap().to_owned(),
            "/check/mawk".into(),
        ));
    }
    let runtime = doc["runtime"].as_array().unwrap();
    assert_eq!(files.len(), runtime.len());
    for ((from, to), entry) in files.iter().zip(runtime) {
        assert_eq!(entry["path"].as_str(), Some(from.as_str()));
        assert_eq!(entry["mount"].as_str(), Some(to.as_str()));
    }
    ProjectSelection::new(vec![AWK.into()])
        .unwrap()
        .with_builtin_checks(vec![
            BuiltinProjectCheck::approved_native(AWK.into(), &raw).unwrap()
        ])
        .unwrap()
}

const MIXED_CONFIG: &str = r#"[runtime.swarm.roles]
worker='openai/gpt-6.1-terra'
[runtime.swarm.pricing."openai/gpt-6.2-sol"]
input_usd_per_million=3
output_usd_per_million=5
cached_input_usd_per_million=1
[runtime.swarm.pricing."openai/gpt-6.1-terra"]
input_usd_per_million=1
output_usd_per_million=2
cached_input_usd_per_million=0.5
"#;
fn mixed(mode: &str) -> bool {
    matches!(
        mode,
        "split_models"
            | "split_missing_cache"
            | "split_missing_write"
            | "split_cache_write"
            | "bad_split_cache"
            | "conflicting_split_write"
            | "overlap_split_cache"
            | "short_split_tiers"
            | "positional_split_cache"
            | "split_missing_usage"
            | "reject_split_worker"
            | "wrong_split_receipt"
            | "quota_split_worker"
            | "access_split_worker"
    )
}
#[derive(Default)]
struct Observed {
    mode: String,
    generated: usize,
    review_hashes: Vec<String>,
    errors: Vec<String>,
}
impl Observed {
    /// Respond only to a specific, inert repair workflow. Construct edit
    /// identities from what was *received*, not from a host grant or private
    /// worktree. The mock has neither an actor handle nor checking authority.
    fn reply(&mut self, request: &Request) -> Result<Value> {
        let generation: Value = request.body_json()?;
        let target = if mixed(&self.mode) && matches!(self.generated, 1 | 3) {
            MINI_MODEL
        } else {
            MODEL
        };
        ensure!(generation["model"] == target, "wrong role-specific model");
        let output_model = if self.mode == "wrong_split_receipt" && self.generated == 1 {
            MODEL
        } else {
            target
        };
        let inner: Value = serde_json::from_str(
            generation["input"][1]["content"]
                .as_str()
                .context("role content")?,
        )?;
        let (file_name, bad, fixed, evidence) = if native(&self.mode) {
            (
                AWK,
                AWK_BAD,
                AWK_GOOD,
                "joined isolated native check on the exact selected private revision",
            )
        } else {
            (FILE, BAD, FIXED, "actual host built-in checks")
        };
        let text = match self.generated {
            0 => {
                let task: Value=serde_json::from_str(inner["task"].as_str().context("plan scope")?)?;
                let scope=&task["decision"];
                ensure!(scope["kind"]=="private-project-coordinator-v1" && scope["selected_paths"]==json!([file_name]),"unexpected coordinator scope");
                let checks=scope["required_check_descriptions"].as_array().context("declared checks")?;
                ensure!(checks.len()==1,"one enrolled check required");
                json!({"summary":"repair one synthetic JS function","tasks":[{
                    "id":"repair-function","worker_name":"fixture-worker","title":"double a value",
                    "instructions":"repair the one selected function","owned_files":[file_name],"context_files":[]
                }],"checks":checks})
            }
            1 | 3 => {
                let selected=inner["selected_private_files"].as_array().context("worker scope")?;
                ensure!(selected.len()==1 && selected[0]["name"]==file_name,"wrong file scope");
                let file=&selected[0];
                json!({"summary":"one private function edit","handoff_note":null,"edits":[{
                    "name":file_name,"file_id":file["file_id"],"version":file["version"],
                    "before_sha256":file["sha256"],"text":if self.generated==1 {bad} else {fixed}
                }]})
            }
            2 | 4 => {
                let task: Value=serde_json::from_str(inner["task"].as_str().context("review scope")?)?;
                let scope=&task["decision"];
                let first=self.generated==2;
                ensure!(scope["kind"]=="private-project-reviewer-v1" && scope["round"]==if first {1} else {2},"fresh review round missing");
                let check=&scope["check_records"][0];
                ensure!(check["status"]==if first {"failed"} else {"passed"} && check["exit_code"].is_null() && scope["check_evidence"].as_str().is_some_and(|text| text.contains(evidence)), "missing genuine checker outcome");
                ensure!(scope["exact_diff"].as_str().is_some_and(|text| text.contains(if first{bad.trim_end()}else{fixed.trim_end()})),"reviewed diff differs");
                let digest=scope["evidence_sha256"].as_str().context("review evidence digest")?;
                ensure!(digest.len()==64 && !self.review_hashes.iter().any(|existing| existing==digest),"reused review evidence");
                self.review_hashes.push(digest.to_owned());
                // The first nominal approval must *not* override the failed
                // real JS oracle. A second edit + recheck is necessary.
                json!({"approved":true,"summary":"independently reviewed the exact disclosed revision","findings":[]})
            }
            _ => anyhow::bail!("unexpected generation"),
        }.to_string();
        let worker = matches!(self.generated, 1 | 3);
        let mut usage = json!({"input_tokens":3, "output_tokens":2, "total_tokens":5});
        if self.mode != "split_missing_cache" || !worker {
            usage["input_tokens_details"] = json!({"cached_tokens": if self.mode=="bad_split_cache" && worker {4}
                         else {0},
                 "cache_write_tokens":u64::from(self.mode=="split_cache_write" && worker)});
        }
        if worker {
            if self.mode == "split_missing_write" {
                usage["input_tokens_details"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cache_write_tokens");
            } else if self.mode == "conflicting_split_write" {
                usage["input_tokens_details"]["cache_write_tokens_details"] =
                    json!({"ttl_12h_tokens":1,"ttl_30m_tokens":0});
            } else if self.mode == "overlap_split_cache" {
                usage["input_tokens_details"]["cached_tokens"] = json!(2);
                usage["input_tokens_details"]["cache_write_tokens"] = json!(2);
            } else if self.mode == "short_split_tiers" {
                usage["input_tokens_details"]["cache_write_tokens"] = json!(2);
                usage["input_tokens_details"]["cache_write_tokens_details"] =
                    json!({"ttl_12h_tokens":0,"ttl_30m_tokens":1});
            } else if self.mode == "positional_split_cache" {
                usage["input_tokens_details"] = json!([0, 0, null]);
            } else if self.mode == "split_missing_usage" {
                usage = Value::Null;
            }
        }
        self.generated += 1;
        Ok(
            json!({"object":"response","service_tier":"default","id":"synthetic-headless","model":output_model,"status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}],
            "usage":usage}),
        )
    }
}
struct Generation(Arc<Mutex<Observed>>);
impl Respond for Generation {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        if native(&state.mode) {
            native_frame(request);
        }
        let (status, body) = match state.reply(request) {
            Ok(_) if state.generated == 2 && state.mode == "quota_split_worker" => (429, None),
            Ok(_) if state.generated == 2 && state.mode == "access_split_worker" => (401, None),
            Ok(body) => (200, Some(body)),
            Err(err) => {
                state.errors.push(err.to_string());
                (422, None)
            }
        };
        drop(state);
        let response = ResponseTemplate::new(status);
        if let Some(body) = body {
            response.set_body_json(body)
        } else {
            response
        }
    }
}

fn native_frame(request: &Request) {
    writeln!(
        std::io::stdout().lock(),
        "NATIVE_FRAME {} {:x}",
        request.url.path(),
        Sha256::digest(&request.body)
    )
    .unwrap();
}

fn isolated_fixture_paths(mode: &str) -> (PathBuf, PathBuf) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(
        std::env::var_os("OPENAI_API_KEY").as_deref(),
        Some(std::ffi::OsStr::new(INERT))
    );
    assert_eq!(
        std::env::var_os("SAKANA_HOME").map(PathBuf::from),
        Some(home.join(".sakana"))
    );
    assert_eq!(std::env::temp_dir(), home.join("temp"));
    let account = home.join(".sakana");
    assert_eq!(
        std::fs::read_dir(&account).unwrap().count(),
        usize::from(mixed(mode))
    );
    if mixed(mode) {
        assert_eq!(
            std::fs::read_to_string(account.join("config.toml")).unwrap(),
            MIXED_CONFIG
        );
    }
    let cwd = home.join("project").canonicalize().unwrap();
    if native(mode) {
        assert!(home
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("oms-native-awk-"));
        assert_eq!(home.canonicalize().unwrap(), home);
    } else {
        assert_eq!(
            std::fs::read_to_string(cwd.join(FILE)).unwrap(),
            "raw => raw\n"
        );
    }
    (home, cwd)
}

async fn install_mock(
    fixture: &NativeRoleFixture,
    mode: &str,
) -> (Arc<wiremock::MockServer>, Arc<Mutex<Observed>>) {
    let socket = fixture.server();
    let state = Arc::new(Mutex::new(Observed {
        mode: mode.into(),
        ..Observed::default()
    }));
    let watch_native = native(mode);
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(move |request: &Request| {
            if watch_native {
                native_frame(request);
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"object":"response.input_tokens","input_tokens":3}))
        })
        .mount(&socket)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(Generation(Arc::clone(&state)))
        .mount(&socket)
        .await;
    (socket, state)
}

// Hold an actual accounted generation at the existing test-only receipt
// boundary. The PTY parent cancels and verifies that no final report escaped
// the true join; this gate cannot issue consent, a role, or a request.
async fn held_receipt(
    pause: Arc<crate::client::restricted_budget::FixtureDispatchPause>,
    mut stop: watch::Receiver<bool>,
    release: PathBuf,
) {
    pause.entered().await;
    writeln!(std::io::stdout().lock(), "DRIVER_RECEIPT_HELD").unwrap();
    super::wait_for_stop(&mut stop).await;
    writeln!(std::io::stdout().lock(), "DRIVER_CANCEL_OBSERVED").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while !release.is_file() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture parent did not release the held inert receipt");
    pause.release();
}

fn frame_hashes(requests: &[Request]) -> Vec<[String; 2]> {
    let (frames, remaining) = requests.as_chunks::<2>();
    assert!(remaining.is_empty());
    frames
        .iter()
        .map(|pair| {
            assert_eq!(pair[0].url.path(), "/v1/responses/input_tokens");
            assert_eq!(pair[1].url.path(), "/v1/responses");
            for frame in pair {
                let body = std::str::from_utf8(&frame.body).unwrap();
                assert!(
                    !body.contains("PRIVATE_ORACLE_INPUT_199")
                        && !body.contains("OMS199_HOST_ONLY_INPUT_83641")
                        && !body.contains(INERT)
                        && !body.contains("concurrent original text")
                );
            }
            [
                format!("{:x}", Sha256::digest(&pair[0].body)),
                format!("{:x}", Sha256::digest(&pair[1].body)),
            ]
        })
        .collect()
}

fn expected_generations(mode: &str) -> usize {
    match mode {
        "native_repair" | "native_fork-repair" => 5,
        "native_old-approval" => 4,
        "export"
        | "reject_export"
        | "cancel_export"
        | "late_export_signal"
        | "split_models"
        | "split_missing_cache"
        | "split_missing_write"
        | "split_cache_write" => 5,
        "reject_check"
        | "wrong_split_receipt"
        | "bad_split_cache"
        | "conflicting_split_write"
        | "overlap_split_cache"
        | "short_split_tiers"
        | "positional_split_cache"
        | "split_missing_usage"
        | "quota_split_worker"
        | "access_split_worker" => 2,
        "cancel_settled" | "reject_split_worker" => 1,
        _ => 0,
    }
}

fn verify_wire(mode: &str, observed: Result<i32>, requests: &[Request], state: &Mutex<Observed>) {
    let run_status = observed.as_ref().ok().copied();
    let expected = expected_generations(mode);
    let reviews = {
        let state = state.lock().unwrap();
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert_eq!(state.generated, expected, "observed result: {observed:?}");
        state.review_hashes.clone()
    };
    assert_eq!(
        requests.len(),
        expected * 2,
        "observed result: {observed:?}"
    );
    if native(mode) {
        let status = observed.expect("registered native run did not produce a joined report");
        assert_eq!(
            status,
            match mode {
                "native_old-approval" => 130,
                "native_missing-runtime" => 1,
                _ => 0,
            }
        );
        writeln!(
            std::io::stdout().lock(),
            "NATIVE_DRIVER_WIRE {}",
            json!({"pairs":frame_hashes(requests),"reviews":reviews,"run_status":status})
        )
        .unwrap();
        return;
    }
    if mixed(mode) {
        for (idx, pair) in requests.as_chunks::<2>().0.iter().enumerate() {
            let model = if matches!(idx, 1 | 3) {
                MINI_MODEL
            } else {
                MODEL
            };
            for req in pair {
                assert_eq!(req.body_json::<Value>().unwrap()["model"], model);
                assert_eq!(
                    req.headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok()),
                    Some(format!("Bearer {INERT}").as_str())
                );
            }
        }
    }
    if mode == "reject_project" {
        assert!(Surface::is_cancelled(observed.as_ref().unwrap_err()));
    } else if expected == 5 {
        assert_eq!(
            observed.unwrap(),
            if mode == "cancel_export" { 130 } else { 0 }
        );
        assert_eq!(reviews.len(), 2);
    } else if matches!(
        mode,
        "expire_role"
            | "wrong_split_receipt"
            | "bad_split_cache"
            | "conflicting_split_write"
            | "overlap_split_cache"
            | "short_split_tiers"
            | "positional_split_cache"
            | "split_missing_usage"
            | "quota_split_worker"
            | "access_split_worker"
    ) {
        assert_eq!(observed.unwrap(), 1);
    } else {
        assert_eq!(observed.unwrap(), 130);
    }
    // Print only synthetic frame digests. The independent terminal witness
    // decodes the actual displayed request bytes and compares those digests.
    writeln!(
        std::io::stdout().lock(),
        "DRIVER_WIRE {}",
        json!({"pairs":frame_hashes(requests),"reviews":reviews,"run_status":run_status})
    )
    .unwrap();
}

/// The harness supplies an empty account directory and one inert project.
/// No release build includes this entry point or reads its mode variable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_driver_fixture_child() {
    let Ok(mode) = std::env::var("OMS199_DRIVER_FIXTURE") else {
        return;
    };
    assert!(
        matches!(
            mode.as_str(),
            "export"
                | "reject_export"
                | "cancel_export"
                | "late_export_signal"
                | "reject_role"
                | "cancel_role"
                | "cancel_settled"
                | "expire_role"
                | "reject_check"
                | "reject_project"
        ) || mixed(&mode)
            || native(&mode)
    );
    let (home, cwd) = isolated_fixture_paths(&mode);
    let mut surface = Surface::open(true).unwrap();
    let mut fixture = NativeRoleFixture::start().await;
    let (socket, state) = install_mock(&fixture, &mode).await;
    let (stop_tx, stop) = watch::channel(false);
    let held = (mode == "cancel_settled").then(|| {
        tokio::spawn(held_receipt(
            fixture.pause_before_result_acceptance(),
            stop.clone(),
            home.join("fixture-release"),
        ))
    });
    let mark_late_signal = mode == "late_export_signal";
    let signal = tokio::spawn(async move {
        tokio::signal::ctrl_c().await.unwrap();
        stop_tx.send_replace(true);
        if mark_late_signal {
            writeln!(std::io::stderr().lock(), "DRIVER_LATE_SIGINT_SEEN").unwrap();
        }
    });
    let selection = if native(&mode) {
        awk_selection(&home, &mode)
    } else {
        ProjectSelection::new(vec![FILE.into()])
            .unwrap()
            .with_builtin_checks(vec![
                BuiltinProjectCheck::javascript(FILE.into(), VECTORS).unwrap()
            ])
            .unwrap()
    };
    let observed = surface
        .execute_using(
            Options {
                cwd: &cwd,
                prompt: Some(if native(&mode) {
                    "Make the selected AWK rule double each input number."
                } else {
                    "repair synthetic doubling function"
                }),
                model: Some(MODEL),
                effort: None,
                selection,
                overrides: SwarmRunOverrides {
                    max_agents: Some(1),
                    max_rounds: Some(2),
                    token_budget: Some(100),
                    ..Default::default()
                },
                version: "inert-fixture",
                deny_network: native(&mode),
            },
            &stop,
            &Wire::Local(fixture),
        )
        .await;
    signal.abort();
    let _ = signal.await;
    if let Some(held) = held {
        held.await.unwrap();
    }
    let requests = socket.received_requests().await.unwrap();
    verify_wire(&mode, observed, &requests, &state);
}
