//! Read-before-write enforcer middleware.
//!
//! A Sakana Code WASM middleware component (`sakanacode:middleware` world) that keeps the
//! model from replacing a file it has never looked at. It runs at two hooks:
//!
//! - A genuine, complete native read on the final immutable after hook can
//!   establish replacement credit for its path. Partial/unknown reads and
//!   legacy touches do not. Other explicitly configured readers are cooperative.
//! - Whole-file writes, patch adds and move destinations require credit for
//!   existing or uninspectable files. Visible missing files can be created;
//!   anchored edits and deletions retain their own ordinary behavior.
//!
//! This cooperative guard neither binds file identity nor tracks later changes;
//! it does not provide compare-and-swap or data-loss prevention.
//!
//! A deny is a teaching device, not a wall: the host turns the reason into the
//! tool result the model sees, so the next turn can read the file and retry.
//!
//! Security / capability notes:
//! - The module only `stat`s a write target; it never reads file contents.
//! - That requires the host to link WASI (`links.wasi = true` in the
//!   manifest) and to preopen its roots read-only: the project cwd,
//!   `~/.sakana` and `~/.agents`. Outside them the module does not trust what
//!   it sees — a missing file cannot be told from an existing one there — so
//!   it denies a path the session never touched, and a read in this session
//!   is what unblocks it.

#[allow(warnings)]
mod bindings;

use bindings::sakanacode::middleware::host;
use bindings::Guest;

use std::collections::BTreeMap;

use sakanacode_sdk::scoped_fs::resolve;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Middleware plugin API string every response must carry.
const PLUGIN_API: &str = "sakanacode.middleware.v0";

/// Hook where the host offers a pending tool call for a decision.
const POINT_TOOL_BEFORE_EXECUTE: &str = "tool.before_execute";
/// Hook where the host reports a finished tool call.
const POINT_TOOL_AFTER_EXECUTE: &str = "tool.after_execute";

/// Placeholder replaced with the target path in the configured messages.
const PATH_PLACEHOLDER: &str = "{path}";

/// Minimal projection of the event envelope. We only read the fields we need;
/// everything else is ignored so future envelope additions stay compatible.
#[derive(Deserialize, Default)]
struct Envelope {
    #[serde(default)]
    invocation_id: String,
    #[serde(default)]
    point: String,
    #[serde(default)]
    timestamp_ms: u64,
    #[serde(default)]
    payload: Payload,
    #[serde(default)]
    runtime: RuntimeContext,
}

/// The tool payload of either tool hook. Each hook omits the fields that do not
/// apply to it, so every field carries a default.
#[derive(Deserialize, Default)]
struct Payload {
    #[serde(default)]
    tool_name: String,
    /// Raw JSON arguments string, as the model emitted it.
    #[serde(default)]
    tool_input: String,
    /// The tool's output. Only the `tool.after_execute` payload carries it.
    #[serde(default)]
    tool_result: String,
    /// The capabilities the tool declared at registration — what a call MAY
    /// exercise. Only the `tool.before_execute` payload carries them, so they
    /// may never decide what gets *recorded* — only relax what gets gated.
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    success: bool,
    /// A host-projected observation on the immutable after payload only. Never
    /// inspect tool_input, result text or a tool's self-declared capabilities
    /// for this value. A future/absent value never grants full credit.
    #[serde(default)]
    native_file_read_observation: Option<String>,
}

#[derive(Deserialize, Default)]
struct RuntimeContext {
    #[serde(default)]
    cwd: String,
    /// The user's home directory; empty when the host knows none.
    #[serde(default)]
    home: String,
}

/// Manifest `[parameters]` for this module.
#[derive(Deserialize)]
#[serde(default)]
struct Parameters {
    /// Tools whose success means "the model has seen this file".
    read_tools: Vec<String>,
    /// Tools that replace a file's contents.
    write_tools: Vec<String>,
    /// Tools that change one file in place by exact string replacement
    /// (`edit_file`): the target is found via `path_keys`.
    edit_tools: Vec<String>,
    /// Tools that take a whole V4A patch (`*** Begin Patch` …) as `input`,
    /// touching several files in one call.
    patch_tools: Vec<String>,
    /// Argument names that carry a target path.
    path_keys: Vec<String>,
    /// Endings of a *failed* read's result that mean the file is not there, as
    /// opposed to unreadable. Only these count as a sighting. The defaults are
    /// OS error codes, which read the same on every host and in every locale:
    /// 2 is not-found everywhere, 3 is Windows' path-not-found.
    absent_result_markers: Vec<String>,
    /// Upper bound on tracked files; the oldest entries are dropped first.
    max_tracked_files: usize,
    /// Denial reason when the file is on disk and the session never touched it.
    unread_message: String,
    /// Denial reason when the module cannot inspect an untouched target.
    unverifiable_message: String,
}

impl Default for Parameters {
    fn default() -> Self {
        Self {
            read_tools: vec!["read_file".to_owned()],
            write_tools: vec!["write_file".to_owned()],
            edit_tools: vec!["edit_file".to_owned()],
            patch_tools: vec!["apply_patch".to_owned()],
            path_keys: vec![
                "path".to_owned(),
                "file_path".to_owned(),
                "filename".to_owned(),
            ],
            absent_result_markers: vec!["(os error 2)".to_owned(), "(os error 3)".to_owned()],
            max_tracked_files: 128,
            unread_message: format!("{PATH_PLACEHOLDER} exists but has not been read in full in this session. Read the complete file first, then write it with the content you intend to keep. The write was not performed."),
            unverifiable_message: format!("{PATH_PLACEHOLDER} lies outside the workspace, where existing content cannot be checked. Read the complete file first. The write was not performed."),
        }
    }
}

/// V1 timestamps represented any touch. They must never become full reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Credit {
    Full,
    Cooperative,
    Incomplete,
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
struct Sighting {
    at: u64,
    credit: Credit,
}

