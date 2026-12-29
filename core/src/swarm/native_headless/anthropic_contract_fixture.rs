//! Independent, loopback-only test of the real account selector, native TTY,
//! scheduler and adapters. The Python parent handles each genuine disclosure.
mod two_workers;

use super::{Options, Surface, Wire};
use crate::client::restricted_budget::NativeRoleFixture;
use crate::swarm::{BuiltinProjectCheck, ProjectSelection, SwarmRunOverrides};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use wiremock::{matchers::any, Mock, Request, Respond, ResponseTemplate};

const FIRST: &str = "gpt-6.2-sol";
const REJECTED_ECHO: &str = "PRIMARY_ONLY_PROPOSED_ECHO_199";
const OTHER: &str = "claude-haiku-4-5-20251001";
const PRIMARY_KEY: &str = "INERT-D26-primary-fixture";
const SECONDARY_KEY: &str = "oms199-fixture-anthropic-independent";
const PRIVATE_REQUEST: &str = "LOCAL_PRIMARY_199_DO_NOT_DISTRIBUTE";
const FILE: &str = "sample.json";
const INITIAL: &str = "invalid initial JSON\n";
const BAD: &str = "inert_broken JSON\n";
const FIXED: &str = "{\"inert_result\":1}\n";
fn repair_mode(s: &str) -> bool {
    matches!(
        s,
        "repair" | "decline_repair" | "unscoped_repair" | "repair_only_owner"
    )
}

type WireLog = Arc<Mutex<Vec<String>>>;

struct Peer {
    primary: bool,
    mode: String,
    calls: WireLog,
}
impl Peer {
    fn reply(&self, r: &Request) -> Result<(u16, Value)> {
        let h = |s: &str| r.headers.get(s).and_then(|v| v.to_str().ok());
        let uri = r.url.path();
        ensure!(
            r.url.query().is_none() && r.url.fragment().is_none() && h("host") == Some("localhost"),
            "unexpected request target"
        );
        if self.primary {
            ensure!(
                h("authorization") == Some("Bearer INERT-D26-primary-fixture")
                    && h("x-api-key").is_none(),
                "primary identity"
            );
        } else {
            ensure!(
                h("x-api-key") == Some(SECONDARY_KEY)
                    && h("authorization").is_none()
                    && h("anthropic-version") == Some("2023-06-01"),
                "secondary identity"
            );
        }
        let body = std::str::from_utf8(&r.body)?;
        for s in [PRIMARY_KEY, SECONDARY_KEY, "UNSELECTED_FILE_199"] {
            ensure!(!body.contains(s), "unexpected synthetic data");
        }
        if !self.primary {
            ensure!(
                !body.contains(REJECTED_ECHO),
                "declined primary-proposed text reached a foreign receiver"
            );
            ensure!(
                !body.contains(PRIVATE_REQUEST),
                "foreign recipient received original task"
            );
        }
        let marker = format!("{} {uri} {:x}", r.method, Sha256::digest(&r.body));
        // Two real Worker dispatches may arrive concurrently. Record the
        // received frame and its machine-readable witness in the same order.
        {
            let mut calls = self.calls.lock().unwrap();
            writeln!(std::io::stdout().lock(), "ANTHROPIC_REQUEST {marker}")?;
            calls.push(marker);
        }
        if !self.primary && r.method.as_str() == "GET" {
            ensure!(
                r.body.is_empty() && uri == "/v1/models/claude-haiku-4-5-20251001",
                "metadata"
            );
            return Ok((
                200,
                json!({"type":"model","id":OTHER,"max_input_tokens":if self.mode=="wrong_metadata"{128000}else{200000},"max_tokens":64000}),
            ));
        }
        ensure!(r.method.as_str() == "POST", "unexpected method");
        let v: Value = r.body_json()?;
        if !self.primary {
            ensure!(
                v["service_tier"] == "standard_only",
                "expected explicitly authorized standard tier"
            );
        }
        let (status, mut response) = if self.primary {
            self.primary_reply(&v, uri)?
        } else {
            self.foreign_reply(&v, uri)?
        };
        // Separate synthetic receipts for each paid-analogue generation;
        // do not rely on two independent calls sharing a wire response ID.
        if two_workers::active(&self.mode) && status == 200 && response.get("id").is_some() {
            let prefix = if self.primary { "resp" } else { "msg" };
            response["id"] = json!(format!("{prefix}_{:x}", Sha256::digest(&r.body)));
        }
        Ok((status, response))
    }

