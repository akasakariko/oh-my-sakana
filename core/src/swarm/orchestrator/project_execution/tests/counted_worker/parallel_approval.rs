//! Deterministically settle a previously authorized sibling *between* another
//! Worker's native display and its confirmation. No sleeps, ambient accounts,
//! network destinations, counters, pre-approved replacements, or fake charges.
use super::*;
use crate::client::restricted_budget::ProviderRunBalance;
use crate::swarm::orchestrator::project_execution::native_worker_contract::{
    dispatch_owned_worker, PreparedWorkerInvocation,
};
use crate::swarm::orchestrator::provider_admission::NativeTransportSelection;
use std::ops::ControlFlow;

#[derive(Clone, Copy, PartialEq)]
enum Case {
    FreshCode,
    Replay,
    ChangedDependency,
    ExhaustedRefreshes,
}

fn setup_siblings(
    host: &mut SwarmHostIntake,
    conversation: &Conversation,
    tree: &PrivateProjectWorktree,
    count: usize,
    cancel: &CancellationToken,
) -> Vec<(WorkerInput, PreparedWorkerInvocation)> {
    (0..count)
        .map(|i| {
            let mut task = native_worker_input();
            task.task.id = format!("sibling-{i}");
            task.task.worker_name = format!("worker-c-{i}");
            task.task.owned_files = vec!["c.txt".into()];
            task.task.context_files.clear();
            let offer = host
                .prepare_native_project_worker(conversation, tree, &task, worker_settings(8))
                .unwrap();
            let code = offer.approval().code().to_owned();
            let consent = host
                .confirm_native_project_worker(conversation, tree, offer, &code, soon())
                .unwrap();
            (
                task,
                host.prepare_owned_worker_dispatch(conversation, tree, consent, cancel)
                    .unwrap(),
            )
        })
        .collect()
}

async fn settle_sibling(
    execution: &ProjectExecution,
    sibling: (WorkerInput, PreparedWorkerInvocation),
    text: &str,
    install: bool,
    cancel: &CancellationToken,
) {
    let (sibling_task, invocation) = sibling;
    let (peer, server) = scoped_broker_fixture(text).await;
    let contractor = dispatch_owned_worker(invocation, NativeTransportSelection::Fixture(peer))
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let (observation, request) =
        project_worker_admission(execution.state().unwrap().tree().unwrap(), &sibling_task)
            .unwrap();
    let reply = contractor.propose(request, cancel).await.unwrap();
    assert_eq!(reply.usage, exact_usage());
    if install {
        let mut state = execution.state().unwrap();
        reply
            .publication
            .unwrap()
            .accept(state.tree_mut().unwrap(), observation, reply.edits, cancel)
            .unwrap();
        drop(state);
    }
}

struct Displayed {
    code: String,
    count: String,
    generation: String,
    balance: ProviderRunBalance,
}
impl Displayed {
    fn new(offer: &NativeWorkerBrokerOffer) -> Self {
        let old = offer.approval().approval();
        Self {
            code: old.code().to_owned(),
            count: old.count_json().to_owned(),
            generation: old.generation_json().to_owned(),
            balance: old.run_balance(),
        }
    }
}

fn verify_new_offer(old: &Displayed, new: &NativeWorkerBrokerOffer, expires: Instant) {
    let next = new.approval().approval();
    assert!(next.budget_redisclosed() && next.file_dependencies_only());
    assert_ne!(next.code(), old.code);
    assert_eq!(
        (next.count_json(), next.generation_json()),
        (old.count.as_str(), old.generation.as_str())
    );
    assert_eq!(new.approval_watch().expires_at(), expires);
    let live = next.run_balance();
    assert_eq!(
        (
            live.remaining_tokens,
            live.remaining_counts,
            live.remaining_generations
        ),
        (
            old.balance.remaining_tokens - 5,
            old.balance.remaining_counts - 1,
            old.balance.remaining_generations - 1
        )
    );
}

fn execution_and_broker(
    tree: PrivateProjectWorktree,
    root: &Path,
) -> (Arc<ProjectExecution>, NativeWorkerBrokerHost) {
    let (registration, endpoint) = native_worker_broker(2).unwrap();
    let route = AuthorizedProjectRoute {
        owner: tree.fixture_gate(),
        roles: registration.fixture_route(),
        checks: vec![declared_check()],
        verifier: fixture_check_runner(Box::new(ReadFixtureCheck {
            calls: Arc::new(AtomicU32::new(0)),
            original: root.to_owned(),
        })),
        assignments: native_broker_assignments(),
        after_accept: None,
    };
    (ProjectExecution::new(tree, route, 120).unwrap(), endpoint)
}

