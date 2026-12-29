//! Exact inert native disclosure shared by the interactive and Linux headless frontends.
//! Rendering does not return a grant or perform I/O.
use super::{BuiltinCheckOffer, BuiltinProjectCheck, PrivateProjectOffer, ProviderRoleOffer};

/// Reversible ASCII representation with explicit delimiters so a native
/// path ending in whitespace cannot be mistaken for screen padding.
pub fn quoted_path_text(path: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in path.chars() {
        if ch == ' ' {
            // A space at a wrapped row's end is visually indistinguishable
            // from its terminal padding even with closing quotes later.
            quoted.push_str("\\x20");
        } else {
            quoted.extend(ch.escape_default());
        }
    }
    quoted.push('"');
    quoted
}

pub fn project_scope(offer: &PrivateProjectOffer, assignments: Option<&str>) -> Vec<String> {
    let mut lines = vec![
        "Swarm independent project worktree approval".to_owned(),
        format!("Session: {}", offer.session_id()),
        format!(
            "Project: {}",
            quoted_path_text(
                offer
                    .project()
                    .to_str()
                    .expect("native intake validates exact project path")
            )
        ),
        "Snapshot selected working-copy files (including existing edits).".to_owned(),
    ];
    for file in offer.files() {
        let action = if offer.is_new(file) {
            "Create absent path privately"
        } else {
            "Read and stage privately"
        };
        lines.push(format!("{action}: {file}"));
        if offer.can_delete(file) {
            lines.push(format!("Allow private deletion: {file}"));
        }
        if offer.can_change_executable(file) {
            lines.push(format!("Allow private executable mode change: {file}"));
        }
    }
    if let Some(assignments) = assignments {
        lines.push(format!(
            "Resolved roles and limits: {}",
            quoted_path_text(assignments)
        ));
    }
    for recipe in offer.builtin_checks() {
        lines.extend(builtin_recipe_lines(recipe));
        if recipe.is_approved_native() {
            lines.push("Confirming this project scope also permits a local readiness check before any model count or generation: read and rehash the displayed installed ELF program and runtime files and verify the declared interpreter and library dependencies. This readiness check reads no project content, does not execute the declared program and is not a test result.".into());
            lines.push("Before this scope approval, local readiness is metadata-only for your declared files. Each separately approved native launch will recheck the exact pinned image contents.".into());
        }
    }
    lines.extend([
                    "Separate private disk tree, no link to the original checkout.".to_owned(),
                    format!(
                        "Private retention parent: {}",
                        quoted_path_text(
                            offer
                                .retention_parent()
                                .to_str()
                                .expect("native intake validates exact parent path")
                        )
                    ),
                    "Owner-only private copies may remain; automatic deletion is not proven."
                        .to_owned(),
                    "Per approved run: max 64 directory attempts, 64 MiB seed, 32768 seed entries."
                        .to_owned(),
                    if offer.builtin_checks().is_empty() {
                        "No provider billing/disclosure approval; no workers will start.".to_owned()
                    } else if offer.builtin_checks().iter().any(BuiltinProjectCheck::is_oms_login) {
                        "This approves the fixed login regression as the required check, not a full-checkout test. Each model role and each exact check needs separate direct approval.".to_owned()
                    } else if offer.builtin_checks().iter().any(BuiltinProjectCheck::is_approved_native) {
                        "This selects the displayed native cases only. It does not authorize launching the declared program. Each model role and each exact native check needs a separate one-use approval.".to_owned()
                    } else {
                        "Approve these as relevant required checks, not substitutes for application tests. Each model role and exact repeated check needs separate direct approval; any other required test blocks verification.".to_owned()
                    },
                    "No changes will be applied to your checkout.".to_owned(),
                ]);
    lines
}
pub fn provider_role(offer: &ProviderRoleOffer) -> Vec<String> {
    let mut lines = vec![
            "Separate counted provider role approval".to_owned(),
            format!("Session: {}", quoted_path_text(offer.session_id())),
            format!(
                "Current main model (unchanged): {}",
                quoted_path_text(offer.current_session_model())
            ),
            format!("Role: {}", offer.role()),
            format!("Provider: {} at {}", offer.provider_id(), offer.authority()),
            if offer.provider_id() == "openai" {
                format!("Selected OpenAI model ID: {} (provider-managed, not an immutable snapshot). Standard service tier, no prompt-cache breakpoints, default reasoning effort. No model substitution.", offer.model())
            } else {
                format!("Pinned target model: {}", offer.model())
            },
            format!(
                "Private starting revision: {} / {}",
                offer.revision(),
                offer.tree_sha256()
            ),
            if offer.file_dependencies_only() {
                "Only selected private file identities and versions constrain this Worker scope; unrelated private files may change. The exact task and session remain bound.".to_owned()
            } else {
                "The entire exact private revision must stay current.".to_owned()
            },
            offer.secondary_profile_label().map_or_else(
                || "Use only the current session's already-selected credential.".to_owned(),
                |name| if offer.is_anthropic_worker() {
                    format!("Separate local secondary profile: {}. The primary session credential is never sent to this recipient. Only this Worker task, selected private files, addressed user corrections, host-generated shared-file notices and applicable file-specific repair notes in the displayed request go to official Anthropic. Review excerpts are model-authored and are not semantically redacted: read the exact text and decline if it is not appropriate to share. No other destination or role is approved.", quoted_path_text(name))
                } else {
                    format!("Separate local secondary profile: {}. The primary session credential is never sent to this recipient. The selected Worker task and file context go to the London region only; no other destination or role is approved.", quoted_path_text(name))
                }),

            "Provider-determined billing account and price are unknown; charges may apply."
                .to_owned(),
            format!(
                "Shared project run: {} tokens / {} counts / {} generations.",
                offer.token_budget(),
                offer.run_limits().count_requests,
                offer.run_limits().generation_requests
            ),
            format!(
                "Current balance: {} tokens / {} counts / {} generations.",
                offer.run_balance().remaining_tokens,
                offer.run_balance().remaining_counts,
                offer.run_balance().remaining_generations
            ),
            format!("This role max output: {} tokens.", offer.output_cap()),
            "At most one count and one generation per consent; no reset, retry or fallback."
                .to_owned(),
            "Exact count JSON (escaped for safe terminal display):".to_owned(),
            quoted_path_text(offer.count_json()),
            "Exact generation JSON (escaped for safe terminal display):".to_owned(),
            quoted_path_text(offer.generation_json()),
            "One-use local consent. The separate role executor may send only this pair.".to_owned(),
            "Confirming authorizes sending the displayed count request now and, if its budget and consent remain valid, the exact displayed generation request. Generation may be billed. No original checkout changes.".to_owned(),
        ];
    if offer.is_anthropic_worker() {
        // The estimate returned by count_tokens cannot establish a hard
        // bound. This carrier never calls it; reserve the full model window.
        let first = lines
            .iter()
            .position(|line| line.starts_with("At most one count"))
            .expect("native disclosure has count instructions");
        lines.truncate(first);
        lines.extend([
            format!("Worst-case token reservation per generation: {} (200000 full input window plus this output cap). Not actual usage or a price estimate.", offer.required_token_reservation()),
            "No count_tokens request: an estimate is not an upper bound. At most one text-only Messages generation; no cache writes requested, retry or fallback.".into(),
            "Exact generation JSON (escaped for safe terminal display):".into(),
            quoted_path_text(offer.generation_json()),
            "One-use local consent. Confirming authorizes sending only this exact POST if the full reservation and approval remain valid. Charges may apply; no original checkout changes.".into(),
        ]);
        lines.insert(
            5,
            format!(
                "POST {}/messages",
                crate::client::restricted_budget::anthropic_haiku::AUTHORITY
            ),
        );
    } else if offer.secondary_profile_label().is_some() {
        use crate::client::restricted_budget::bedrock_london::Route;
        lines.splice(
            5..5,
            [Route::CountTokens, Route::InvokeModel]
                .map(|route| format!("POST https://{}{}", route.host(), route.path())),
        );
    }
    if offer.budget_redisclosed() {
        lines.insert(1, "Shared balance changed. The previous code did not start this Worker. Review the updated balance and enter the new code to authorize it.".into());
    }
    lines
}
pub fn builtin_recipe_lines(recipe: &BuiltinProjectCheck) -> Vec<String> {
    if let Some((manifest, digest, count)) = recipe.native_manifest() {
        vec![
            format!("Required offline native check; primary file: {}", quoted_path_text(recipe.path())),
            format!("Exact immutable native manifest ({count} cases), SHA256: {digest}"),
            "Full private manifest: host program path and SHA256, literal argv, cwd=/work, selected inputs, pinned runtime files/mounts, stdin/expected stdout and total timeout_ms:".into(),
            quoted_path_text(manifest),
            "Only the declared frozen text inputs enter /work, read-only and non-executable. Offline isolation is required; there is no fallback to the ordinary shell or original checkout.".into(),
            "Choosing a recipe does not launch it. Only a separate direct confirmation can start one check on one exact private revision. A pass covers only the declared cases.".into(),
        ]
    } else if recipe.is_oms_login() {
        vec![
            "Fixed OMS login regression: does a second terminal restore the saved login selection?".into(),
            format!("Pinned public OMS base: {}", BuiltinProjectCheck::OMS_LOGIN_BASE),
            format!("Only working-copy input to the verifier: frozen {} at the approved private revision.", quoted_path_text(recipe.path())),
            "The verifier builds that public base with this one file replaced; it does not build or test your full checkout.".into(),
            "Two terminal sessions with a synthetic account and an isolated loopback service. No real credentials or external network for the check. Keep the dedicated worker host credential-free; real provider roles are not supported there.".into(),
            format!("Each check requires separate approval within 120 seconds. After confirmation, execution may take up to {} minutes.", BuiltinProjectCheck::OMS_LOGIN_MAX_RUNTIME.as_secs() / 60),
        ]
    } else if let Some((oracle, digest, count)) = recipe.javascript_oracle() {
        vec![
            format!("Required pure JS function: {}", quoted_path_text(recipe.path())),
            format!("Independent immutable host oracle ({count} cases): SHA256 {digest}"),
            quoted_path_text(oracle),
            "Each case: fresh isolated QuickJS-Wasm, JSON string input and JSON string result; host compares to fixed expected data.".into(),
            "No imported modules, tools bridge, host/project filesystem, network, subprocesses, Node/npm or native application tests.".into(),
        ]
    } else {
        vec![
            format!(
                "Required built-in JSON syntax: {}",
                quoted_path_text(recipe.path())
            ),
            "Locally parse one bounded JSON value. No schema or application tests.".into(),
        ]
    }
}

