//! Skills loader middleware.
//!
//! A Sakana Code WASM middleware component (`sakanacode:middleware` world) that runs at
//! `model.before_call` and `tool.before_execute`.
//!
//! 1. `model.before_call` scans the project's and user's `.sakana/skills` and
//!    `.agents/skills` directories for `skill_id/SKILL.md` entries, appends a compact
//!    *index* to the base system prompt via `model.system.replace`, and injects
//!    the `read_skill` tool declaration via `model.tool.inject`. Progressive
//!    disclosure: only names and descriptions live in the prompt.
//! 2. `tool.before_execute` intercepts calls to `read_skill` and answers them
//!    directly with `tool.short_circuit`, so the tool needs no host-side
//!    implementation and the body is read only when the model asks for it.
//! 3. The `slash-commands` export lists every skill as a `/skill-id` command
//!    the user can type, unless its frontmatter says `user-invocable: false`.
//! 4. When the user sends such a command, `model.before_call` answers the
//!    model call with a `read_skill` call for that skill (`model.short_circuit`),
//!    so the skill reaches the model the same way as when the model reads it
//!    itself, right after the command and the arguments the user typed.
//!
//! Security / capability notes:
//! - The module only *reads* skills under `{cwd}` and `{home}`. The host
//!   preopens the project and the user's skill directories read-only (WASI linked);
//!   no writes, no network.

use std::collections::BTreeMap;
use std::path::{Component as PathComponent, Path};

#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::sakanacode::middleware::host;
use bindings::Guest;

use minijinja::{context, Environment, UndefinedBehavior};
use protocol::{
    ExtCmd, FunctionCall, Message, MiddlewareAction, MiddlewareContext, MiddlewareEventEnvelope,
    MiddlewareEventPayload, ModelBeforeCallPayload, ModelShortCircuit, ModelShortCircuitType,
    ModelSystemReplace, ModelSystemReplaceType, ModelToolInject, ModelToolInjectType,
    ModelUserInject, ModelUserInjectType, SlashCommandsResponse, ToolBeforeExecutePayload,
    ToolCall, ToolShortCircuit, ToolShortCircuitType,
};
use sakanacode_sdk::middleware as protocol;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Skill directories within each home or project root, from lower to higher precedence.
const SKILLS_DIRS: [&str; 2] = [".sakana/skills", ".agents/skills"];

/// The file we read inside each skill directory.
const SKILL_FILE: &str = "SKILL.md";

/// Fallback index template if the manifest supplies none.
const DEFAULT_TEMPLATE: &str = r#"
# SKILLs

The following skills are available. To use a skill, read its full instructions with the read_skill tool, then follow them:

{% for skill in skills %}- `{{ skill.id }}`: {{ skill.description }}
{% endfor %}"#;

const PREFIX_FOR_EMBEDDED: &str = "builtin:";

const EMBEDDED_SKILLS: &[(&str, &str)] = &[
    (
        "sakanacode",
        include_str!("../embedded-skills/sakanacode.md"),
    ),
    (
        "middleware_development",
        include_str!("../embedded-skills/middleware_development.md"),
    ),
];

/// A virtual tool declared at `model.before_call` and answered at `tool.before_execute`.
///
/// Implementing this trait pairs the tool's schema declaration with its
/// short-circuit handler, so the two cannot drift apart. `Args` keeps argument
/// decoding typed even though the host carries JSON between the hooks.
trait InjectedTool {
    /// Typed arguments decoded from `ToolBeforeExecutePayload::tool_input`.
    type Args: DeserializeOwned;

    /// Tool name exposed to the model.
    const NAME: &'static str;

    /// Describe what the tool does for the model.
    fn description(&self) -> &str;

    /// Build the schema parameters accepted by `Self::Args`.
    fn parameters(&self) -> protocol::ToolParameters;

    /// Execute the tool with decoded arguments and return the text output.
    fn invoke(&self, args: Self::Args) -> Result<String, String>;

    /// Build the `model.tool.inject` action that declares this tool.
    fn inject_action(&self) -> MiddlewareAction {
        MiddlewareAction::ModelToolInject(ModelToolInject {
            type_: ModelToolInjectType::ModelToolInject,
            name: Self::NAME.to_owned(),
            description: self.description().to_owned(),
            parameters: self.parameters(),
        })
    }

    /// Match a `tool.before_execute` payload and return a `tool.short_circuit` action.
    ///
    /// Failures become the tool result the model reads, so a bad argument value
    /// is corrected by the model rather than aborting the turn.
    fn try_short_circuit(&self, payload: &ToolBeforeExecutePayload) -> Option<MiddlewareAction> {
        if payload.tool_name != Self::NAME {
            return None;
        }
        let (result, exit_code) = match serde_json::from_str::<Self::Args>(&payload.tool_input) {
            Ok(args) => match self.invoke(args) {
                Ok(output) => (output, Some(0)),
                Err(error) => (format!("error: {error}"), Some(1)),
            },
            Err(error) => (
                format!("error: invalid arguments for {}: {error}", Self::NAME),
                Some(1),
            ),
        };
        Some(MiddlewareAction::ToolShortCircuit(ToolShortCircuit {
            exit_code,
            type_: ToolShortCircuitType::ToolShortCircuit,
            result,
        }))
    }
}

/// Arguments decoded from a `read_skill` tool call.
#[derive(Deserialize)]
struct ReadSkillArgs {
    // Models occasionally spell the skill id `skill_id`; accept it so a small
    // naming slip does not turn into a failed call.
    #[serde(alias = "skill_id")]
    id: String,
}

/// The injected `read_skill` tool, bound to one turn's skill roots.
struct ReadSkillTool<'a> {
    cwd: &'a str,
    home: &'a str,
}