async fn check(case: Case) {
    let original = tempfile::tempdir().unwrap();
    let root = original.path().canonicalize().unwrap();
    let (mut conversation, mut host, tree) = worker_project(&root);
    let cancel = CancellationToken::new();
    let mut target = native_worker_input();
    if case == Case::ChangedDependency {
        target.task.context_files = vec!["c.txt".into()];
    }
    let sibling_text = scoped_proposal(&tree, "c.txt");
    let (peer, target_server) = scoped_broker_fixture(&scoped_proposal(&tree, "a.txt")).await;
    let siblings = setup_siblings(
        &mut host,
        &conversation,
        &tree,
        if case == Case::ExhaustedRefreshes {
            5
        } else {
            1
        },
        &cancel,
    );
    let (execution, mut endpoint) = execution_and_broker(tree, &root);
    let mut run = Box::pin(execution.run_worker(target, &root, &cancel));
    let request = tokio::select! { req = endpoint.next() => req.unwrap(), _ = &mut run => panic!("finished before approval") };
    let mut offer = request
        .prepare(&mut host, &conversation, worker_settings(8))
        .unwrap();
    let expires = soon().min(offer.approval_watch().expires_at());
    let mut fresh_count = 0;
    let mut initial_code = None;
    for sibling in siblings {
        let old = Displayed::new(&offer);
        initial_code.get_or_insert_with(|| old.code.clone());
        settle_sibling(
            &execution,
            sibling,
            &sibling_text,
            case != Case::ExhaustedRefreshes,
            &cancel,
        )
        .await;
        assert!(target_server.received_requests().await.unwrap().is_empty());
        match offer.confirm_or_redisclose(&mut host, &conversation, &old.code, expires) {
            Ok(ControlFlow::Break(new)) => {
                fresh_count += 1;
                verify_new_offer(&old, &new, expires);
                offer = *new;
            }
            Ok(ControlFlow::Continue(_)) => panic!("an outdated balance cannot yield a dispatch"),
            Err(error) => {
                let reason = error.kind.to_string();
                match case {
                    Case::ChangedDependency => assert!(
                        fresh_count == 0 && reason.contains("dependency versions changed"),
                        "{reason}"
                    ),
                    Case::ExhaustedRefreshes => assert!(
                        fresh_count == 4 && reason.contains("budget changed before approval"),
                        "{reason}"
                    ),
                    Case::FreshCode | Case::Replay => panic!("unexpected failure {reason}"),
                }
                assert_eq!(run.await.unwrap_err().usage, CallUsage::default());
                assert!(target_server.received_requests().await.unwrap().is_empty());
                conversation.shutdown().await;
                return;
            }
        }
    }
    assert_eq!(fresh_count, 1);
    let code = if case == Case::Replay {
        initial_code.unwrap()
    } else {
        offer.approval().approval().code().to_owned()
    };
    let confirmation = offer.confirm_or_redisclose(&mut host, &conversation, &code, expires);
    if case == Case::Replay {
        assert!(
            confirmation.is_err() && target_server.received_requests().await.unwrap().is_empty()
        );
        assert_eq!(run.await.unwrap_err().usage, CallUsage::default());
    } else {
        assert!(case == Case::FreshCode);
        let dispatch = confirmation
            .unwrap()
            .continue_value()
            .expect("freshly confirmed");
        dispatch.execute_fixture(&conversation, peer).await;
        assert_eq!(run.await.unwrap().usage, exact_usage());
        assert_eq!(target_server.received_requests().await.unwrap().len(), 2);
    }
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "starting original\n"
    );
    conversation.shutdown().await;
}

#[tokio::test]
async fn unspent_offer_requires_new_code_at_exact_balance_and_same_scope() {
    for case in [
        Case::FreshCode,
        Case::Replay,
        Case::ChangedDependency,
        Case::ExhaustedRefreshes,
    ] {
        tokio::time::timeout(Duration::from_secs(15), check(case))
            .await
            .unwrap();
    }
}