type Known = BTreeMap<String, Sighting>;

#[derive(Deserialize, Serialize)]
struct StateV2 {
    version: u8,
    entries: Known,
}

#[derive(Clone, Copy)]
enum Observation {
    Full,
    Incomplete,
    CustomRead,
    Touch,
}

fn permits_replacement(known: &Known, path: &str) -> bool {
    known
        .get(path)
        .is_some_and(|entry| matches!(entry.credit, Credit::Full | Credit::Cooperative))
}

struct Component;

impl Guest for Component {
    /// Handle one serialized `MiddlewareEventEnvelope`, returning a serialized
    /// `MiddlewareModuleResponse`.
    fn handle(event_json: String) -> String {
        handle_inner(&event_json)
    }

    /// Offer no slash commands, as a serialized `SlashCommandsResponse`.
    fn slash_commands(_context_json: String) -> String {
        r#"{"commands":[]}"#.to_owned()
    }
}

/// A valid, action-free response.
fn empty_response(invocation_id: &str) -> String {
    json!({
        "plugin_api": PLUGIN_API,
        "invocation_id": invocation_id,
        "actions": [],
    })
    .to_string()
}

/// A response that blocks the pending tool call and tells the model why.
fn deny_response(invocation_id: &str, reason: &str) -> String {
    json!({
        "plugin_api": PLUGIN_API,
        "invocation_id": invocation_id,
        "actions": [
            {
                "type": "tool.decision",
                "decision": "deny",
                "reason": reason,
            }
        ],
    })
    .to_string()
}

fn handle_inner(event_json: &str) -> String {
    let event: Envelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(_) => return empty_response(""),
    };

    let parameters = load_parameters();
    match event.point.as_str() {
        POINT_TOOL_BEFORE_EXECUTE => handle_before_execute(&event, &parameters),
        POINT_TOOL_AFTER_EXECUTE => handle_after_execute(&event, &parameters),
        _ => empty_response(&event.invocation_id),
    }
}

fn load_parameters() -> Parameters {
    serde_json::from_str::<Parameters>(&host::parameters()).unwrap_or_else(|error| {
        host::log(
            "warn",
            &format!("read_before_write: invalid parameters, using defaults: {error}"),
        );
        Parameters::default()
    })
}

/// Gate a pending overwrite: deny it when the target is on disk and this
/// session has neither read nor written it.
fn handle_before_execute(event: &Envelope, parameters: &Parameters) -> String {
    let targets = overwrite_targets(&event.payload, &event.runtime.cwd, parameters);
    if targets.is_empty() {
        // Not an overwrite, or no recognizable path: nothing to reason about.
        return empty_response(&event.invocation_id);
    }

    let known = load_known();
    for path in targets
        .iter()
        .filter(|path| !permits_replacement(&known, path))
    {
        let target = inspect(path, &event.runtime);
        if let Some(reason) = deny_reason(path, target, parameters) {
            host::log(
                "info",
                &format!(
                    "read_before_write: denying {} on {path}",
                    event.payload.tool_name
                ),
            );
            return deny_response(&event.invocation_id, &reason);
        }
    }
    empty_response(&event.invocation_id)
}

/// Every path the call would replace wholesale: a write tool's target, a
/// patch's added files and its move destinations. An in-place edit and a
/// deletion are not gated.
///
/// The declared capabilities reach the module at `tool.before_execute` only,
/// and can only drop the gate: a tool whose declared set carries no
/// `fs_write` can never write, whatever the lists say. An empty list declares
/// nothing and relaxes nothing.
fn overwrite_targets(payload: &Payload, cwd: &str, parameters: &Parameters) -> Vec<String> {
    let declared_no_write =
        !payload.capabilities.is_empty() && !payload.capabilities.iter().any(|c| c == "fs_write");
    if declared_no_write {
        return Vec::new();
    }
    if parameters.write_tools.contains(&payload.tool_name) {
        return named_paths(&payload.tool_input, cwd, &parameters.path_keys);
    }
    if parameters.patch_tools.contains(&payload.tool_name) {
        return patch_ops(&patch_input(&payload.tool_input))
            .into_iter()
            .filter_map(|op| match op {
                PatchOp::Add { path } => Some(path),
                PatchOp::Update { move_to, .. } => move_to,
                PatchOp::Delete { .. } => None,
            })
            .map(|path| resolve(cwd, &path))
            .collect();
    }
    Vec::new()
}

/// The patch text of a patch-shaped call.
fn patch_input(tool_input: &str) -> String {
    let arguments: Value = serde_json::from_str(tool_input).unwrap_or_default();
    arguments["input"].as_str().unwrap_or_default().to_owned()
}

/// One file operation named by a V4A patch header.
#[derive(Debug, PartialEq, Eq)]
enum PatchOp {
    Add {
        path: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
    },
}

/// Scan a V4A patch for its file operations, reading the envelope the way
/// the tool does: a header counts only where a hunk may start, and may be
/// indented there. An update hunk runs to the next line that opens with `*`,
/// so a header-looking line inside it — context, an added or a removed line —
/// names no file. Anything else that is not a header is skipped, so heredoc
/// wrapping or a stray line cannot hide a file from the gate.
fn patch_ops(patch: &str) -> Vec<PatchOp> {
    const ADD: &str = "*** Add File: ";
    const DELETE: &str = "*** Delete File: ";
    const UPDATE: &str = "*** Update File: ";
    const MOVE: &str = "*** Move to: ";
    const END_OF_FILE: &str = "*** End of File";

    let mut lines = patch.lines().peekable();
    let mut ops = Vec::new();
    while let Some(line) = lines.next() {
        let header = line.trim();
        if let Some(path) = header.strip_prefix(ADD) {
            ops.push(PatchOp::Add {
                path: path.to_owned(),
            });
        } else if let Some(path) = header.strip_prefix(DELETE) {
            ops.push(PatchOp::Delete {
                path: path.to_owned(),
            });
        } else if let Some(path) = header.strip_prefix(UPDATE) {
            let move_to = lines
                .next_if(|next| next.starts_with(MOVE))
                .map(|next| next[MOVE.len()..].to_owned());
            while lines
                .next_if(|body| !body.starts_with('*') || *body == END_OF_FILE)
                .is_some()
            {}
            ops.push(PatchOp::Update {
                path: path.to_owned(),
                move_to,
            });
        }
    }
    ops
}

