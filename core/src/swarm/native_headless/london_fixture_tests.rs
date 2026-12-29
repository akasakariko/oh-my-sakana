//! Three sealed numeric-loopback HTTP peers, observed *after* real requests
//! reached them. They receive no grant, project handle, or approval callback.
//! The external PTY harness drives the same native Surface as the Linux CLI.
use super::{london::LondonFixture, Options, Surface, Wire};
use crate::client::restricted_budget::NativeRoleFixture;
use crate::swarm::{
    BuiltinProjectCheck, BuiltinProjectRequest, ProjectSelection, SwarmHandle, SwarmRole,
    SwarmRunOverrides,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use wiremock::{matchers::any, Mock, MockServer, Request, Respond, ResponseTemplate};

// Deliberately independent of the production route/receipt constants.
const PRIMARY_KEY: &str = "inert-oms199-driver-never-a-provider-key";
const LONDON_KEY: &str = "oms199-fixture-london-secondary";
const LABEL: &str = "fixture-london";
const PRIMARY_MODEL: &str = "gpt-6.2-sol";
const BEDROCK_MODEL: &str = "anthropic.claude-sonnet-4-6";
const CONTROL_HOST: &str = "bedrock.eu-west-2.amazonaws.com";
const RUN_HOST: &str = "bedrock-runtime.eu-west-2.amazonaws.com";
const AVAIL: &str = "/foundation-model-availability/anthropic.claude-sonnet-4-6";
const MODEL: &str = "/foundation-models/anthropic.claude-sonnet-4-6";
const COUNT: &str = "/model/anthropic.claude-sonnet-4-6/count-tokens";
const INVOKE: &str = "/model/anthropic.claude-sonnet-4-6/invoke";
const ORIGINAL: &str = "raw => raw\n";
const BAD: &str = "raw => JSON.stringify(9)\n";
const FIXED: &str = "raw => { const n = JSON.parse(raw); return JSON.stringify(typeof n === 'number' ? n * 2 : 'ok'); }\n";
const TASK: &str = "PRIMARY_ONLY_REQUEST_199: repair synthetic doubling function";
const CORRECTION: &str = "INERT_LONDON_CORRECTION_199";
const FILE: &str = "logic.js";
const ORACLE: &str = r#"[{"input":2,"expected":4},{"input":5,"expected":10},{"input":"PRIVATE_ORACLE_INPUT_199","expected":"ok"}]"#;
const CONFIG: &str = r#"[runtime.swarm]
allowed_providers=['bedrock-eu-west-2']
[runtime.swarm.roles]
worker='bedrock-eu-west-2/anthropic.claude-sonnet-4-6'
[runtime.swarm.pricing."openai/gpt-6.2-sol"]
input_usd_per_million=3
output_usd_per_million=5
cached_input_usd_per_million=1
[runtime.swarm.pricing."bedrock-eu-west-2/anthropic.claude-sonnet-4-6"]
input_usd_per_million=7
output_usd_per_million=9
cached_input_usd_per_million=2
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Peer {
    Primary,
    Control,
    Runtime,
}

impl Peer {
    const fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Control => "control",
            Self::Runtime => "runtime",
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn scoped(bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes)?;
    for private in [
        PRIMARY_KEY,
        LONDON_KEY,
        "PRIVATE_ORACLE_INPUT_199",
        "UNSELECTED_LONDON_199",
        "concurrent original text",
        "UNTRUSTED_ERROR_LONDON_199",
    ] {
        ensure!(!text.contains(private), "private sentinel disclosed");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Frame {
    peer: &'static str,
    kind: &'static str,
    sha: String,
}

fn only_header(request: &Request, name: &str, value: &str) -> Result<()> {
    let mut values = request.headers.get_all(name).iter();
    ensure!(
        values.next().and_then(|v| v.to_str().ok()) == Some(value) && values.next().is_none(),
        "wrong or repeated {name} on sealed peer"
    );
    Ok(())
}

/// Explicit even for failures: no alternate hosts, subscription, extra
/// control calls, GET bodies, query parameters or cross-site credentials.
fn inspect(peer: Peer, request: &Request) -> Result<Frame> {
    ensure!(
        request.url.query().is_none() && request.url.fragment().is_none(),
        "unexpected request target"
    );
    let kind = match (peer, request.method.as_str(), request.url.path()) {
        (Peer::Control, "GET", AVAIL) => "availability",
        (Peer::Control, "GET", MODEL) => "metadata",
        (Peer::Runtime, "POST", COUNT) => "foreign_count",
        (Peer::Runtime, "POST", INVOKE) => "foreign_invoke",
        (Peer::Primary, "POST", "/v1/responses/input_tokens") => "primary_count",
        (Peer::Primary, "POST", "/v1/responses") => "primary_generate",
        _ => anyhow::bail!("unexpected method/path on {} peer", peer.name()),
    };
    let host = match peer {
        Peer::Primary => "localhost", // Existing sealed Responses test transport.
        Peer::Control => CONTROL_HOST,
        Peer::Runtime => RUN_HOST,
    };
    let key = if peer == Peer::Primary {
        PRIMARY_KEY
    } else {
        LONDON_KEY
    };
    only_header(request, "host", host)?;
    only_header(request, "authorization", &format!("Bearer {key}"))?;
    for (k, v) in &request.headers {
        if k.as_str() != "authorization" {
            scoped(v.as_bytes())?;
        }
        if peer == Peer::Control {
            // Apart from the fixed route and bearer, only static HTTP metadata.
            // A project filename, instruction or model payload cannot ride in a header.
            let value = v.to_str()?;
            let known = match k.as_str() {
                "host" | "authorization" => true, // Exact singleton above.
                "accept" | "content-type" => value == "application/json",
                "accept-encoding" => value == "identity",
                "connection" => value.eq_ignore_ascii_case("close"),
                "content-length" => value == "0",
                _ => false,
            };
            ensure!(known, "unexpected read-only control header");
        }
    }
    scoped(&request.body)?;
    if peer == Peer::Control {
        ensure!(request.body.is_empty(), "GET disclosed a body");
    } else if peer == Peer::Primary {
        ensure!(
            request.body_json::<Value>()?["model"] == PRIMARY_MODEL,
            "foreign or fallback model on primary"
        );
    }
    Ok(Frame {
        peer: peer.name(),
        kind,
        sha: digest(&request.body),
    })
}

#[derive(Default)]
struct Observer {
    mode: String,
    frames: Vec<Frame>,
    errors: Vec<String>,
    primary_generations: usize,
    worker_generations: usize,
    counted_invoke: Option<Vec<u8>>,
    reviews: Vec<String>,
}

impl Observer {
    fn decision(&mut self, request: &Request) -> Result<Value> {
        let frame: Value = request.body_json()?;
        let inner: Value = serde_json::from_str(
            frame["input"][1]["content"]
                .as_str()
                .context("missing primary role input")?,
        )?;
        let task: Value =
            serde_json::from_str(inner["task"].as_str().context("missing decision task")?)?;
        let scope = &task["decision"];
        let round = self.primary_generations;
        let decision = match round {
            0 => {
                ensure!(
                    scope["kind"] == "private-project-coordinator-v1"
                        && scope["request"] == TASK
                        && scope["selected_paths"] == json!([FILE]),
                    "unexpected coordinator scope"
                );
                let checks = scope["required_check_descriptions"]
                    .as_array()
                    .context("required checks")?;
                ensure!(checks.len() == 1, "one real checker required");
                json!({"summary":"repair the selected doubling function","tasks":[{
                    "id":"repair-function","worker_name":"london-worker","title":"double an input",
                    "instructions":"repair the selected function","owned_files":[FILE],"context_files":[]
                }],"checks":checks})
            }
            1 | 2 => {
                ensure!(
                    scope["kind"] == "private-project-reviewer-v1" && scope["round"] == round,
                    "expected a new independent reviewer"
                );
                let check = &scope["check_records"][0];
                let expected = if round == 1 { "failed" } else { "passed" };
                let source = if round == 1 { BAD } else { FIXED };
                ensure!(
                    check["status"] == expected
                        && check["exit_code"].is_null()
                        && scope["check_evidence"]
                            .as_str()
                            .is_some_and(|s| s.contains("actual host built-in checks"))
                        && scope["exact_diff"]
                            .as_str()
                            .is_some_and(|s| s.contains(source.trim_end())),
                    "fresh oracle result and corresponding revision were not delivered to reviewer"
                );
                let sha = scope["evidence_sha256"].as_str().context("review digest")?;
                ensure!(
                    sha.len() == 64 && !self.reviews.iter().any(|s| s == sha),
                    "reused review evidence"
                );
                self.reviews.push(sha.to_owned());
                // A model 'approval' must not erase a real failed first-round oracle.
                json!({"approved":true,"summary":"reviewed current local check and exact revision","findings":[]})
            }
            _ => anyhow::bail!("unexpected primary role; no fallback/retry allowed"),
        };
        self.primary_generations += 1;
        Ok(
            json!({"id":format!("synthetic-primary-{round}"),"object":"response","service_tier":"default","status":"completed",
            "model":PRIMARY_MODEL, "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":decision.to_string()}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,
                "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}),
        )
    }

    fn checked_worker_payload(&self, body: &Value) -> Result<Value> {
        let user = body
            .pointer("/messages/0/content/0/text")
            .and_then(Value::as_str)
            .context("missing native user message")?;
        let system = body["system"].as_str().context("missing native system")?;
        let cap = body["max_tokens"].as_u64().context("missing native cap")?;
        ensure!(
            !system.is_empty()
                && body
                    == &json!({"anthropic_version":"bedrock-2023-05-31",
            "system":system,"max_tokens":cap,"messages":[{"role":"user","content":[{"type":"text","text":user}]}]}),
            "unexpected native capabilities or disclosure"
        );
        ensure!(
            !user.contains(CORRECTION),
            "user correction crossed the restricted Worker boundary"
        );
        let payload: Value = serde_json::from_str(user)?;
        let task: Value =
            serde_json::from_str(payload["task"].as_str().context("missing Worker task")?)?;
        let fields = task
            .as_object()
            .context("Worker directive must be an object")?;
        const ALLOWED: [&str; 6] = [
            "kind",
            "revision",
            "task",
            "round",
            "output_contract",
            "repair_requested",
        ];
        ensure!(
            fields.len() == ALLOWED.len() && ALLOWED.iter().all(|key| fields.contains_key(*key))
                && task["kind"] == "private-project-worker-v1"
                && task["round"] == self.worker_generations + 1
                && task["repair_requested"] == (self.worker_generations == 1)
                && task["task"]["id"] == "repair-function" && task["task"]["owned_files"] == json!([FILE])
                && !user.contains("PRIMARY_ONLY_REQUEST_199"),
            "foreign task/frame exposed primary request, board, raw repair feedback or project identity"
        );
        Ok(payload)
    }

    fn count_worker(&mut self, request: &Request) -> Result<Value> {
        let outer: Value = request.body_json()?;
        let encoded = outer
            .pointer("/input/invokeModel/body")
            .and_then(Value::as_str)
            .context("count wrapper missing native body")?;
        let bytes = STANDARD.decode(encoded)?;
        ensure!(
            outer == json!({"input":{"invokeModel":{"body":STANDARD.encode(&bytes)}}}),
            "count wrapper changed shape"
        );
        scoped(&bytes)?;
        let native: Value = serde_json::from_slice(&bytes)?;
        self.checked_worker_payload(&native)?;
        let cap = native["max_tokens"]
            .as_u64()
            .filter(|n| (1..=95).contains(n))
            .context("unexpected max_tokens")?;
        ensure!(
            self.counted_invoke.replace(bytes).is_none(),
            "unexpected repeated count"
        );
        Ok(match self.mode.as_str() {
            "missing_count" => json!({"object":"response.input_tokens","input_tokens":6}),
            "invalid_count" => json!({"inputTokens":"6"}),
            // count + cap fits a fresh 100-token budget exactly, but not
            // after the coordinator has already settled five real tokens.
            "shared_budget" => json!({"inputTokens":100-cap}),
            _ => json!({"inputTokens":6}),
        })
    }

    fn worker(&mut self, request: &Request) -> Result<(u16, Value)> {
        ensure!(
            self.counted_invoke.take().as_deref() == Some(request.body.as_slice()),
            "counted and sent invoke bytes differ"
        );
        let body: Value = request.body_json()?;
        let payload = self.checked_worker_payload(&body)?;
        let files = payload["selected_private_files"]
            .as_array()
            .context("worker files")?;
        ensure!(
            files.len() == 1 && files[0]["name"] == FILE,
            "worker file scope"
        );
        let file = &files[0];
        // Independently computed ProjectFile digests: SHA256([present=1,
        // executable=0] || content), *not* SHA256 of just the UTF-8 text.
        let (before, after, expected_sha) = match self.worker_generations {
            0 => (
                ORIGINAL,
                BAD,
                "b8a4d9422dd6281e755416b2a2403e38380dd0317f88db70a34afeb1d2494e2a",
            ),
            1 => (
                BAD,
                FIXED,
                "7ebfbedcb38bebb8e27e11745805f52eb3368aa965c7910108e4236eeba1168d",
            ),
            _ => anyhow::bail!("unexpected London retry/fallback"),
        };
        ensure!(
            file["text"] == before
                && file["sha256"] == expected_sha
                && file["file_id"] == 1
                && file["version"] == self.worker_generations
                && file["executable"] == false
                && file["mode_change_allowed"] == false
                && file["deletion_allowed"] == false,
            "stale private edit base"
        );
        self.worker_generations += 1;
        let text=json!({"summary":"one private edit","handoff_note":null,"edits":[{
            "name":FILE,"file_id":file["file_id"],"version":file["version"],"before_sha256":file["sha256"],"text":after
        }]}).to_string();
        let mut usage = json!({"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":1,"output_tokens":2});
        if self.mode == "invalid_usage" {
            usage["input_tokens"] = json!(u64::MAX); // gross overflow must not settle or publish the valid-looking edit
        }
        if self.mode == "invoke_429" {
            return Ok((429, json!({"message":"UNTRUSTED_ERROR_LONDON_199"})));
        }
        Ok((
            200,
            json!({"id":format!("msg_fixture_{}",self.worker_generations), "type":"message",
            "role":"assistant","model":"claude-sonnet-4-6","stop_reason":"end_turn","stop_sequence":null,
            "content":[{"type":"text","text":text}],"usage":usage}),
        ))
    }

    fn receive(&mut self, peer: Peer, request: &Request) -> Result<(u16, Value)> {
        let frame = inspect(peer, request)?;
        let kind = frame.kind;
        // Observable before responding: the other side of the PTY can prove no
        // request got ahead of the particular prompt that authorized it.
        writeln!(
            std::io::stdout().lock(),
            "LONDON_FRAME {}",
            serde_json::to_string(&frame)?
        )?;
        self.frames.push(frame);
        match kind {
            "availability" if self.mode == "control_403" => {
                Ok((403, json!({"message":"UNTRUSTED_ERROR_LONDON_199"})))
            }
            "availability" => Ok((
                200,
                json!({"modelId":BEDROCK_MODEL, "authorizationStatus":"AUTHORIZED",
                "entitlementAvailability":"AVAILABLE","regionAvailability":"AVAILABLE",
                "agreementAvailability":{"status":if self.mode=="pending_availability" {"PENDING"} else {"AVAILABLE"}}}),
            )),
            "metadata" => {
                let region = if self.mode == "wrong_region" {
                    "us-east-1"
                } else {
                    "eu-west-2"
                };
                Ok((
                    200,
                    json!({"modelDetails":{"modelId":BEDROCK_MODEL,
                    "modelArn":format!("arn:aws:bedrock:{region}::foundation-model/{BEDROCK_MODEL}"),
                    "modelName":"Synthetic London Sonnet", "providerName":"Anthropic","modelLifecycle":{"status":"ACTIVE"},
                    "inputModalities":["TEXT"],"outputModalities":["TEXT"],"inferenceTypesSupported":["ON_DEMAND"]}}),
                ))
            }
            "primary_count" => Ok((
                200,
                json!({"object":"response.input_tokens","input_tokens":3}),
            )),
            "primary_generate" => Ok((200, self.decision(request)?)),
            "foreign_count" => Ok((200, self.count_worker(request)?)),
            "foreign_invoke" => self.worker(request),
            _ => unreachable!(),
        }
    }
}

struct Endpoint(Peer, Arc<Mutex<Observer>>);
impl Respond for Endpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut seen = self.1.lock().unwrap();
        let (status, value) = match seen.receive(self.0, request) {
            Ok(response) => response,
            Err(error) => {
                seen.errors.push(error.to_string());
                (422, Value::Null)
            }
        };
        drop(seen);
        ResponseTemplate::new(status).set_body_json(value)
    }
}

/// Deterministic test-only intake via the held run's ordinary host API. The
/// named target is known by the first Reviewer; broadcast can arrive even
/// while the Coordinator's plan is outstanding. No mock model or wire peer
/// receives a handle, and no release build has this injection path.
pub(super) fn inject_correction(
    wire: &Wire,
    handle: &SwarmHandle,
    request: &BuiltinProjectRequest,
) {
    if !matches!(wire, Wire::LocalDual { .. }) {
        return;
    }
    let BuiltinProjectRequest::Decision(request) = request else {
        return;
    };
    let Ok(mode) = std::env::var("OMS199_LONDON_ACCEPTANCE") else {
        return;
    };
    let target = match (mode.as_str(), request.role(), handle.snapshot().round) {
        ("broadcast_correction", SwarmRole::Coordinator, 0) => None,
        ("targeted_correction", SwarmRole::Reviewer, 1) => Some("london_worker".to_owned()),
        _ => return,
    };
    let receipt = handle
        .try_queue_correction(&handle.run_id, target.clone(), CORRECTION.into())
        .expect("the actual held run must accept this synthetic correction once");
    assert_eq!(receipt.target, target);
}

fn isolated_project() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let account = home.join(".sakana");
    let cwd = home.join("project").canonicalize().unwrap();
    assert_eq!(
        std::env::var_os("SAKANA_HOME").map(PathBuf::from),
        Some(account.clone())
    );
    assert_eq!(std::env::temp_dir(), home.join("temp"));
    assert_eq!(std::fs::read_dir(&account).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_to_string(account.join("config.toml")).unwrap(),
        CONFIG
    );
    assert_eq!(std::fs::read_to_string(cwd.join(FILE)).unwrap(), ORIGINAL);
    assert_eq!(
        std::fs::read_to_string(cwd.join("unused.txt")).unwrap(),
        "UNSELECTED_LONDON_199\n"
    );
    assert_eq!(std::env::var("OPENAI_API_KEY").unwrap(), PRIMARY_KEY);
    assert!(!std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("AWS_")));

    cwd
}

