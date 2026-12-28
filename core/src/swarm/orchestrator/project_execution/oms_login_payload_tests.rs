//! Real native typed role offers at the size of the complete public repair.
//! The local comparison is explicitly synthetic, not an application receipt.
//! No endpoint is contacted and no consent is consumed or charged here.
use super::*;
use crate::client::{
    restricted_budget::{AUTHORITY, MODEL},
    HttpClient, LlmClient,
};
use crate::policy::Policy;
use crate::providers::Preset;
use crate::session::client::Conversation;
use crate::swarm::{
    native_disclosure, BuiltinProjectCheck, MessageBoard, NativeProjectWorkerSettings,
    NativeReviewerRequest, PlannedTask, ProjectCheckCancellation, ProjectCheckInput, ProjectEdit,
    ProjectLocalVerifier, ProjectSelection, ProviderRoleOffer, ProviderRoleRequest,
    SwarmHostIntake, SwarmRole, WorkerInput,
};
use serde_json::Value;
use std::io::Write as _;
use std::time::{Duration, Instant};

const PUBLIC_FILE: &str =
    include_str!("../../project_tree/fixtures/oms_login_v1_public_prefs.rs.txt");
const FILE: &str = BuiltinProjectCheck::OMS_LOGIN_PATH;

struct DataComparison;
impl ProjectLocalVerifier for DataComparison {
    fn verify(
        &mut self,
        input: &mut ProjectCheckInput<'_>,
        stop: &ProjectCheckCancellation<'_>,
    ) -> Result<Vec<CheckRecord>> {
        ensure!(
            !stop.is_cancelled() && input.read_selected(FILE)? == Some(PUBLIC_FILE),
            "public fixture bytes did not match"
        );
        Ok(vec![CheckRecord {
            name: "Local byte comparison, not login".into(),
            command: "typed public data fixture".into(),
            status: CheckStatus::Passed,
            exit_code: None,
            output: "synthetic only".into(),
            duration_ms: 0,
        }])
    }
}

fn settings() -> NativeProjectWorkerSettings {
    NativeProjectWorkerSettings {
        provider_id: "openai".into(),
        model_slug: MODEL.into(),
        total_token_limit: 64_000,
        total_count_requests: 12,
        total_generation_requests: 12,
        output_token_limit: 4096,
    }
}

fn work_input() -> WorkerInput {
    WorkerInput {
        round: 2, request: "Repair persistence across two native terminals".into(),
        task: PlannedTask { id:"fix".into(), worker_name:"worker".into(), title:"Repair login".into(),
            instructions:"Replace only the enrolled prefs.rs source; retain ordinary behavior.".into(),
            context_files:vec![], owned_files:vec![FILE.into()] },
        scoped_files_context: String::new(), board_updates: vec![],
        repair_feedback: Some("The first native two-terminal check reported lost startup preference. Repair the selected file and return its complete contents.".into()),
        board: MessageBoard::new(),
    }
}

fn envelope(offer: &ProviderRoleOffer, role: SwarmRole) -> Value {
    let count: Value = serde_json::from_str(offer.count_json()).unwrap();
    let generation: Value = serde_json::from_str(offer.generation_json()).unwrap();
    assert_eq!(offer.role(), role);
    assert_eq!(count["input"], generation["input"]);
    assert_eq!(generation["max_output_tokens"], 4096);
    assert_eq!(offer.run_balance().remaining_tokens, 64_000);
    let lines = native_disclosure::provider_role(offer);
    for doc in [offer.count_json(), offer.generation_json()] {
        assert!(lines.contains(&native_disclosure::quoted_path_text(doc)));
    }
    let pages = crate::swarm::native_headless::fixture_native_approval_pages(&lines).unwrap();
    assert!(!pages.is_empty());
    let text = count["input"][1]["content"].as_str().unwrap();
    writeln!(std::io::stderr().lock(), "public fixed {role}: complete {}-byte payload, count {} bytes, generation {} bytes, {} actual native pages at 80x24; zero sends",
        text.len(), offer.count_json().len(), offer.generation_json().len(), pages.len()).unwrap();
    serde_json::from_str(text).unwrap()
}