impl InjectedTool for ReadSkillTool<'_> {
    type Args = ReadSkillArgs;

    const NAME: &'static str = "read_skill";

    fn description(&self) -> &str {
        "Read the full instructions (SKILL.md) of an available skill by its id."
    }

    fn parameters(&self) -> protocol::ToolParameters {
        let mut properties = std::collections::HashMap::new();
        properties.insert(
            "id".to_owned(),
            protocol::ToolParameterProperty {
                description: "The skill id to read, as listed in the available skills.".to_owned(),
                type_: protocol::ToolParameterPropertyType::String("string".to_owned()),
            },
        );
        protocol::ToolParameters {
            properties,
            required: vec!["id".to_owned()],
            type_: "object".to_owned(),
        }
    }

    fn invoke(&self, args: Self::Args) -> Result<String, String> {
        // Trim once here so a padded id reaches both the builtin lookup and the
        // file lookup the same way.
        let id = args.id.trim();
        if let Some(id) = id.strip_prefix(PREFIX_FOR_EMBEDDED) {
            for (k, content) in EMBEDDED_SKILLS {
                if *k == id {
                    return Ok(format!("Builtin skill is pasted below.\n---\n{content}"));
                }
            }
            Err(format!("embedded skill not found: {id}"))
        } else {
            read_skill_content(self.cwd, self.home, id)
        }
    }
}

/// Yaml front-matter
#[derive(Clone, Debug, Deserialize)]
struct Frontmatter {
    #[allow(dead_code, reason = "Just for checking format.")]
    name: String,
    description: String,
    /// `description` translated into other languages, keyed by locale tag such as `ja`.
    #[serde(default)]
    description_localized: BTreeMap<String, String>,
    #[serde(rename = "_sakana_supported_ui_kinds")]
    supported_ui_kinds: Option<Vec<String>>,
    /// Whether the user may type `/skill-id` to invoke this skill.
    ///
    /// Skills meant only for the model to read on its own opt out with
    /// `user-invocable: false`.
    #[serde(rename = "user-invocable", default = "default_true")]
    user_invocable: bool,
}

fn default_true() -> bool {
    true
}

impl Frontmatter {
    /// Parse a leading `---`-delimited YAML frontmatter block from Markdown content.
    pub fn read_from_md(content: &str) -> Result<Option<Self>, serde_yaml::Error> {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut lines = content.lines();
        if lines.next().map(str::trim) != Some("---") {
            return Ok(None);
        }
        let mut buffer = String::new();
        for line in lines {
            if line.trim() == "---" {
                return serde_yaml::from_str(&buffer).map(Option::Some);
            }
            buffer.push_str(line);
            buffer.push('\n');
        }
        Ok(None)
    }

    /// Check if this skill is relevant for the given context.
    pub fn check_context(&self, context: &MiddlewareContext) -> bool {
        let mut ret = true;
        if let Some(supports) = &self.supported_ui_kinds {
            ret &= supports.contains(&context.ui_kind);
        }
        ret
    }
}

/// Manifest `[parameters]` for this module.
#[derive(Deserialize, Default)]
struct Parameters {
    #[serde(default)]
    template: String,
}

struct Component;

impl Guest for Component {
    /// Handle one serialized `MiddlewareEventEnvelope`, returning a serialized
    /// `MiddlewareModuleResponse`.
    fn handle(event_json: String) -> String {
        handle_inner(&event_json)
    }

    /// Handle one serialized `MiddlewareContext`, returning a serialized
    /// `SlashCommandsResponse`.
    fn slash_commands(context_json: String) -> String {
        slash_commands_inner(&context_json)
    }
}

/// A valid, action-free response.
fn empty_response(invocation_id: &str) -> String {
    response(invocation_id, Vec::new())
}

fn response(invocation_id: &str, actions: Vec<MiddlewareAction>) -> String {
    json!({
        "plugin_api": "sakanacode.middleware.v0",
        "invocation_id": invocation_id,
        "actions": actions,
    })
    .to_string()
}

fn handle_inner(event_json: &str) -> String {
    let event: MiddlewareEventEnvelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(error) => {
            host::log("warn", &format!("skills_loader: invalid event: {error}"));
            return empty_response("");
        }
    };

    let cwd = event.runtime.cwd.trim_end_matches('/');
    let home = event.runtime.home.trim_end_matches('/');
    let read_skill = ReadSkillTool { cwd, home };

    let actions = match &event.payload {
        // The assembled request messages are needed to preserve the existing
        // base system prompt while appending the skills index to it.
        MiddlewareEventPayload::ModelBeforeCallPayload(payload) => {
            let parameters = serde_json::from_str::<Parameters>(&host::parameters())
                .unwrap_or_else(|e| {
                    host::log(
                        "warn",
                        &format!("skills_loader: invalid parameters, using default: {e}"),
                    );
                    Parameters::default()
                });
            let template = if parameters.template.trim().is_empty() {
                DEFAULT_TEMPLATE
            } else {
                &parameters.template
            };
            build_model_before_actions(
                payload,
                &read_skill,
                &event.runtime,
                template,
                &event.invocation_id,
            )
        }
        MiddlewareEventPayload::ToolBeforeExecutePayload(payload) => {
            read_skill.try_short_circuit(payload).into_iter().collect()
        }
        _ => Vec::new(),
    };

    response(&event.invocation_id, actions)
}

fn slash_commands_inner(context_json: &str) -> String {
    let commands = match serde_json::from_str::<MiddlewareContext>(context_json) {
        Ok(runtime) => {
            let cwd = runtime.cwd.trim_end_matches('/');
            let home = runtime.home.trim_end_matches('/');
            skill_commands(&discover_skills(cwd, home, &runtime))
        }
        Err(error) => {
            host::log("warn", &format!("skills_loader: invalid context: {error}"));
            Vec::new()
        }
    };
    serde_json::to_string(&SlashCommandsResponse { commands })
        .expect("SlashCommandsResponse must always be serializable")
}

