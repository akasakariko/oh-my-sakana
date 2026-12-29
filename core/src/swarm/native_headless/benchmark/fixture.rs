//! Non-shipping round trip: actual foreground approval, production baseline
//! and Swarm, actual isolated JS oracle. The peer can only answer fixed,
//! local in-memory requests. It has no access to the terminal or verdicts
//! and never reports its own result as an independently measured pass.
use super::*;
use crate::client::restricted_budget::{NativeRoleFixture, MINI_MODEL};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use wiremock::{
    matchers::{method, path},
    Mock, Request, Respond, ResponseTemplate,
};

struct Peer {
    mode: String,
    roles: Vec<String>,
}
impl Peer {
    fn reply(&mut self, request: &Request) -> Result<Value> {
        let body: Value = request.body_json()?;
        ensure!(body["model"] == MINI_MODEL, "wrong benchmark model");
        let inner: Value = serde_json::from_str(
            body["input"][1]["content"]
                .as_str()
                .context("fixed role envelope")?,
        )?;
        let task: Value =
            serde_json::from_str(inner["task"].as_str().context("bound native task")?)?;
        let scope = task.get("decision").unwrap_or(&task);
        let kind = scope["kind"].as_str().context("role kind")?;
        let text=match kind {
            "private-project-worker-v1"=>{
                self.roles.push("worker".into());
                let file=&inner["selected_private_files"][0];
                ensure!(file["name"]==FILE,"unexpected source");
                let seed=file["text"].as_str().context("seed file bytes")?;
                let source=if seed==CASES[0].seed{
                    // A confident first baseline is deliberately *wrong*.
                    if self.roles.len()==1 {"raw => JSON.stringify(9)"} else {"raw => JSON.stringify(JSON.parse(raw).filter(n=>n%2===0).reduce((a,n)=>a+n,0))"}
                }else if seed==CASES[1].seed{
                    "raw => JSON.stringify(JSON.parse(raw).find(x=>x!==null) ?? null)"
                }else{anyhow::bail!("unapproved data in baseline fixture")};
                json!({"summary":"all good, according to the fixture model","handoff_note":null,
                    "edits":[{"name":FILE,"file_id":file["file_id"],"version":file["version"],"before_sha256":file["sha256"],"text":source}]})
            }
            "private-project-coordinator-v1"=>{
                self.roles.push("coordinator".into());
                json!({"summary":"repair the selected regression","tasks":[{
                    "id":"repair","worker_name":"worker","title":"repair the one file","instructions":"implement the stated behavior",
                    "owned_files":[FILE],"context_files":[]}],"checks":scope["required_check_descriptions"]})
            }
            "private-project-reviewer-v1"=>{
                self.roles.push("reviewer".into());
                ensure!(scope["check_records"][0]["status"]=="passed","normal Swarm did not independently rerun the real check");
                json!({"approved":true,"summary":"fresh check agrees","findings":[]})
            }
            _=>anyhow::bail!("undisclosed benchmark role")
        }.to_string();
        let usage = if self.mode == "uncertain" {
            Value::Null
        } else {
            json!({"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}})
        };
        Ok(
            json!({"id":"local-benchmark","object":"response","status":"completed","model":MINI_MODEL,"service_tier":"default",
            "output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}],"usage":usage}),
        )
    }
}
#[derive(Clone)]
struct Generation(Arc<Mutex<Peer>>);
impl Respond for Generation {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let result = self.0.lock().unwrap().reply(req);
        match result {
            Ok(value) => ResponseTemplate::new(200).set_body_json(value),
            Err(error) => {
                eprintln!("synthetic comparison peer: {error}");
                ResponseTemplate::new(422)
            }
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_benchmark_fixture_child() {
    let Ok(mode) = std::env::var("OMS199_BENCH_TEST") else {
        return;
    };
    assert!(matches!(
        mode.as_str(),
        "suite"
            | "uncertain"
            | "reject"
            | "too_small"
            | "overlap"
            | "token_floor"
            | "count_fee_floor"
    ));
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(
        std::env::var("OPENAI_API_KEY").unwrap(),
        "inert-oms199-fixed-benchmark"
    );
    assert_eq!(
        std::env::var_os("SAKANA_HOME").map(std::path::PathBuf::from),
        Some(home.join(".sakana"))
    );
    assert_eq!(
        std::env::temp_dir(),
        home.join(if mode == "overlap" { ".sakana" } else { "temp" })
    );
    let fixture = NativeRoleFixture::start().await;
    let server = fixture.server();
    let peer = Arc::new(Mutex::new(Peer {
        mode: mode.clone(),
        roles: Vec::new(),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/responses/input_tokens"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"object":"response.input_tokens","input_tokens":3})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(Generation(Arc::clone(&peer)))
        .mount(&server)
        .await;
    let (_tx, stop) = watch::channel(false);
    let result = Surface::open(true)
        .unwrap()
        .compare_using(
            Limits {
                model: format!("openai/{MINI_MODEL}"),
                tokens: if mode == "token_floor" { 64 } else { 400 },
                ceiling_micros: match mode.as_str() {
                    "too_small" => 1,
                    "count_fee_floor" => 772,
                    _ => 4000,
                },
                rate_per_million: 10_000_000,
                pair_fee: if mode == "count_fee_floor" { 2 } else { 0 },
            },
            None,
            "fixture",
            &stop,
            &Wire::Local(fixture),
        )
        .await;
    let requests = server.received_requests().await.unwrap();
    let roles = peer.lock().unwrap().roles.clone();
    assert_approved_wires(&requests);
    match mode.as_str() {
        "suite" => {
            assert_eq!(result.unwrap(), 0);
            assert_eq!(
                roles,
                [
                    "worker",
                    "coordinator",
                    "worker",
                    "reviewer",
                    "coordinator",
                    "worker",
                    "reviewer",
                    "worker"
                ]
            );
            assert_eq!(requests.len(), 16);
        }
        "uncertain" => {
            assert_eq!(result.unwrap(), 1);
            assert_eq!(roles, ["worker"]);
            assert_eq!(requests.len(), 2);
        }
        _ => {
            let error = result.unwrap_err();
            if matches!(mode.as_str(), "token_floor" | "count_fee_floor") {
                assert!(error.to_string().contains("no count request"), "{error}");
            }
            assert!(requests.is_empty());
        }
    }
}

fn assert_approved_wires(requests: &[Request]) {
    // Verify the receiver's actual bytes, not the mock's proposed model or a
    // string printed on the approval. No service, cache, reasoning or history
    // options may silently make the two arms incomparable.
    let (pairs, remainder) = requests.as_chunks::<2>();
    assert!(remainder.is_empty());
    for pair in pairs {
        assert_eq!(pair[0].url.path(), "/v1/responses/input_tokens");
        assert_eq!(pair[1].url.path(), "/v1/responses");
        let count: Value = pair[0].body_json().unwrap();
        let generation: Value = pair[1].body_json().unwrap();
        assert_eq!(
            count,
            json!({"model":"gpt-6.1-terra","input":generation["input"]})
        );
        assert_eq!(generation["model"], "gpt-6.1-terra");
        assert_eq!(generation["service_tier"], "default");
        assert_eq!(
            generation["prompt_cache_options"],
            json!({"mode":"explicit"})
        );
        assert_eq!(generation["max_output_tokens"], 25); // 100 per arm, same for both
        assert_eq!(generation["store"], false);
        assert_eq!(generation["stream"], false);
        assert_eq!(generation["truncation"], "disabled");
        assert!(["reasoning", "tools", "previous_response_id"]
            .iter()
            .all(|k| generation.get(*k).is_none()));
    }
}