/// Remember every path a finished call touched.
fn handle_after_execute(event: &Envelope, parameters: &Parameters) -> String {
    let name = &event.payload.tool_name;
    if ![
        &parameters.read_tools,
        &parameters.write_tools,
        &parameters.edit_tools,
        &parameters.patch_tools,
    ]
    .iter()
    .any(|tools| tools.contains(name))
    {
        return empty_response(&event.invocation_id);
    }
    let mut known = load_known();
    if record_observation(
        &mut known,
        &event.payload,
        &event.runtime.cwd,
        event.timestamp_ms,
        parameters,
    ) {
        save_known(known);
    }
    empty_response(&event.invocation_id)
}

fn record_observation(
    known: &mut Known,
    payload: &Payload,
    cwd: &str,
    at: u64,
    parameters: &Parameters,
) -> bool {
    let cap = parameters.max_tracked_files;
    if payload.tool_name == "read_file" && parameters.read_tools.contains(&payload.tool_name) {
        // Native read_file consumes only its path argument. Never give a
        // configured path alias (ignored by the native tool) its full credit.
        let Ok(arguments) = serde_json::from_str::<Value>(&payload.tool_input) else {
            return false;
        };
        let Some(raw) = arguments
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        else {
            return false;
        };
        let path = resolve(cwd, raw);
        let names = named_paths(&payload.tool_input, cwd, &parameters.path_keys);
        let single_matching_name = names.len() == 1 && names[0] == path;
        let obs = if single_matching_name
            && payload.success
            && payload.native_file_read_observation.as_deref() == Some("full")
        {
            Observation::Full
        } else {
            // Unknown values, same-name shadows, failed, transformed or
            // shortened reads all withhold replacement credit. A not-found
            // message does not attest a native file's absence.
            Observation::Incomplete
        };
        remember(known, path, at, cap, obs);
        return true;
    }
    let paths = touched_paths(payload, cwd, parameters);
    if paths.is_empty() {
        return false;
    }
    let obs = if parameters.read_tools.contains(&payload.tool_name)
        && ![
            &parameters.write_tools,
            &parameters.edit_tools,
            &parameters.patch_tools,
        ]
        .iter()
        .any(|tools| tools.contains(&payload.tool_name))
    {
        Observation::CustomRead
    } else {
        Observation::Touch
    };
    for path in paths {
        remember(known, path, at, cap, obs);
    }
    true
}

/// Candidate paths only, not authorization. Includes the file a read
/// showed or found missing, the file a write or an edit left behind, and
/// every file a patch named — a deleted or moved-away path included, since
/// the session knows what became of it.
///
/// Classification is name-based: the declared `capabilities` do not reach
/// `tool.after_execute`.
fn touched_paths(payload: &Payload, cwd: &str, parameters: &Parameters) -> Vec<String> {
    let tool = &payload.tool_name;
    if parameters.patch_tools.contains(tool) {
        if !payload.success {
            return Vec::new();
        }
        return patch_ops(&patch_input(&payload.tool_input))
            .into_iter()
            .flat_map(|op| match op {
                PatchOp::Add { path } | PatchOp::Delete { path } => vec![path],
                PatchOp::Update { path, move_to } => std::iter::once(path).chain(move_to).collect(),
            })
            .map(|path| resolve(cwd, &path))
            .collect();
    }
    let reads = parameters.read_tools.contains(tool);
    let touched = if payload.success {
        reads || parameters.edit_tools.contains(tool) || parameters.write_tools.contains(tool)
    } else {
        // A read that failed *because the file is not there* is a sighting:
        // the model now knows the path is empty. Any other failure —
        // unreadable bytes, a permission error, a directory — proves nothing.
        // The marker must end the message: a failure echoes the path and
        // other model-supplied text ahead of its cause.
        reads
            && parameters
                .absent_result_markers
                .iter()
                .any(|marker| payload.tool_result.trim_end().ends_with(marker.as_str()))
    };
    if !touched {
        return Vec::new();
    }
    // Two files named: which one the tool acted on is not the module's to
    // guess, so neither becomes known.
    let paths = named_paths(&payload.tool_input, cwd, &parameters.path_keys);
    if paths.len() == 1 {
        paths
    } else {
        Vec::new()
    }
}

/// The deny reason for replacing `path`, which this session never touched, or
/// `None` when nothing is there to lose.
fn deny_reason(path: &str, target: Target, parameters: &Parameters) -> Option<String> {
    let message = match target {
        Target::Missing => return None,
        Target::Present => &parameters.unread_message,
        Target::Unverifiable => &parameters.unverifiable_message,
    };
    Some(message.replace(PATH_PLACEHOLDER, path))
}

/// Mark `path` as known, then drop the oldest entries beyond the cap so the
/// state stays under the host's per-module byte limit.
fn remember(known: &mut Known, path: String, at: u64, max_tracked_files: usize, obs: Observation) {
    let previous = known.get(&path).map(|entry| entry.credit);
    let credit = match obs {
        Observation::Full => Credit::Full,
        Observation::Incomplete => Credit::Incomplete,
        Observation::CustomRead if previous == Some(Credit::Incomplete) => Credit::Incomplete,
        Observation::CustomRead => Credit::Cooperative,
        // An anchored edit, patch or successful write does not prove a full
        // native read. Do not open a new path or clear a pending restriction.
        Observation::Touch => match previous {
            Some(credit) => credit,
            None => return,
        },
    };
    known.insert(path, Sighting { at, credit });
    let max = max_tracked_files.clamp(1, 1024);
    if known.len() > max {
        let mut oldest: Vec<_> = known.iter().map(|(k, v)| (v.at, k.clone())).collect();
        oldest.sort_unstable();
        for (_, key) in oldest.into_iter().take(known.len() - max) {
            known.remove(&key);
        }
    }
}