/// Build one `/skill-id` command for each user-invocable skill.
///
/// Builtin skills are offered without the `builtin:` prefix, which only
/// distinguishes them for the model's `read_skill` tool.
fn skill_commands(skills: &[SkillMeta]) -> Vec<ExtCmd> {
    skills
        .iter()
        .filter(|skill| skill.user_invocable)
        .map(|skill| {
            let mut descriptions: std::collections::HashMap<_, _> =
                skill.description_localized.clone().into_iter().collect();
            // The protocol reserves the empty key for the default description.
            descriptions.insert(String::new(), skill.description.clone());
            ExtCmd {
                // The host fills in the id of the module that returned this.
                module_id: String::new(),
                name: command_name(skill).to_owned(),
                descriptions,
            }
        })
        .collect()
}

/// The name the user types after `/` to invoke `skill`.
///
/// Builtin skills are offered without the `builtin:` prefix, which only
/// distinguishes them for the model's `read_skill` tool.
fn command_name(skill: &SkillMeta) -> &str {
    skill
        .id
        .strip_prefix(PREFIX_FOR_EMBEDDED)
        .unwrap_or(&skill.id)
}

/// Answer the model call with a `read_skill` call when the user just invoked
/// a skill as a slash command.
///
/// Only the last message counts: once the skill has been read, the next call
/// ends with its tool result, so the command is expanded exactly once.
fn expand_invoked_skill(
    payload: &ModelBeforeCallPayload,
    skills: &[SkillMeta],
    call_id: &str,
) -> Option<MiddlewareAction> {
    let last = payload.messages.last()?;
    if last.role != "user" || !last.is_cmd {
        return None;
    }
    let name = last
        .content
        .as_deref()?
        .trim_start()
        .strip_prefix('/')?
        .split_whitespace()
        .next()?;
    let skill = skills
        .iter()
        .find(|skill| skill.user_invocable && command_name(skill) == name)?;
    let arguments = serde_json::to_string(&serde_json::json!({ "id": skill.id }))
        .expect("a JSON object is always serializable");
    Some(MiddlewareAction::ModelShortCircuit(ModelShortCircuit {
        type_: ModelShortCircuitType::ModelShortCircuit,
        message: Message {
            role: "assistant".to_owned(),
            // No text: the reply is the tool call alone, as a model's would be.
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: call_id.to_owned(),
                type_: "function".to_owned(),
                function: FunctionCall {
                    name: ReadSkillTool::NAME.to_owned(),
                    arguments,
                },
            }]),
            tool_call_id: None,
            response_items: Vec::new(),
            attachments: Vec::new(),
            is_cmd: false,
        },
    }))
}

/// Leave headroom under the host's 64 KiB persistent state limit for JSON escaping.
const MAX_SNAPSHOT_BYTES: usize = 56 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct SkillsSnapshot {
    compaction_count: u64,
    cwd: String,
    home: String,
    ui_kind: String,
    index: Option<String>,
}

fn ends_with_command(messages: &[Message]) -> bool {
    messages
        .last()
        .is_some_and(|message| message.role == "user" && message.is_cmd)
}

fn resolve_skills_snapshot(
    read_skill: &ReadSkillTool<'_>,
    runtime: &MiddlewareContext,
    current: &Option<String>,
) -> (Option<String>, bool) {
    if let Ok(snapshot) = serde_json::from_str::<SkillsSnapshot>(&host::get_state()) {
        if snapshot.compaction_count == runtime.compaction_count
            && snapshot.cwd == read_skill.cwd
            && snapshot.home == read_skill.home
            && snapshot.ui_kind == runtime.ui_kind
        {
            return (snapshot.index, true);
        }
    }
    let snapshot = SkillsSnapshot {
        compaction_count: runtime.compaction_count,
        cwd: read_skill.cwd.to_owned(),
        home: read_skill.home.to_owned(),
        ui_kind: runtime.ui_kind.clone(),
        index: current.clone(),
    };
    if let Ok(serialized) = serde_json::to_string(&snapshot) {
        if serialized.len() <= MAX_SNAPSHOT_BYTES {
            host::set_state(&serialized);
            return (snapshot.index, true);
        }
    }
    host::set_state("null");
    (current.clone(), false)
}