pub fn builtin_check(offer: &BuiltinCheckOffer) -> Vec<String> {
    let mut lines = vec![
        "Approve one exact enrolled built-in check".to_owned(),
        format!("Private run: {}", quoted_path_text(offer.run_id())),
        format!(
            "Private revision: {} / {}",
            offer.revision(),
            offer.tree_sha256()
        ),
        format!(
            "Selected immutable file: {}",
            quoted_path_text(offer.path())
        ),
    ];
    lines.extend(builtin_recipe_lines(offer.recipe()));
    if let Some((digest, bytes)) = offer.oms_login_source() {
        lines.push(format!("Frozen input: {bytes} bytes / SHA256 {digest}"));
    }
    for (path, version, bytes, digest) in offer.native_sources() {
        lines.push(format!(
            "Frozen native input {}: version {version}, {bytes} bytes, SHA256 {digest}",
            quoted_path_text(path)
        ));
    }
    lines.push(
        "One exact current revision only; expired, cancelled or superseded work is not accepted."
            .to_owned(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_login_disclosure_names_scope_and_separates_consent_from_execution_time() {
        let rows = builtin_recipe_lines(&BuiltinProjectCheck::oms_login()).join("\n");
        for required in [
            "second terminal",
            "b1aded55c4a4c5844131ea8aecca6e2bb821983a",
            "frozen \"cli/src/prefs.rs\"",
            "does not build or test your full checkout",
            "synthetic account",
            "No real credentials or external network",
            "within 120 seconds",
            "After confirmation, execution may take up to 48 minutes",
        ] {
            assert!(rows.contains(required), "missing scope: {required}");
        }
        assert!(!rows.contains("JSON syntax") && !rows.contains("pure JS"));
        let json = BuiltinProjectCheck::json("test.json".into()).unwrap();
        let js = BuiltinProjectCheck::javascript("test.js".into(), r#"[{"input":1,"expected":1}]"#)
            .unwrap();
        for other in [json, js] {
            assert!(!builtin_recipe_lines(&other).join("\n").contains("login"));
        }
    }
}