type Peers = [(Peer, Arc<MockServer>); 3];
async fn mount_peers(mode: String) -> (Wire, Peers, Arc<Mutex<Observer>>) {
    let primary = NativeRoleFixture::start().await;
    let london = LondonFixture::start(LABEL, LONDON_KEY).await.unwrap();
    let servers: Peers = [
        (Peer::Primary, primary.server()),
        (Peer::Control, london.control_server()),
        (Peer::Runtime, london.runtime_server()),
    ];
    let seen = Arc::new(Mutex::new(Observer {
        mode,
        ..Observer::default()
    }));
    for (i, (peer, server)) in servers.iter().enumerate() {
        assert_eq!(server.address().ip(), std::net::Ipv4Addr::LOCALHOST);
        assert!(servers[..i]
            .iter()
            .all(|(_, s)| s.address() != server.address()));
        // Catch *all* observed requests, not just registered paths.
        Mock::given(any())
            .respond_with(Endpoint(*peer, Arc::clone(&seen)))
            .mount(server)
            .await;
    }
    (Wire::LocalDual { primary, london }, servers, seen)
}

async fn emit_witness(result: Result<i32>, servers: &Peers, seen: &Mutex<Observer>) {
    let (exit, early) = match result {
        Ok(code) => (code, false),
        Err(error) => {
            scoped(format!("{error:#}").as_bytes()).expect("sensitive early error");
            (
                if Surface::is_cancelled(&error) {
                    130
                } else {
                    1
                },
                true,
            )
        }
    };
    for (peer, server) in servers {
        let recorded: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| inspect(*peer, r).unwrap())
            .collect();
        let guard = seen.lock().unwrap();
        let served: Vec<_> = guard
            .frames
            .iter()
            .filter(|f| f.peer == peer.name())
            .cloned()
            .collect();
        drop(guard);
        assert_eq!(
            recorded, served,
            "fixture recorder did not see every request"
        );
    }
    let summary = {
        let guard = seen.lock().unwrap();
        assert!(guard.errors.is_empty(), "{:?}", guard.errors);
        json!({"exit":exit,"early":early,"frames":guard.frames,"reviews":guard.reviews})
    };
    writeln!(std::io::stdout().lock(), "LONDON_WITNESS {summary}").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn london_driver_fixture_child() {
    let Ok(mode) = std::env::var("OMS199_LONDON_ACCEPTANCE") else {
        return;
    };
    assert!(matches!(
        mode.as_str(),
        "export"
            | "reject_control"
            | "control_403"
            | "pending_availability"
            | "wrong_region"
            | "reject_worker"
            | "missing_count"
            | "invalid_count"
            | "shared_budget"
            | "invoke_429"
            | "invalid_usage"
            | "reject_export"
            | "broadcast_correction"
            | "targeted_correction"
    ));
    let cwd = isolated_project();
    let mut surface = Surface::open(true).unwrap();
    let (wire, servers, seen) = mount_peers(mode).await;
    let selection = ProjectSelection::new(vec![FILE.into()])
        .unwrap()
        .with_builtin_checks(vec![
            BuiltinProjectCheck::javascript(FILE.into(), ORACLE).unwrap()
        ])
        .unwrap();
    let (_keep, stop) = watch::channel(false);
    let result = surface
        .execute_using(
            Options {
                cwd: &cwd,
                prompt: Some(TASK),
                model: Some(PRIMARY_MODEL),
                effort: None,
                selection,
                overrides: SwarmRunOverrides {
                    max_agents: Some(1),
                    max_rounds: Some(2),
                    token_budget: Some(100),
                    ..Default::default()
                },
                version: "inert-fixture",
                deny_network: false,
            },
            &stop,
            &wire,
        )
        .await;
    emit_witness(result, &servers, &seen).await;
}