/// Discover the skills, log how many were found, and build `model.before_call` actions.
///
/// `invocation_id` differs on every call, so it names the `read_skill` call a
/// slash command expands into.
fn build_model_before_actions(
    payload: &ModelBeforeCallPayload,
    read_skill: &ReadSkillTool<'_>,
    runtime: &MiddlewareContext,
    template: &str,
    invocation_id: &str,
) -> Vec<MiddlewareAction> {
    let skills = discover_skills(read_skill.cwd, read_skill.home, runtime);
    let call_id = format!("skill-{invocation_id}");
    let short_circuit = expand_invoked_skill(payload, &skills, &call_id);
    let current_index = if skills.is_empty() {
        None
    } else {
        match render_index(template, &skills) {
            Ok(index) => {
                let trimmed = index.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Err(e) => {
                host::log(
                    "warn",
                    &format!("skills_loader: template render failed: {e}"),
                );
                return short_circuit.into_iter().collect();
            }
        }
    };

    let (baseline_index, snapshot_active) =
        resolve_skills_snapshot(read_skill, runtime, &current_index);

    let mut actions = Vec::new();
    if let Some(base_index) = baseline_index.as_deref() {
        host::log(
            "info",
            &format!("skills_loader: injecting {} skill(s)", skills.len()),
        );
        let existing_system_prompt = payload
            .messages
            .iter()
            .find(|message| message.role == "system")
            .and_then(|message| message.content.as_deref())
            .unwrap_or("");
        let replacement = append_section(existing_system_prompt, base_index);
        actions.push(MiddlewareAction::ModelSystemReplace(ModelSystemReplace {
            type_: ModelSystemReplaceType::ModelSystemReplace,
            content: replacement,
        }));
        actions.push(read_skill.inject_action());
    }

    if snapshot_active
        && current_index != baseline_index
        && short_circuit.is_none()
        && !ends_with_command(&payload.messages)
    {
        if baseline_index.is_none() && current_index.is_some() {
            actions.push(read_skill.inject_action());
        }
        let delta = match current_index.as_deref() {
            Some(updated) => format!(
                "Available skills changed during this session (superseding the earlier skills index in the system prompt):\n\n{updated}"
            ),
            None => "All previously listed skills were removed during this session; disregard the earlier skills index in the system prompt.".to_owned(),
        };
        actions.push(MiddlewareAction::ModelUserInject(ModelUserInject {
            type_: ModelUserInjectType::ModelUserInject,
            content: delta,
        }));
    }

    actions.extend(short_circuit);
    actions
}

/// Build the `model.before_call` actions when at least one skill is available.
#[cfg(test)]
fn before_model_call(
    payload: &ModelBeforeCallPayload,
    read_skill: &ReadSkillTool<'_>,
    skills: &[SkillMeta],
    template: &str,
) -> Result<Vec<MiddlewareAction>, minijinja::Error> {
    // An empty index would still render the template's header text, so guard
    // here as well as in the caller: no skills means no prompt section and no
    // tool the model could never usefully call.
    if skills.is_empty() {
        return Ok(Vec::new());
    }
    let index = render_index(template, skills)?;
    if index.trim().is_empty() {
        return Ok(Vec::new());
    }

    let existing_system_prompt = payload
        .messages
        .iter()
        .find(|message| message.role == "system")
        .and_then(|message| message.content.as_deref())
        .unwrap_or("");
    let replacement = append_section(existing_system_prompt, &index);

    Ok(vec![
        MiddlewareAction::ModelSystemReplace(ModelSystemReplace {
            type_: ModelSystemReplaceType::ModelSystemReplace,
            content: replacement,
        }),
        read_skill.inject_action(),
    ])
}

/// Append `section` to the existing base system prompt, preserving it.
fn append_section(existing_system_prompt: &str, section: &str) -> String {
    let existing = existing_system_prompt.trim_end();
    if existing.is_empty() {
        section.trim().to_owned()
    } else {
        format!("{existing}\n\n{}", section.trim())
    }
}

/// One discovered skill: its id, optional description, and where its
/// `SKILL.md` lives (shown by templates that still want the location).
#[derive(Serialize)]
struct SkillMeta {
    id: String,
    description: String,
    path: Option<String>,
    // The two fields below are only for slash commands; skipping them keeps
    // the template context documented in `manifest.toml` unchanged.
    #[serde(skip)]
    description_localized: BTreeMap<String, String>,
    #[serde(skip)]
    user_invocable: bool,
}

impl SkillMeta {
    /// Describe the skill `id` from its parsed frontmatter.
    fn new(id: String, path: Option<String>, frontmatter: Frontmatter) -> Self {
        Self {
            id,
            description: frontmatter.description,
            path,
            description_localized: frontmatter.description_localized,
            user_invocable: frontmatter.user_invocable,
        }
    }
}

/// Discover skills from both supported directories in the home and project.
///
/// Project skills override user skills; within each scope, `.agents` overrides
/// `.sakana`. The index is sorted by id for stability.
fn discover_skills(cwd: &str, home: &str, runtime: &MiddlewareContext) -> Vec<SkillMeta> {
    let mut by_id: BTreeMap<String, SkillMeta> = BTreeMap::new();

    // Builtin skills
    for (id, content) in EMBEDDED_SKILLS {
        let frontmatter = Frontmatter::read_from_md(content)
            .expect("embedded skill must be valid.")
            .expect("embedded skill must contain front matter");
        if frontmatter.check_context(runtime) {
            let id = format!("{}{}", PREFIX_FOR_EMBEDDED, id);
            by_id.insert(id.clone(), SkillMeta::new(id, None, frontmatter));
        }
    }

    // Keep the documented template paths, but use only logical scope names for diagnostics.
    for (base, scope, project_relative) in [(home, "user", false), (cwd, "project", true)] {
        if base.is_empty() {
            continue;
        }
        for dir in SKILLS_DIRS {
            let root = format!("{base}/{dir}");
            let scan = scan_skills(&root, if project_relative { dir } else { &root }, runtime);
            if scan.root_unavailable {
                host::log("warn", &format!(
                    "skills_loader: {scope} {dir}: declared skills root unavailable; other roots still scanned"
                ));
            } else if scan.unavailable_entries != 0 {
                host::log("warn", &format!(
                    "skills_loader: {scope} {dir}: {} unavailable skill entries skipped; check linked directories and their SKILL.md",
                    scan.unavailable_entries
                ));
            }
            for skill in scan.skills {
                by_id.insert(skill.id.clone(), skill);
            }
        }
    }

    by_id.into_values().collect()
}

/// Read the `SKILL.md` content for `id` in discovery's reverse precedence order.
fn read_skill_content(cwd: &str, home: &str, id: &str) -> Result<String, String> {
    if !is_valid_skill_id(id) {
        return Err(format!("invalid skill id: {id:?}"));
    }
    let mut declared = false;
    for (base, scope) in [(cwd, "project"), (home, "user")] {
        if base.is_empty() {
            continue;
        }
        for dir in SKILLS_DIRS.into_iter().rev() {
            let entry = Path::new(base).join(dir).join(id);
            let manifest = entry.join(SKILL_FILE);
            match std::fs::read_to_string(&manifest) {
                Ok(content) => return Ok(format!(
                    "SKILL.md read from {scope} {dir}/{id}/{SKILL_FILE} is pasted below.\n---\n{content}"
                )),
                // A failed declaration must not shadow a readable lower-priority copy.
                Err(error) if !declared => declared = unavailable_declaration(&entry, &manifest, &error),
                Err(_) => {}
            }
        }
    }
    if declared {
        Err(format!(
            "skill {id:?} is declared but its SKILL.md is unavailable to the loader"
        ))
    } else {
        Err(format!("skill not found: {id}"))
    }
}

/// Check whether `id` is one normal path segment with no separators.
///
/// The model supplies `id`, so it must not escape the skills directories by
/// spelling `.`, `..`, an absolute path, or a nested one. This mirrors what
/// [`scan_skills`] can discover, so `read_skill` answers exactly the ids the
/// index advertised.
fn is_valid_skill_id(id: &str) -> bool {
    let mut components = Path::new(id).components();
    matches!(components.next(), Some(PathComponent::Normal(_)))
        && components.next().is_none()
        && !id.contains('\\')
}

#[derive(Default)]
struct SkillScan {
    skills: Vec<SkillMeta>,
    root_unavailable: bool,
    unavailable_entries: usize,
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink())
}