    fn primary_reply(&self, v: &Value, uri: &str) -> Result<(u16, Value)> {
        ensure!(v["model"] == FIRST, "wrong primary model");
        if uri == "/v1/responses/input_tokens" {
            ensure!(
                v.as_object().is_some_and(|o| o.len() == 2) && v["input"].is_array(),
                "primary count must contain only model and input"
            );
            return Ok((
                200,
                json!({"object":"response.input_tokens","input_tokens":3}),
            ));
        }
        ensure!(
            uri == "/v1/responses"
                && v["service_tier"] == "default"
                && v["prompt_cache_options"] == json!({"mode":"explicit"})
                && v["store"] == false
                && v["stream"] == false
                && v["truncation"] == "disabled"
                && v["max_output_tokens"] == 4096
                && v.get("tools").is_none()
                && v.get("reasoning").is_none(),
            "wrong primary path or counting/generation contract"
        );
        let inner: Value =
            serde_json::from_str(v["input"][1]["content"].as_str().context("primary body")?)?;
        let directive: Value = serde_json::from_str(inner["task"].as_str().context("decision")?)?;
        let dec = &directive["decision"];
        let answer = match dec["kind"].as_str() {
            Some("private-project-coordinator-v1") if two_workers::active(&self.mode) => {
                two_workers::plan(dec)?
            }
            Some("private-project-reviewer-v1") if two_workers::active(&self.mode) => {
                two_workers::review(&self.mode, dec)?
            }
            Some("private-project-coordinator-v1") => {
                ensure!(
                    dec["request"] == PRIVATE_REQUEST && dec["selected_paths"] == json!([FILE]),
                    "invalid coordinator context"
                );
                let instructions = if self.mode == "reject_echo" {
                    format!("Repair JSON syntax; coordinator proposed disclosing {REJECTED_ECHO}")
                } else {
                    "Repair the selected JSON syntax".into()
                };
                json!({"summary":"Fix a selected JSON value","tasks":[{"id":"fix-json","worker_name":"foreign-worker","title":"Make selected JSON valid","instructions":instructions,"owned_files":[FILE],"context_files":[]}],"checks":dec["required_check_descriptions"]})
            }
            Some("private-project-reviewer-v1") => self.review_result(dec)?,
            _ => anyhow::bail!("unknown primary task"),
        };
        Ok((
            200,
            json!({"object":"response","id":"resp_synthetic_review","model":FIRST,"service_tier":"default","status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":answer.to_string()}]}],
                "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}),
        ))
    }

    fn review_result(&self, dec: &Value) -> Result<Value> {
        let diff = dec["exact_diff"].as_str().context("missing diff")?;
        match dec["check_records"][0]["status"].as_str() {
            Some("passed") if diff.contains("inert_result") => Ok(
                json!({"approved":true,"summary":"Verified current check and diff","findings":[]}),
            ),
            Some("failed") if repair_mode(&self.mode) && diff.contains("inert_broken") => Ok(
                json!({"approved":false,"summary":"LOCAL_REVIEW_TRANSCRIPT_199","findings":[
                    {"id":"F1","severity":"blocking","file":if self.mode=="unscoped_repair"{None}else{Some(FILE)},
                     "summary":"Return a valid object with inert_result","suggestion":"Use the assigned JSON contract"}
                ]}),
            ),
            _ => anyhow::bail!("review not based on current revision and actual check"),
        }
    }

    fn foreign_reply(&self, v: &Value, uri: &str) -> Result<(u16, Value)> {
        ensure!(
            uri == "/v1/messages"
                && v["model"] == OTHER
                && v["max_tokens"] == 4096
                && v["stream"] == false
                && v["thinking"] == json!({"type":"disabled"}),
            "unknown foreign request shape"
        );
        let inner: Value = serde_json::from_str(
            v["messages"][0]["content"]
                .as_str()
                .context("worker text")?,
        )?;
        let directive: Value =
            serde_json::from_str(inner["task"].as_str().context("worker task")?)?;
        if two_workers::active(&self.mode) {
            return Ok(self.message_result(two_workers::edit(&self.mode, v, &inner, &directive)?));
        }
        let files = inner["selected_private_files"]
            .as_array()
            .context("selected only")?;
        let text = files
            .first()
            .and_then(|f| f["text"].as_str())
            .context("missing immutable file")?;
        let repair = text == BAD;
        ensure!(
            v.as_object().is_some_and(|o| o.len() == 7)
                && files.len() == 1
                && files[0]["name"] == FILE
                && (text == INITIAL || repair_mode(&self.mode) && repair)
                && directive.get("request").is_none()
                && directive["task"]["owned_files"] == json!([FILE]),
            "unexpected foreign context"
        );
        let notes = directive["file_scoped_repair_evidence"]
            .as_array()
            .context("missing scoped evidence")?;
        ensure!(
            !v.to_string().contains("LOCAL_REVIEW_TRANSCRIPT_199"),
            "unrelated review transcript sent"
        );
        let proposed = if repair_mode(&self.mode) && !repair {
            ensure!(
                notes.is_empty() && directive["repair_requested"] == false,
                "unexpected first-round evidence"
            );
            BAD
        } else {
            if repair {
                ensure!(
                    self.mode == "repair"
                        && directive["repair_requested"] == true
                        && notes.len() == 2
                        && notes.iter().all(|n| n["round"] == 1 && n["file"] == FILE)
                        && notes.iter().any(|n| n["kind"] == "independent_review"
                            && n["summary"] == "Return a valid object with inert_result")
                        && notes.iter().any(|n| n["kind"] == "failed_check"
                            && n["summary"]
                                .as_str()
                                .is_some_and(|s| s.contains("JSON syntax"))),
                    "foreign repair had no scoped check/finding or was not approved"
                );
            }
            FIXED
        };
        let file = &files[0];
        let edit = json!({"summary":"Repair JSON","handoff_note":null,"edits":[{"name":FILE,"file_id":file["file_id"],"version":file["version"],"before_sha256":file["sha256"],"text":proposed}]});
        Ok(self.message_result(edit))
    }
    fn message_result(&self, edit: Value) -> (u16, Value) {
        if self.mode == "quota" {
            return (
                429,
                json!({"error":{"type":"rate_limit_error","message":"quota"}}),
            );
        }
        let refused = self.mode == "empty_refusal";
        let output = if refused { 0 } else { 2 };
        let empty = refused || self.mode == "empty_end_turn";
        let mut reply = json!({"type":"message","id":"msg_ref_flow","role":"assistant","model":OTHER,
                "stop_reason":if refused{"refusal"}else{"end_turn"},"stop_sequence":null,
                "content":if empty{json!([])}else{json!([{"type":"text","text":edit.to_string()}])},
                "usage":{"service_tier":if self.mode=="wrong_tier"{"priority"}else{"standard"},"input_tokens":7,"cache_creation_input_tokens":0,"cache_read_input_tokens":2,"output_tokens":output}});
        if self.mode == "bad_usage" {
            reply["usage"]["input_tokens"] = json!(250000);
        }
        (200, reply)
    }
}
impl Respond for Peer {
    fn respond(&self, r: &Request) -> ResponseTemplate {
        let (s, b) = self.reply(r).unwrap_or_else(|e| {
            writeln!(std::io::stderr().lock(), "REVIEW_FIXTURE_FAILURE {e}").unwrap();
            (422, Value::Null)
        });
        ResponseTemplate::new(s).set_body_json(b)
    }
}
async fn local_wire(mode: &str) -> (Wire, WireLog) {
    let p = NativeRoleFixture::start().await;
    let foreign = NativeRoleFixture::start_anthropic().await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    for (primary, server) in [(true, p.server()), (false, foreign.server())] {
        assert_eq!(server.address().ip(), std::net::Ipv4Addr::LOCALHOST);
        Mock::given(any())
            .respond_with(Peer {
                primary,
                mode: mode.to_owned(),
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;
    }
    let wire = Wire::LocalAnthropic {
        primary: p,
        anthropic: foreign,
    };
    (wire, calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_contract_driver_child() {
    let Ok(mode) = std::env::var("OMS199_ANTHROPIC_CONTRACT") else {
        return;
    };
    assert!(matches!(
        mode.as_str(),
        "ok" | "both_pass_unrelated"
            | "repair_only_owner"
            | "reject_worker"
            | "reject_echo"
            | "reject_metadata"
            | "low_budget"
            | "wrong_metadata"
            | "quota"
            | "bad_usage"
            | "empty_refusal"
            | "empty_end_turn"
            | "wrong_tier"
            | "reserve_short"
            | "repair"
            | "decline_repair"
            | "unscoped_repair"
    ));
    assert_eq!(std::env::var("OPENAI_API_KEY").unwrap(), PRIMARY_KEY);
    assert_eq!(std::env::var("ANTHROPIC_API_KEY").unwrap(), SECONDARY_KEY);
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(
        std::env::var_os("SAKANA_HOME").map(std::path::PathBuf::from),
        Some(home.join(".sakana"))
    );
    let cwd = home.join("project");
    assert_eq!(
        std::fs::read_to_string(cwd.join(FILE)).unwrap(),
        "invalid initial JSON\n"
    );
    let (wire, calls) = local_wire(&mode).await;
    let budget = match mode.as_str() {
        "both_pass_unrelated" | "repair_only_owner" => 900000,
        "low_budget" => 128000,
        "reserve_short" => 204097,
        _ => 240000,
    };
    let mut files: Vec<String> = vec![FILE.into()];
    if two_workers::active(&mode) {
        assert_eq!(
            std::fs::read_to_string(cwd.join(two_workers::OTHER_FILE)).unwrap(),
            two_workers::OTHER_INITIAL
        );
        files.push(two_workers::OTHER_FILE.into());
    }
    let checks = files
        .iter()
        .map(|n| BuiltinProjectCheck::json(n.clone()).unwrap())
        .collect();
    let selection = ProjectSelection::new(files)
        .unwrap()
        .with_builtin_checks(checks)
        .unwrap();
    let (_keep, stop) = tokio::sync::watch::channel(false);
    let mut surface = Surface::open(true).unwrap();
    let result = surface
        .execute_using(
            Options {
                cwd: &cwd,
                prompt: Some(PRIVATE_REQUEST),
                model: Some("openai/gpt-6.2-sol"),
                effort: None,
                selection,
                overrides: SwarmRunOverrides {
                    max_agents: Some(if two_workers::active(&mode) { 2 } else { 1 }),
                    max_rounds: Some(if repair_mode(&mode) { 2 } else { 1 }),
                    token_budget: Some(budget),
                    ..Default::default()
                },
                version: "independent-b688-fixture",
                deny_network: false,
            },
            &stop,
            &wire,
        )
        .await;
    let (exit, early, reason) = match result {
        Ok(code) => (code, false, String::new()),
        Err(e) => (
            if Surface::is_cancelled(&e) { 130 } else { 1 },
            true,
            format!("{e:#}"),
        ),
    };
    let rows = calls.lock().unwrap().clone();
    writeln!(
        std::io::stdout().lock(),
        "ANTHROPIC_WITNESS {}",
        json!({"exit":exit,"early":early,"reason":reason,"requests":rows})
    )
    .unwrap();
}