fn raw_request() -> ProviderRoleRequest {
    ProviderRoleRequest {
        role: SwarmRole::Worker,
        provider_id: "openai".into(),
        model_slug: MODEL.into(),
        selected_files: vec![FILE.into()],
        task: "generic role must retain its ordinary scope; ".repeat(16),
        total_token_limit: 64_000,
        total_count_requests: 12,
        total_generation_requests: 12,
        output_token_limit: 4096,
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one ordered byte-for-byte public repair scope through all three independent native role approvals; no provider dispatch"
)]
async fn fixed_oms_login_real_sized_native_role_offers_preserve_full_worker_and_reviewer_documents()
{
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("cli/src")).unwrap();
    let red = PUBLIC_FILE.replace(
        "        providers::set_startup_preference(namespace);",
        "        drop(namespace); // #195 synthetic loss of startup preference",
    );
    std::fs::write(root.join(FILE), &red).unwrap();
    let client = LlmClient::Http(
        HttpClient::new(AUTHORITY, "inert-never-sent-key", "fixture-size-only")
            .with_provider(&Preset::OpenAi.provider()),
    )
    .with_retry();
    let mut conversation = Conversation::spawn_native_swarm_host(
        client,
        &root,
        Policy::workspace_write([root.clone()]),
    )
    .unwrap();
    let mut host = SwarmHostIntake::default();
    let selection = ProjectSelection::new(vec![FILE.into()]).unwrap();
    let offer = host
        .prepare_project_worktree(&conversation, selection)
        .unwrap();
    let code = offer.code().to_owned();
    let mut tree = host
        .confirm_project_worktree(
            offer,
            &code,
            &conversation,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
    let input = work_input();
    let (_, worker) = project_worker_admission(&tree, &input).unwrap();
    assert!(
        host.prepare_worker_request(&conversation, &tree, &worker, settings(), true)
            .is_err(),
        "ordinary typed role still bounded at 8KiB"
    );
    let observed = tree.observe(&[FILE.into()]).unwrap();
    let file = &observed.files()[0];
    let edit = ProjectEdit {
        name: FILE.into(),
        file_id: file.file_id,
        version: file.version,
        before_sha256: file.sha256.clone(),
        text: Some(PUBLIC_FILE.into()),
        executable: None,
    };
    let cancel = CancellationToken::new();
    tree.accept_edits(observed, vec![edit], &cancel).unwrap();
    let checked = tree.verify_current(&mut DataComparison, &cancel).unwrap();
    let full_diff = tree.review_input().unwrap().patch().to_owned();
    assert!(full_diff.len() > 15_000);
    tree.fixture_fixed_role_envelopes_only().unwrap();
    assert!(
        host.prepare_provider_role(&conversation, &tree, raw_request())
            .is_err(),
        "the public generic Worker cannot use these fixed typed ceilings"
    );

    let required = [BuiltinProjectCheck::oms_login().planned()];
    assert!(host
        .prepare_native_project_coordinator(
            &conversation,
            &tree,
            &input.request,
            &required,
            vec![FILE.into()],
            settings()
        )
        .is_err());
    let coordinator = host
        .prepare_native_project_coordinator(
            &conversation,
            &tree,
            &input.request,
            &required,
            vec![],
            settings(),
        )
        .unwrap();
    let coordinated = envelope(coordinator.approval(), SwarmRole::Coordinator);
    assert_eq!(coordinated["selected_private_files"], serde_json::json!([]));
    let decision: Value = serde_json::from_str(coordinated["task"].as_str().unwrap()).unwrap();
    assert_eq!(
        decision["decision"]["selected_paths"],
        serde_json::json!([FILE])
    );
    assert!(!coordinated.to_string().contains("set_startup_preference"));

    let (_, request) = project_worker_admission(&tree, &input).unwrap();
    let worker = host
        .prepare_worker_request(&conversation, &tree, &request, settings(), true)
        .unwrap();
    assert!(worker.approval().file_dependencies_only());
    let worker = envelope(worker.approval(), SwarmRole::Worker);
    assert_eq!(
        worker["selected_private_files"][0]["text"].as_str(),
        Some(PUBLIC_FILE)
    );
    assert_eq!(
        worker["selected_private_files"].as_array().unwrap().len(),
        1
    );
    let task: Value = serde_json::from_str(worker["task"].as_str().unwrap()).unwrap();
    assert_eq!(
        task["repair_feedback"].as_str(),
        input.repair_feedback.as_deref()
    );
    let mut too_large = work_input();
    too_large.repair_feedback = Some("x".repeat(24 * 1024));
    let (_, oversized) = project_worker_admission(&tree, &too_large).unwrap();
    assert!(host
        .prepare_worker_request(&conversation, &tree, &oversized, settings(), true)
        .is_err());

    let reviewer = host
        .prepare_native_project_reviewer(
            &conversation,
            &tree,
            NativeReviewerRequest {
                round: 2,
                request: &input.request,
                checked: &checked,
                user_corrections: &[],
            },
            settings(),
        )
        .unwrap();
    let reviewed = envelope(reviewer.approval(), SwarmRole::Reviewer);
    assert_eq!(reviewed["selected_private_files"], serde_json::json!([]));
    let task: Value = serde_json::from_str(reviewed["task"].as_str().unwrap()).unwrap();
    assert_eq!(
        task["decision"]["exact_diff"].as_str(),
        Some(full_diff.as_str())
    );
    assert!(task["decision"]["check_evidence"]
        .as_str()
        .unwrap()
        .contains("synthetic"));
    assert_eq!(std::fs::read_to_string(root.join(FILE)).unwrap(), red);
    conversation.shutdown().await;
}