/// A linked entry is a visible declaration even if its target is missing. An unrelated
/// ordinary directory without a manifest is not. Use the same rule in both discovery
/// and read_skill, and never read a link target name.
fn unavailable_declaration(dir: &Path, manifest: &Path, error: &std::io::Error) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| {
        meta.is_symlink()
            || (meta.is_dir()
                && (error.kind() != std::io::ErrorKind::NotFound || is_link(manifest)))
    })
}

/// Scan one already-mounted root. Count failed declarations without logging their
/// targets, paths or raw errors. A normal missing optional root remains quiet.
fn scan_skills(fs_base: &str, path_prefix: &str, runtime: &MiddlewareContext) -> SkillScan {
    let mut scan = SkillScan::default();
    let Ok(entries) = std::fs::read_dir(fs_base) else {
        scan.root_unavailable = std::fs::symlink_metadata(fs_base).is_ok();
        return scan;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            scan.unavailable_entries += 1;
            continue;
        };
        let dir = entry.path();
        // The happy path has the same WASI metadata/read operations as before.
        // Only inspect the declaration itself after a failure. Never read a link target name.
        if !dir.is_dir() {
            scan.unavailable_entries += usize::from(is_link(&dir));
            continue;
        }
        let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let manifest = dir.join(SKILL_FILE);
        let content = match std::fs::read_to_string(&manifest) {
            Ok(content) => content,
            Err(error) => {
                if unavailable_declaration(&dir, &manifest, &error) {
                    scan.unavailable_entries += 1;
                }
                continue;
            }
        };
        if let Ok(Some(frontmatter)) = Frontmatter::read_from_md(&content) {
            if frontmatter.check_context(runtime) {
                let path = Some(format!("{path_prefix}/{id}/{SKILL_FILE}"));
                scan.skills.push(SkillMeta::new(id, path, frontmatter));
            } else {
                host::log("info", &format!("skills_loader: skipped {id}"));
            }
        } else {
            host::log(
                "warn",
                &format!("skills_loader: failed to parse frontmatter of skill {id:?}"),
            );
        }
    }
    scan
}

/// Render the skills index from a MiniJinja `template` and the `skills` list.
fn render_index(template: &str, skills: &[SkillMeta]) -> Result<String, minijinja::Error> {
    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    environment
        .template_from_str(template)?
        .render(context! { skills => skills })
}

bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context(cwd: &str, home: &str) -> MiddlewareContext {
        MiddlewareContext {
            active_model: None,
            active_model_metadata: None,
            compaction_count: 0,
            cwd: cwd.to_owned(),
            home: home.to_owned(),
            is_subagent: false,
            reasoning_effort: None,
            session_title: String::new(),
            ui_kind: "cli".to_owned(),
        }
    }

    #[test]
    fn parses_description_from_frontmatter() {
        let md = "---\nname: pdf-forms\ndescription: Fill PDF forms.\n---\nbody";
        assert_eq!(
            Frontmatter::read_from_md(md)
                .unwrap()
                .map(|fm| fm.description)
                .as_deref(),
            Some("Fill PDF forms.")
        );
    }

    #[test]
    fn strips_quotes_and_tolerates_bom() {
        let md = "\u{feff}---\nname: pdf-forms\ndescription: \"Quoted value\"\n---\n";
        assert_eq!(
            Frontmatter::read_from_md(md)
                .unwrap()
                .map(|fm| fm.description)
                .as_deref(),
            Some("Quoted value")
        );
    }

    #[test]
    fn no_frontmatter_or_missing_key_is_none() {
        assert!(Frontmatter::read_from_md("no frontmatter here")
            .unwrap()
            .is_none());
        assert!(Frontmatter::read_from_md("---\nname: x\n---\nbody").is_err());
        assert!(Frontmatter::read_from_md("---\ndescription: x\n---\nbody").is_err());
    }

    #[test]
    fn append_section_preserves_and_appends() {
        assert_eq!(
            append_section("base prompt", "skills"),
            "base prompt\n\nskills"
        );
        assert_eq!(append_section("   ", "skills"), "skills");
    }

    #[test]
    fn renders_index_for_the_read_skill_tool() {
        let skills = vec![
            SkillMeta {
                id: "alpha".to_owned(),
                description: "does alpha".to_owned(),
                path: Some(".sakana/skills/alpha/SKILL.md".to_owned()),
                description_localized: BTreeMap::new(),
                user_invocable: true,
            },
            SkillMeta {
                id: "beta".to_owned(),
                description: "does beta".to_owned(),
                path: Some("/home/u/.sakana/skills/beta/SKILL.md".to_owned()),
                description_localized: BTreeMap::new(),
                user_invocable: true,
            },
        ];
        let out = render_index(DEFAULT_TEMPLATE, &skills).unwrap();
        assert!(out.contains("read_skill tool"), "{out}");
        assert!(out.contains("- `alpha`: does alpha"), "{out}");
        assert!(out.contains("- `beta`: does beta"), "{out}");
    }

    #[test]
    fn discovers_the_shared_builtin_guides() {
        let skills = discover_skills("", "", &test_context("", ""));
        let ids: Vec<_> = skills.iter().map(|skill| skill.id.as_str()).collect();
        assert_eq!(
            ids,
            ["builtin:middleware_development", "builtin:sakanacode"]
        );
    }

    #[test]
    fn a_skill_can_restrict_its_supported_ui_kinds() {
        let skill = Frontmatter::read_from_md(
            "---\nname: terminal\ndescription: Terminal commands.\n_sakana_supported_ui_kinds: [cli]\n---\n",
        )
        .unwrap()
        .unwrap();
        let mut context = test_context("", "");
        assert!(skill.check_context(&context));
        context.ui_kind = "other".to_owned();
        assert!(!skill.check_context(&context));
    }

    #[test]
    fn read_skill_returns_an_embedded_body() {
        let (cwd, home) = scratch_roots("embedded_read");
        let tool = ReadSkillTool {
            cwd: cwd.to_str().unwrap(),
            home: home.to_str().unwrap(),
        };

        let action = serde_json::to_value(
            tool.try_short_circuit(&ToolBeforeExecutePayload {
                call_id: None,
                capabilities: Vec::new(),
                point: protocol::ToolBeforeExecutePayloadPoint::ToolBeforeExecute,
                // Padded, to pin the trimming shared with file-backed skills.
                tool_input: r#"{"id":" builtin:sakanacode "}"#.to_owned(),
                tool_name: "read_skill".to_owned(),
            })
            .unwrap(),
        )
        .unwrap();

        assert_eq!(action["exit_code"], 0);
        assert!(
            action["result"]
                .as_str()
                .unwrap()
                .contains("# Oh My Sakana"),
            "the embedded body is returned: {action}"
        );

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn embedded_skills_have_valid_frontmatter() {
        // `discover_skills` panics on a malformed builtin, so a broken edit must
        // fail here rather than trap inside the wasm at runtime.
        for (id, content) in EMBEDDED_SKILLS {
            let frontmatter = Frontmatter::read_from_md(content)
                .unwrap_or_else(|error| panic!("{id}: {error}"))
                .unwrap_or_else(|| panic!("{id}: no frontmatter"));
            assert_eq!(frontmatter.name, *id, "{id}");
        }
    }

    #[test]
    fn skills_are_slash_commands_unless_marked_not_user_invocable() {
        let (cwd, home) = scratch_roots("slash_commands");
        write_skill(
            &cwd,
            "deploy",
            "---\nname: deploy\ndescription: Deploy the app.\ndescription_localized:\n  ja: アプリをデプロイする。\n---\nbody",
        );
        write_skill(
            &cwd,
            "background",
            "---\nname: background\ndescription: Model only.\nuser-invocable: false\n---\nbody",
        );
        let cwd_str = cwd.to_str().unwrap();
        let home_str = home.to_str().unwrap();
        let context = serde_json::to_string(&test_context(cwd_str, home_str)).unwrap();

        let response: SlashCommandsResponse =
            serde_json::from_str(&slash_commands_inner(&context)).unwrap();

        // The builtin skills are marked `user-invocable: false` as well.
        assert_eq!(response.commands.len(), 1, "{response:?}");
        let deploy = &response.commands[0];
        assert_eq!(deploy.name, "deploy");
        assert_eq!(deploy.descriptions[""], "Deploy the app.");
        assert_eq!(deploy.descriptions["ja"], "アプリをデプロイする。");

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn builtin_skills_are_offered_without_the_prefix() {
        let skills = vec![SkillMeta {
            id: "builtin:demo".to_owned(),
            description: "A builtin demo.".to_owned(),
            path: None,
            description_localized: BTreeMap::new(),
            user_invocable: true,
        }];

        let commands = skill_commands(&skills);

        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "demo");
    }

    /// A `model.before_call` payload ending with `messages`, given as JSON.
    fn payload_ending_with(messages: serde_json::Value) -> ModelBeforeCallPayload {
        serde_json::from_value(json!({
            "point": "model_before_call",
            "messages": messages,
            "tools": [],
        }))
        .unwrap()
    }

    /// The `read_skill` arguments of a `model.short_circuit`, if `action` is one.
    fn short_circuited_read(action: Option<MiddlewareAction>) -> Option<serde_json::Value> {
        let action = serde_json::to_value(action?).unwrap();
        assert_eq!(action["type"], "model.short_circuit");
        let message = &action["message"];
        assert_eq!(message["role"], "assistant");
        assert!(message
            .get("content")
            .is_none_or(|content| content.is_null()));
        let call = &message["tool_calls"][0];
        assert_eq!(call["id"], "skill-inv-1");
        assert_eq!(call["function"]["name"], "read_skill");
        Some(serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap())
    }

    #[test]
    fn a_skill_command_is_answered_with_a_read_skill_call() {
        let (cwd, home) = scratch_roots("expand");
        write_skill(
            &cwd,
            "deploy",
            "---\nname: deploy\ndescription: Deploy.\n---\nbody",
        );
        let cwd_str = cwd.to_str().unwrap();
        let home_str = home.to_str().unwrap();
        let skills = discover_skills(cwd_str, home_str, &test_context(cwd_str, home_str));

        // With or without arguments: they stay in the user's message for the model.
        for command in ["/deploy", "/deploy to staging"] {
            let payload = payload_ending_with(json!([
                { "role": "system", "content": "base" },
                { "role": "user", "content": command, "is_cmd": true },
            ]));
            let read = short_circuited_read(expand_invoked_skill(&payload, &skills, "skill-inv-1"));
            assert_eq!(read, Some(json!({ "id": "deploy" })), "{command}");
        }

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn a_builtin_skill_command_reads_the_prefixed_id() {
        let skills = vec![SkillMeta {
            id: "builtin:demo".to_owned(),
            description: "A builtin demo.".to_owned(),
            path: None,
            description_localized: BTreeMap::new(),
            user_invocable: true,
        }];
        let payload = payload_ending_with(json!([
            { "role": "user", "content": "/demo", "is_cmd": true },
        ]));

        let read = short_circuited_read(expand_invoked_skill(&payload, &skills, "skill-inv-1"));
        assert_eq!(read, Some(json!({ "id": "builtin:demo" })));
    }

    #[test]
    fn only_a_fresh_command_for_an_invocable_skill_is_expanded() {
        let (cwd, home) = scratch_roots("no_expand");
        write_skill(
            &cwd,
            "deploy",
            "---\nname: deploy\ndescription: Deploy.\n---\nbody",
        );
        write_skill(
            &cwd,
            "background",
            "---\nname: background\ndescription: Model only.\nuser-invocable: false\n---\nbody",
        );
        let cwd_str = cwd.to_str().unwrap();
        let home_str = home.to_str().unwrap();
        let skills = discover_skills(cwd_str, home_str, &test_context(cwd_str, home_str));
        let expanded = |messages: serde_json::Value| {
            expand_invoked_skill(&payload_ending_with(messages), &skills, "skill-inv-1").is_some()
        };

        // Not sent as a command: an ordinary prompt that happens to start with `/`.
        assert!(!expanded(json!([{ "role": "user", "content": "/deploy" }])));
        // Unknown, or not for the user to invoke (builtin skills included).
        assert!(!expanded(
            json!([{ "role": "user", "content": "/nope", "is_cmd": true }])
        ));
        assert!(!expanded(
            json!([{ "role": "user", "content": "/background", "is_cmd": true }])
        ));
        assert!(!expanded(
            json!([{ "role": "user", "content": "/sakanacode", "is_cmd": true }])
        ));
        // Already read: the call after the tool result must not expand it again.
        assert!(!expanded(json!([
            { "role": "user", "content": "/deploy", "is_cmd": true },
            { "role": "assistant", "tool_calls": [{
                "id": "skill-inv-0", "type": "function",
                "function": { "name": "read_skill", "arguments": "{\"id\":\"deploy\"}" },
            }] },
            { "role": "tool", "content": "body", "tool_call_id": "skill-inv-0" },
        ])));
        assert!(!expanded(json!([])));

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn read_skill_tool_injects_and_short_circuits() {
        let (cwd, home) = scratch_roots("read_skill");
        write_skill(
            &home,
            "shared",
            "---\nname: shared\ndescription: home\n---\nhome body",
        );
        write_skill(
            &cwd,
            "shared",
            "---\nname: shared\ndescription: project\n---\nproject body",
        );

        let tool = ReadSkillTool {
            cwd: cwd.to_str().unwrap(),
            home: home.to_str().unwrap(),
        };
        let payload = ModelBeforeCallPayload {
            messages: Vec::new(),
            point: protocol::ModelBeforeCallPayloadPoint::ModelBeforeCall,
            tools: Vec::new(),
        };
        let runtime = test_context(tool.cwd, tool.home);
        let skills = discover_skills(tool.cwd, tool.home, &runtime);
        let actions = before_model_call(&payload, &tool, &skills, DEFAULT_TEMPLATE).unwrap();
        assert_eq!(actions.len(), 2, "system prompt and tool declaration");
        let injected = serde_json::to_value(&actions[1]).unwrap();
        assert_eq!(injected["type"], "model.tool.inject");
        assert_eq!(injected["name"], "read_skill");
        assert_eq!(injected["parameters"]["type"], "object");

        let call = ToolBeforeExecutePayload {
            call_id: Some("call_1".to_owned()),
            capabilities: Vec::new(),
            point: protocol::ToolBeforeExecutePayloadPoint::ToolBeforeExecute,
            tool_input: r#"{"id":"shared"}"#.to_owned(),
            tool_name: "read_skill".to_owned(),
        };
        let short_circuit = serde_json::to_value(tool.try_short_circuit(&call).unwrap()).unwrap();
        assert_eq!(short_circuit["type"], "tool.short_circuit");
        assert_eq!(short_circuit["exit_code"], 0);
        assert!(
            short_circuit["result"]
                .as_str()
                .unwrap()
                .contains("project body"),
            "the project skill wins: {short_circuit}"
        );

        // Other tools fall through to normal dispatch.
        assert!(tool
            .try_short_circuit(&ToolBeforeExecutePayload {
                tool_name: "bash".to_owned(),
                ..call
            })
            .is_none());

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn read_skill_tool_reports_errors_in_band() {
        let (cwd, home) = scratch_roots("read_skill_errors");
        write_skill(&cwd, "demo", "---\nname: demo\ndescription: d\n---\nbody");
        let tool = ReadSkillTool {
            cwd: cwd.to_str().unwrap(),
            home: home.to_str().unwrap(),
        };
        let call = |input: &str| ToolBeforeExecutePayload {
            call_id: None,
            capabilities: Vec::new(),
            point: protocol::ToolBeforeExecutePayloadPoint::ToolBeforeExecute,
            tool_input: input.to_owned(),
            tool_name: "read_skill".to_owned(),
        };

        for (input, expected) in [
            (r#"{"nope":1}"#, "invalid arguments"),
            (r#"{"id":"../secret"}"#, "invalid skill id"),
            (r#"{"id":"missing"}"#, "skill not found"),
        ] {
            let action =
                serde_json::to_value(tool.try_short_circuit(&call(input)).unwrap()).unwrap();
            let result = action["result"].as_str().unwrap();
            assert_eq!(action["exit_code"], 1);
            assert!(result.starts_with("error: "), "{result}");
            assert!(result.contains(expected), "{result}");
        }

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn empty_skill_list_means_neither_prompt_nor_tool() {
        let (cwd, home) = scratch_roots("empty");
        let tool = ReadSkillTool {
            cwd: cwd.to_str().unwrap(),
            home: home.to_str().unwrap(),
        };
        let payload = ModelBeforeCallPayload {
            messages: Vec::new(),
            point: protocol::ModelBeforeCallPayloadPoint::ModelBeforeCall,
            tools: Vec::new(),
        };
        // Embedded skills are always discoverable, so pass an empty list here
        // rather than relying on an empty skills directory.
        assert!(before_model_call(&payload, &tool, &[], DEFAULT_TEMPLATE)
            .unwrap()
            .is_empty());
    }

    /// A unique scratch directory with a project and a home skills tree.
    fn scratch_roots(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "skills_loader_test_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ));
        (root.join("project"), root.join("home"))
    }

    fn write_skill(base: &Path, id: &str, body: &str) {
        write_skill_in(base, SKILLS_DIRS[0], id, body);
    }

    fn write_skill_in(base: &Path, skills_dir: &str, id: &str, body: &str) {
        let dir = base.join(skills_dir).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SKILL_FILE), body).unwrap();
    }

    #[test]
    fn discovers_from_cwd_and_home_merged_by_id() {
        let (cwd, home) = scratch_roots("discover");
        // home has `shared` (overridden) and `useronly`; cwd has `shared` + `proj`.
        write_skill(
            &home,
            "shared",
            "---\nname: shared\ndescription: home version\n---\nbody",
        );
        write_skill(
            &home,
            "useronly",
            "---\nname: useronly\ndescription: user only\n---\nbody",
        );
        write_skill(
            &cwd,
            "shared",
            "---\nname: shared\ndescription: project version\n---\nbody",
        );
        write_skill(
            &cwd,
            "proj",
            "---\nname: proj\ndescription: project only\n---\nbody",
        );

        let cwd_str = cwd.to_str().unwrap();
        let home_str = home.to_str().unwrap();
        let runtime = test_context(cwd_str, home_str);
        let skills = discover_skills(cwd_str, home_str, &runtime);
        // Embedded skills are always present; this test is about the filesystem
        // tree, so compare only the file-backed ids.
        let ids: Vec<&str> = skills
            .iter()
            .map(|s| s.id.as_str())
            .filter(|id| !id.starts_with(PREFIX_FOR_EMBEDDED))
            .collect();
        assert_eq!(ids, vec!["proj", "shared", "useronly"], "sorted, merged");

        let shared = skills.iter().find(|s| s.id == "shared").unwrap();
        assert_eq!(
            shared.description.as_str(),
            "project version",
            "project overrides home"
        );
        // Project skill uses a relative path; user skill an absolute one.
        assert_eq!(
            shared.path.as_deref(),
            Some(".sakana/skills/shared/SKILL.md")
        );
        let useronly = skills.iter().find(|s| s.id == "useronly").unwrap();
        assert_eq!(
            useronly.path.as_deref(),
            Some(
                format!(
                    "{}/{}/useronly/SKILL.md",
                    home.to_str().unwrap(),
                    SKILLS_DIRS[0]
                )
                .as_str()
            )
        );

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }

    #[test]
    fn agents_skills_are_discovered_and_read_with_matching_precedence() {
        let (cwd, home) = scratch_roots("agents");
        write_skill_in(
            &home,
            ".agents/skills",
            "personal",
            "---\nname: personal\ndescription: personal agents\n---\npersonal body",
        );
        write_skill_in(
            &cwd,
            ".agents/skills",
            "team",
            "---\nname: team\ndescription: team agents\n---\nteam body",
        );
        write_skill_in(
            &home,
            ".agents/skills",
            "shared",
            "---\nname: shared\ndescription: home agents\n---\nhome agents body",
        );
        write_skill_in(
            &home,
            ".sakana/skills",
            "shared",
            "---\nname: shared\ndescription: home sakana\n---\nhome sakana body",
        );
        write_skill_in(
            &home,
            ".agents/skills",
            "home_shared",
            "---\nname: home_shared\ndescription: home agents\n---\nhome agents body",
        );
        write_skill_in(
            &home,
            ".sakana/skills",
            "home_shared",
            "---\nname: home_shared\ndescription: home sakana\n---\nhome sakana body",
        );
        write_skill_in(
            &cwd,
            ".sakana/skills",
            "shared",
            "---\nname: shared\ndescription: project sakana\n---\nproject sakana body",
        );
        write_skill_in(
            &cwd,
            ".agents/skills",
            "shared",
            "---\nname: shared\ndescription: project agents\n---\nproject agents body",
        );
        write_skill_in(
            &home,
            ".agents/skills",
            "cross_scope",
            "---\nname: cross_scope\ndescription: home agents\n---\nhome body",
        );
        write_skill_in(
            &cwd,
            ".sakana/skills",
            "cross_scope",
            "---\nname: cross_scope\ndescription: project sakana\n---\nproject body",
        );

        let cwd_str = cwd.to_str().unwrap();
        let home_str = home.to_str().unwrap();
        let skills = discover_skills(cwd_str, home_str, &test_context(cwd_str, home_str));
        for (id, description, path, body) in [
            (
                "personal",
                "personal agents",
                format!("{home_str}/.agents/skills/personal/SKILL.md"),
                "personal body",
            ),
            (
                "team",
                "team agents",
                ".agents/skills/team/SKILL.md".to_owned(),
                "team body",
            ),
            (
                "home_shared",
                "home agents",
                format!("{home_str}/.agents/skills/home_shared/SKILL.md"),
                "home agents body",
            ),
            (
                "shared",
                "project agents",
                ".agents/skills/shared/SKILL.md".to_owned(),
                "project agents body",
            ),
            (
                "cross_scope",
                "project sakana",
                ".sakana/skills/cross_scope/SKILL.md".to_owned(),
                "project body",
            ),
        ] {
            let matches: Vec<_> = skills.iter().filter(|skill| skill.id == id).collect();
            assert_eq!(matches.len(), 1, "{id} must appear once");
            assert_eq!(matches[0].description, description);
            assert_eq!(matches[0].path.as_deref(), Some(path.as_str()));
            assert!(read_skill_content(cwd_str, home_str, id)
                .unwrap()
                .contains(body));
        }

        let _ = std::fs::remove_dir_all(cwd.parent().unwrap());
    }
}