/// Every distinct file the `path_keys` arguments name, made absolute.
/// Whitespace is kept: the tools do not trim, and `notes ` is not `notes`.
///
/// Each tool reads its own key (`write_file` takes `path`, `edit_file` takes
/// `file_path`) and ignores the others, so a call can carry two.
fn named_paths(tool_input: &str, cwd: &str, path_keys: &[String]) -> Vec<String> {
    let arguments: Value = serde_json::from_str(tool_input).unwrap_or_default();
    let mut paths = Vec::new();
    for raw in path_keys
        .iter()
        .filter_map(|key| arguments.get(key).and_then(Value::as_str))
        .filter(|raw| !raw.is_empty())
    {
        let path = resolve(cwd, raw);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// What the module could establish about a write target.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// The file is not there: the write would create it.
    Missing,
    /// A regular file is there.
    Present,
    /// The module cannot tell. The path lies outside the roots the host shows
    /// it, or is not a regular file.
    Unverifiable,
}

/// Establish what is at `path` from metadata alone.
fn inspect(path: &str, runtime: &RuntimeContext) -> Target {
    locate(path, &visible_roots(runtime), |path| {
        match std::fs::metadata(path) {
            // A link whose destination is gone is still an entry, and the
            // write's rename replaces the entry, not what it points at.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::fs::symlink_metadata(path).is_ok() =>
            {
                Ok(true)
            }
            found => found.map(|metadata| metadata.is_file()),
        }
    })
}

/// The directories the host shows this module: the session cwd, and the two
/// agent directories under the user's home.
fn visible_roots(runtime: &RuntimeContext) -> Vec<String> {
    let mut roots = vec![resolve(&runtime.cwd, ".")];
    if !runtime.home.is_empty() {
        roots.extend([".sakana", ".agents"].map(|dir| resolve(&runtime.home, dir)));
    }
    roots
}

/// [`inspect`] over `is_file`, which stats one path.
///
/// WASI reports a path the module may not see as `NotFound` too, so absence
/// only counts under one of `roots`, where a directory holding the path can
/// be seen. The walk goes up through directories that do not exist yet — a
/// new file in a new directory is still a creation — and never leaves the
/// root: what the sandbox shows above it is not evidence.
fn locate(path: &str, roots: &[String], is_file: impl Fn(&str) -> std::io::Result<bool>) -> Target {
    let not_found = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    match is_file(path) {
        Ok(true) => return Target::Present,
        Err(error) if not_found(&error) => {}
        _ => return Target::Unverifiable,
    }
    let inside = |dir: &str| {
        roots.iter().any(|root| {
            dir.strip_prefix(root.trim_end_matches('/'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    let mut below = path;
    while let Some(parent) = parent_of(below).filter(|parent| inside(parent)) {
        match is_file(parent) {
            Ok(_) => return Target::Missing,
            Err(error) if not_found(&error) => below = parent,
            Err(_) => break,
        }
    }
    Target::Unverifiable
}

/// The directory holding `path`, or `None` at a root. A root keeps its
/// slash: `/`, `C:/`.
fn parent_of(path: &str) -> Option<&str> {
    let cut = path.rfind('/')?;
    let drive_root = cut == 2 && path.as_bytes()[1] == b':';
    let parent = if cut == 0 || drive_root {
        &path[..=cut]
    } else {
        &path[..cut]
    };
    (parent.len() < path.len()).then_some(parent)
}

fn decode_known(raw: &str) -> Known {
    if let Ok(state) = serde_json::from_str::<StateV2>(raw) {
        return if state.version == 2 {
            state.entries
        } else {
            Known::new()
        };
    }
    serde_json::from_str::<BTreeMap<String, u64>>(raw)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, at)| {
            (
                path,
                Sighting {
                    at,
                    credit: Credit::Legacy,
                },
            )
        })
        .collect()
}

fn load_known() -> Known {
    decode_known(&host::get_state())
}

fn encode_known(known: Known) -> String {
    let mut state = StateV2 {
        version: 2,
        entries: known,
    };
    // The host refuses oversized state without replacing the previous value:
    // that must not resurrect a Full credit which this read just revoked.
    // Fall back to an empty state rather than repeatedly serializing large
    // tables; absence cannot authorize an existing file.
    match serde_json::to_string(&state) {
        Ok(text) if text.len() <= 60 * 1024 => text,
        _ => {
            state.entries.clear();
            serde_json::to_string(&state).expect("an empty state is serializable")
        }
    }
}

fn save_known(known: Known) {
    host::set_state(&encode_known(known));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters() -> Parameters {
        Parameters::default()
    }

    fn payload(tool_name: &str, tool_input: &str, success: bool) -> Payload {
        Payload {
            tool_name: tool_name.to_owned(),
            tool_input: tool_input.to_owned(),
            tool_result: String::new(),
            capabilities: Vec::new(),
            native_file_read_observation: None,
            success,
        }
    }

    fn patch_payload(patch: &str, success: bool) -> Payload {
        payload(
            "apply_patch",
            &serde_json::json!({ "input": patch }).to_string(),
            success,
        )
    }

    /// Match an absolute Windows read with a relative write to the same file.
    #[test]
    fn windows_reads_and_writes_share_a_key() {
        let parameters = parameters();
        let read = payload("read_file", r#"{"path":"C:\\work\\src\\note.txt"}"#, true);
        let write = payload(
            "write_file",
            r#"{"path":"./src/note.txt","content":"updated"}"#,
            true,
        );
        let reads = touched_paths(&read, r"C:\work", &parameters);
        let writes = overwrite_targets(&write, r"C:\work", &parameters);
        assert_eq!(reads, ["C:/work/src/note.txt"]);
        assert_eq!(reads, writes);
    }

    #[test]
    fn named_paths_reads_every_path_key() {
        let keys = parameters().path_keys;
        let named = |input: &str| named_paths(input, "/work", &keys);
        assert_eq!(named(r#"{"path":"a.txt","content":"x"}"#), ["/work/a.txt"]);
        assert_eq!(named(r#"{"file_path":"b.txt"}"#), ["/work/b.txt"]);
        // Two spellings of one file are one file.
        assert_eq!(
            named(r#"{"path":"a.txt","file_path":"/work/./a.txt"}"#),
            ["/work/a.txt"]
        );
        assert!(named(r#"{"command":"ls"}"#).is_empty());
        assert!(named(r#"{"path":""}"#).is_empty());
        assert!(named("not json").is_empty());
    }

    /// `edit_file` acts on `file_path` and ignores a stray `path`; the module
    /// cannot know that of every tool, so it trusts neither.
    #[test]
    fn a_call_naming_two_files_proves_neither_and_gates_both() {
        let p = parameters();
        let edit = r#"{"path":"secret.txt","file_path":"a.txt","old_string":"a","new_string":"b"}"#;
        assert!(touched_paths(&payload("edit_file", edit, true), "/work", &p).is_empty());
        let write = r#"{"path":"a.txt","file_path":"secret.txt","content":"x"}"#;
        assert_eq!(
            overwrite_targets(&payload("write_file", write, true), "/work", &p),
            ["/work/a.txt", "/work/secret.txt"]
        );
    }

    /// The tools write the path as given, so a name that differs only in
    /// whitespace is another file: reading one must not license the other.
    #[test]
    fn whitespace_in_a_path_is_part_of_the_name() {
        let p = parameters();
        let read = touched_paths(
            &payload("read_file", r#"{"path":"notes"}"#, true),
            "/work",
            &p,
        );
        let write = overwrite_targets(
            &payload("write_file", r#"{"path":"notes ","content":"x"}"#, true),
            "/work",
            &p,
        );
        assert_eq!(read, ["/work/notes"]);
        assert_eq!(write, ["/work/notes "]);
        // A patch header is trimmed as a line, so only inner whitespace
        // survives; a move destination is taken whole.
        assert_eq!(
            touched_paths(
                &patch_payload(
                    "*** Begin Patch\n*** Add File:  a.txt \n+x\n*** Update File: b.txt\n*** Move to: c.txt \n@@\n-x\n+y\n*** End Patch",
                    true
                ),
                "/work",
                &p
            ),
            ["/work/ a.txt", "/work/b.txt", "/work/c.txt "]
        );
    }

    #[test]
    fn patch_headers_are_scanned_not_parsed() {
        let ops = patch_ops(
            "*** Begin Patch\n*** Add File: new.txt\n+one\n+two\n*** Update File: a.py\n*** Move to: b.py\n@@ ctx\n-x\n+y\n*** Update File: c.py\n@@\n-q\n+r\n*** Delete File: gone.txt\n*** End Patch",
        );
        assert_eq!(
            ops,
            vec![
                PatchOp::Add {
                    path: "new.txt".into()
                },
                PatchOp::Update {
                    path: "a.py".into(),
                    move_to: Some("b.py".into())
                },
                PatchOp::Update {
                    path: "c.py".into(),
                    move_to: None
                },
                PatchOp::Delete {
                    path: "gone.txt".into()
                },
            ]
        );
        // Heredoc wrapping and a stray line hide nothing.
        assert_eq!(
            patch_ops("<<'EOF'\n*** Begin Patch\nnoise\n*** Delete File: x\n*** End Patch\nEOF"),
            vec![PatchOp::Delete { path: "x".into() }]
        );
    }

    /// A patch that edits a patch fixture carries header text as hunk lines.
    /// The tool reads those as content, so they name no file here either.
    #[test]
    fn header_text_inside_an_update_hunk_names_no_file() {
        let update = |path: &str| PatchOp::Update {
            path: path.into(),
            move_to: None,
        };
        assert_eq!(
            patch_ops(
                "*** Begin Patch\n*** Update File: fixture.patch\n *** Move to: moved.txt\n@@\n *** Update File: other.txt\n-*** Delete File: gone.txt\n+*** Add File: new.txt\n*** End of File\n@@\n *** Add File: late.txt\n-x\n*** Update File: real.txt\n@@\n-a\n+b\n*** End Patch"
            ),
            vec![update("fixture.patch"), update("real.txt")]
        );
        // Where a hunk may start, the tool accepts an indented header.
        assert_eq!(
            patch_ops(
                "*** Begin Patch\n*** Add File: a.txt\n+x\n  *** Delete File: b.txt\n*** End Patch"
            ),
            vec![
                PatchOp::Add {
                    path: "a.txt".into()
                },
                PatchOp::Delete {
                    path: "b.txt".into()
                },
            ]
        );
    }

    #[test]
    fn only_whole_file_replacements_are_gated() {
        let p = parameters();
        let targets = |payload: &Payload| overwrite_targets(payload, "/work", &p);
        let write = r#"{"path":"a.txt","content":"x"}"#;
        assert_eq!(
            targets(&payload("write_file", write, true)),
            ["/work/a.txt"]
        );
        // An in-place edit verifies its own anchors.
        let edit = r#"{"file_path":"/work/a.txt","old_string":"a","new_string":"b"}"#;
        assert!(targets(&payload("edit_file", edit, true)).is_empty());
        // A patch is gated on what it adds and where it moves a file to, not
        // on what it updates or deletes.
        assert_eq!(
            targets(&patch_payload(
                "*** Begin Patch\n*** Add File: n.txt\n+x\n*** Update File: a.py\n*** Move to: b.py\n@@\n-x\n+y\n*** Update File: c.py\n@@\n-q\n+r\n*** Delete File: d.txt\n*** End Patch",
                true
            )),
            ["/work/n.txt", "/work/b.py"]
        );
        assert!(targets(&payload("bash", r#"{"command":"ls"}"#, true)).is_empty());
        // A declared capability set without fs_write drops the gate; one
        // with it, or none at all, does not.
        let mut declared = payload("write_file", write, true);
        declared.capabilities = vec!["fs_read".to_owned()];
        assert!(targets(&declared).is_empty());
        declared.capabilities = vec!["fs_write".to_owned()];
        assert_eq!(targets(&declared), ["/work/a.txt"]);
    }

    #[test]
    fn an_untouched_file_is_denied_only_when_it_may_be_there() {
        let p = parameters();
        // Not there: the write creates it.
        assert_eq!(deny_reason("/work/new.txt", Target::Missing, &p), None);
        let reason = deny_reason("/work/a.txt", Target::Present, &p).unwrap();
        assert!(reason.contains("/work/a.txt"), "{reason}");
        assert!(reason.contains("has not been read"), "{reason}");
        // Outside the readable roots "cannot see it" must not read as
        // "nothing to protect".
        let reason = deny_reason("/etc/hosts", Target::Unverifiable, &p).unwrap();
        assert!(reason.contains("outside the workspace"), "{reason}");
    }

    #[test]
    fn reads_writes_and_edits_classify_candidate_paths() {
        let p = parameters();
        let touched = |payload: &Payload| touched_paths(payload, "/work", &p);
        let known = ["/work/a.txt"];
        // Any read counts, a page of the file included.
        assert_eq!(
            touched(&payload(
                "read_file",
                r#"{"path":"a.txt","offset":200}"#,
                true
            )),
            known
        );
        assert_eq!(
            touched(&payload(
                "write_file",
                r#"{"path":"a.txt","content":"x"}"#,
                true
            )),
            known
        );
        let edit = r#"{"file_path":"/work/a.txt","old_string":"a","new_string":"b"}"#;
        assert_eq!(touched(&payload("edit_file", edit, true)), known);
        // A write that failed left nothing behind.
        assert!(touched(&payload(
            "write_file",
            r#"{"path":"a.txt","content":"x"}"#,
            false
        ))
        .is_empty());
        assert!(touched(&payload("bash", r#"{"command":"cat a.txt"}"#, true)).is_empty());
    }

    #[test]
    fn only_a_read_that_failed_as_not_found_counts_as_a_sighting() {
        let p = parameters();
        let failed = |tool: &str, input: &str, result: &str| {
            let mut failed = payload(tool, input, false);
            failed.tool_result = result.to_owned();
            touched_paths(&failed, "/work", &p)
        };
        let read = r#"{"path":"a.txt"}"#;
        assert_eq!(
            failed(
                "read_file",
                read,
                "error: open /work/a.txt: No such file or directory (os error 2)"
            ),
            ["/work/a.txt"]
        );
        // The code, not the wording, says not-found: a Windows host words it
        // differently, and names a missing directory with its own code.
        for windows in [
            r"error: open C:\work\a.txt: The system cannot find the file specified. (os error 2)",
            r"error: open C:\work\a.txt: The system cannot find the path specified. (os error 3)",
        ] {
            assert_eq!(failed("read_file", read, windows), ["/work/a.txt"]);
        }
        // A file that exists but could not be opened or decoded proves
        // nothing, and must not license overwriting it.
        for unreadable in [
            "error: open /work/a.txt: Permission denied (os error 13)",
            "error: stream did not contain valid UTF-8",
        ] {
            assert!(failed("read_file", read, unreadable).is_empty());
        }
        // Nor does a not-found phrase that the failure only echoes: a path
        // segment here, the text an edit looked for below.
        assert!(failed(
            "read_file",
            r#"{"path":"No such file or directory (os error 2)/a.bin"}"#,
            "error: read /work/No such file or directory (os error 2)/a.bin: stream did not contain valid UTF-8"
        )
        .is_empty());
        let edit = r#"{"file_path":"a.txt","old_string":"No such file or directory (os error 2)","new_string":"b"}"#;
        assert!(failed(
            "edit_file",
            edit,
            "error: String to replace not found in file.\nString: No such file or directory (os error 2)"
        )
        .is_empty());
    }

    #[test]
    fn a_successful_patch_names_candidate_paths() {
        let p = parameters();
        let patch = "*** Begin Patch\n*** Add File: n.txt\n+x\n+y\n*** Update File: a.py\n*** Move to: b.py\n@@\n-x\n+y\n*** Update File: c.py\n@@\n-q\n+r\n*** Delete File: d.txt\n*** End Patch";
        assert_eq!(
            touched_paths(&patch_payload(patch, true), "/work", &p),
            [
                "/work/n.txt",
                "/work/a.py",
                "/work/b.py",
                "/work/c.py",
                "/work/d.txt"
            ]
        );
        // A patch that failed changed nothing and records nothing.
        assert!(touched_paths(&patch_payload(patch, false), "/work", &p).is_empty());
    }

    #[test]
    fn inspect_tells_a_file_from_a_gap_from_what_it_cannot_judge() {
        let dir = std::env::temp_dir().join(format!("rbw_inspect_{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let workspace = dir.join("workspace");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let file = workspace.join("small.txt");
        std::fs::write(&file, "hello").unwrap();
        let runtime = RuntimeContext {
            cwd: workspace.to_str().unwrap().to_owned(),
            home: String::new(),
        };
        // Targets reach `inspect` resolved, as they do from a tool call.
        let at = |path: std::path::PathBuf| {
            inspect(&resolve(&runtime.cwd, path.to_str().unwrap()), &runtime)
        };

        assert_eq!(at(file), Target::Present);
        assert_eq!(at(workspace.join("nope.txt")), Target::Missing);
        // A new file in directories that do not exist yet is still a creation.
        assert_eq!(at(workspace.join("new/nested/file.txt")), Target::Missing);
        // A directory is not something a write replaces.
        assert_eq!(at(workspace.clone()), Target::Unverifiable);
        // Out of the workspace a gap is not taken on trust, even here, where
        // the directory holding it is plainly visible.
        assert_eq!(at(elsewhere.join("nope.txt")), Target::Unverifiable);
        // A link to nothing is still there to be replaced.
        #[cfg(unix)]
        {
            let link = workspace.join("dangling");
            std::os::unix::fs::symlink(workspace.join("gone.txt"), &link).unwrap();
            assert_eq!(at(link), Target::Present);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The sandbox shows the module its roots and nothing else: every other
    /// path, its ancestors included, comes back `NotFound`.
    #[test]
    fn absence_counts_only_inside_a_root() {
        use std::io::{Error, ErrorKind};
        let roots = visible_roots(&RuntimeContext {
            cwd: "/work".to_owned(),
            home: "/home/me".to_owned(),
        });
        assert_eq!(roots, ["/work", "/home/me/.sakana", "/home/me/.agents"]);
        let sandbox = |path: &str| match path {
            "/work" | "/work/src" | "/home/me/.sakana" | "/home/me/.agents" => Ok(false),
            "/work/src/lib.rs" => Ok(true),
            "/work/link/escape.txt" => Err(Error::from(ErrorKind::PermissionDenied)),
            _ => Err(Error::from(ErrorKind::NotFound)),
        };
        let at = |path: &str| locate(path, &roots, sandbox);
        assert_eq!(at("/work/src/lib.rs"), Target::Present);
        assert_eq!(at("/work/src/new.rs"), Target::Missing);
        assert_eq!(at("/work/docs/guide/intro.md"), Target::Missing);
        assert_eq!(at("/home/me/.agents/skills/new/SKILL.md"), Target::Missing);
        assert_eq!(at("/home/me/.sakana/notes.md"), Target::Missing);
        // Outside them a file that exists looks the same as one that does
        // not, whatever its depth; a sibling that shares a prefix is outside.
        assert_eq!(at("/home/me/.zshrc"), Target::Unverifiable);
        assert_eq!(at("/tmp/new/dir/file.txt"), Target::Unverifiable);
        assert_eq!(at("/workshop/notes.txt"), Target::Unverifiable);
        assert_eq!(at("/home/me/.sakana-old/notes.md"), Target::Unverifiable);
        assert_eq!(at("/top.txt"), Target::Unverifiable);
        // Refused rather than absent: nothing can be said about it.
        assert_eq!(at("/work/link/escape.txt"), Target::Unverifiable);

        // A sandbox that shows directories above the roots opens nothing.
        let leaky = |path: &str| match path {
            "/" | "/home" | "/home/me" => Ok(false),
            other => sandbox(other),
        };
        let at = |path: &str| locate(path, &roots, leaky);
        assert_eq!(at("/home/me/.zshrc"), Target::Unverifiable);
        assert_eq!(at("/top.txt"), Target::Unverifiable);
        assert_eq!(at("/work/docs/guide/intro.md"), Target::Missing);

        // Without a home the cwd is the only root, and a cwd at the filesystem
        // root holds everything.
        let rootless = visible_roots(&RuntimeContext {
            cwd: "/".to_owned(),
            home: String::new(),
        });
        assert_eq!(rootless, ["/"]);
        let root = |path: &str| match path {
            "/" => Ok(false),
            _ => Err(Error::from(ErrorKind::NotFound)),
        };
        assert_eq!(
            locate("/new/dir/file.txt", &rootless, root),
            Target::Missing
        );
    }

    /// A Windows workspace can be a drive or a share itself, where the root
    /// is spelled with its slash.
    #[test]
    fn a_workspace_at_a_windows_root_holds_its_new_files() {
        use std::io::{Error, ErrorKind};
        let at_root = |cwd: &str| {
            visible_roots(&RuntimeContext {
                cwd: cwd.to_owned(),
                home: String::new(),
            })
        };
        let sandbox = |path: &str| match path {
            "C:/" | "//server/share" => Ok(false),
            _ => Err(Error::from(ErrorKind::NotFound)),
        };

        let drive = at_root(r"C:\");
        assert_eq!(drive, ["C:/"]);
        assert_eq!(locate("C:/new.txt", &drive, sandbox), Target::Missing);
        assert_eq!(
            locate("C:/new/dir/file.txt", &drive, sandbox),
            Target::Missing
        );
        assert_eq!(locate("D:/new.txt", &drive, sandbox), Target::Unverifiable);

        let share = at_root(r"\\server\share");
        assert_eq!(
            locate("//server/share/new.txt", &share, sandbox),
            Target::Missing
        );
        assert_eq!(
            locate("//server/other/new.txt", &share, sandbox),
            Target::Unverifiable
        );
    }

    #[test]
    fn parent_of_climbs_to_the_root_and_stops() {
        assert_eq!(parent_of("/work/src/lib.rs"), Some("/work/src"));
        assert_eq!(parent_of("/work"), Some("/"));
        assert_eq!(parent_of("/"), None);
        assert_eq!(parent_of("C:/work/a.txt"), Some("C:/work"));
        assert_eq!(parent_of("C:/new.txt"), Some("C:/"));
        assert_eq!(parent_of("C:/"), None);
        assert_eq!(parent_of("C:"), None);
    }

    #[test]
    fn remember_refreshes_an_entry_and_drops_the_oldest_beyond_the_cap() {
        let mut known = Known::new();
        remember(&mut known, "/a".to_owned(), 1, 2, Observation::Full);
        remember(&mut known, "/b".to_owned(), 2, 2, Observation::Full);
        remember(&mut known, "/a".to_owned(), 3, 2, Observation::Full);
        assert_eq!(known.len(), 2);
        assert_eq!(known["/a"].at, 3);

        remember(&mut known, "/c".to_owned(), 4, 2, Observation::Full);
        // "/b" was touched longest ago and is the one evicted.
        assert_eq!(known.keys().collect::<Vec<_>>(), ["/a", "/c"]);
    }

    #[test]
    fn full_read_then_partial_revokes_whole_replacement_but_not_anchored_edits_or_creation() {
        let p = parameters();
        let mut known = Known::new();
        let mut read = payload("read_file", r#"{"path":"a","limit":1}"#, true);
        let write = payload("write_file", r#"{"path":"a","content":"z"}"#, true);
        let edit = payload("edit_file", r#"{"file_path":"a"}"#, true);
        let targets = overwrite_targets(&write, "/work", &p);
        assert_eq!(targets, ["/work/a"]);
        for (value, permitted) in [
            (Some("full"), true),
            (Some("partial"), false),
            (None, false),
            (Some("future"), false),
            (Some("full"), true),
        ] {
            read.native_file_read_observation = value.map(str::to_owned);
            assert!(record_observation(&mut known, &read, "/work", 1, &p));
            assert_eq!(permits_replacement(&known, &targets[0]), permitted);
        }
        // Not-found text on an unsuccessful native read is not host proof.
        read.success = false;
        read.tool_result = "not found (os error 2)".into();
        record_observation(&mut known, &read, "/work", 2, &p);
        assert!(!permits_replacement(&known, &targets[0]));
        assert!(deny_reason(&targets[0], Target::Present, &p).is_some());
        assert!(deny_reason(&targets[0], Target::Missing, &p).is_none());
        assert!(overwrite_targets(&edit, "/work", &p).is_empty());
        record_observation(&mut known, &edit, "/work", 3, &p);
        assert!(!permits_replacement(&known, &targets[0]));
    }

    #[test]
    fn native_credit_is_not_a_tool_argument_or_a_path_alias() {
        let p = parameters();
        let mut known = Known::new();
        let read = payload(
            "read_file",
            r#"{"path":"a","native_file_read_observation":"full"}"#,
            true,
        );
        record_observation(&mut known, &read, "/work", 1, &p);
        assert!(!permits_replacement(&known, "/work/a"));
        let mut read = payload("read_file", r#"{"path":"a","file_path":"b"}"#, true);
        read.native_file_read_observation = Some("full".into());
        record_observation(&mut known, &read, "/work", 2, &p);
        assert!(!permits_replacement(&known, "/work/a"));
        assert!(!permits_replacement(&known, "/work/b"));
    }

    #[test]
    fn legacy_credit_is_not_promoted_and_custom_reads_cannot_clear_native_incomplete() {
        let mut p = parameters();
        p.read_tools.push("other_read".into());
        let mut known = decode_known(r#"{"/work/a":14}"#);
        assert!(!permits_replacement(&known, "/work/a"));
        let custom = payload("other_read", r#"{"path":"a"}"#, true);
        record_observation(&mut known, &custom, "/work", 15, &p);
        assert_eq!(known["/work/a"].credit, Credit::Cooperative);
        let native = payload("read_file", r#"{"path":"a"}"#, true);
        record_observation(&mut known, &native, "/work", 16, &p);
        record_observation(&mut known, &custom, "/work", 17, &p);
        let roundtrip = decode_known(&encode_known(known));
        assert_eq!(roundtrip["/work/a"].credit, Credit::Incomplete);
        assert!(!permits_replacement(&roundtrip, "/work/a"));
    }

    #[test]
    fn oversized_state_falls_back_to_no_credit() {
        let mut known = Known::new();
        remember(&mut known, "/work/a".into(), 1, 128, Observation::Full);
        remember(
            &mut known,
            "p".repeat(70 * 1024),
            2,
            128,
            Observation::Incomplete,
        );
        let encoded = encode_known(known);
        assert!(encoded.len() < 64 * 1024);
        assert!(!permits_replacement(&decode_known(&encoded), "/work/a"));
    }

    /// Which editing tools a deployment offers is its own choice — each dialect
    /// ships as a separate module, so a denial message that names one may be
    /// pointing the model at a tool that is not there. The messages therefore
    /// say what to do, never which tool to do it with; only the tool-list
    /// parameters carry names, and a name that never arrives simply never
    /// matches.
    #[test]
    fn denial_messages_name_no_editing_tool() {
        let manifest: toml::Value = toml::from_str(include_str!("../manifest.toml")).unwrap();
        let parameters = manifest["parameters"].as_table().unwrap();
        let names: Vec<&str> = ["read_tools", "write_tools", "edit_tools", "patch_tools"]
            .iter()
            .flat_map(|key| parameters[*key].as_array().unwrap())
            .map(|name| name.as_str().unwrap())
            .collect();
        assert!(names.contains(&"edit_file") && names.contains(&"apply_patch"));

        let defaults = Parameters::default();
        for (key, shipped) in parameters
            .iter()
            .filter(|(key, _)| key.ends_with("_message"))
        {
            let shipped = shipped.as_str().unwrap();
            for name in &names {
                assert!(
                    !shipped.contains(name),
                    "{key} names the `{name}` tool, which a deployment need not offer: {shipped}"
                );
            }
            // The manifest ships what the code falls back to; a message fixed in
            // one place and missed in the other would put them out of step.
            let coded = match key.as_str() {
                "unread_message" => &defaults.unread_message,
                "unverifiable_message" => &defaults.unverifiable_message,
                other => panic!("unchecked message `{other}`"),
            };
            assert_eq!(shipped, coded, "{key} drifted from its coded default");
        }
    }
}

bindings::export!(Component with_types_in bindings);
