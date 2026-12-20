//! Offline inspection of a proposed aggregate format. Nothing in this module
//! is called during a session. Neither subcommand accepts a path or endpoint.
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};

use clap::Subcommand;
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};

#[derive(Debug, Subcommand)]
pub(crate) enum TelemetryCommand {
    /// Print a fixed, synthetic example as JSON (never the current machine's data).
    Preview,
    /// Check one synthetic JSON object piped to stdin; never echo its contents.
    Validate {
        // Capture stray tokens so clap never prints a supplied document or
        // filename as an unexpected positional. These values are not input.
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
        unexpected: Vec<OsString>,
    },
}

const MAX_BYTES: usize = 4096;
const PIPE_STDIN: &str = "pipe one synthetic JSON object to stdin";
const INVALID: &str = "invalid synthetic telemetry v1 object; see docs/TELEMETRY_PREVIEW.md";

// No flatten/extension map, optional fields, strings supplied by a user,
// variable-length sequences, paths, IDs, provider/model names, or raw errors.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    schema_version: u8,
    synthetic: bool,
    oms_version: [u16; 3],
    #[serde(deserialize_with = "label")]
    platform: Platform,
    #[serde(deserialize_with = "label")]
    install_method: InstallMethod,
    goal_uses: u8,
    plan_uses: u8,
    code_mode_uses: u8,
    timeouts: u8,
    turns_by_tokens: [u8; 4],
    turns_by_latency_ms: [u8; 4],
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Platform {
    Linux,
    Macos,
    Windows,
    Other,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum InstallMethod {
    Release,
    Source,
    Unknown,
}

// JSON labels are strictly strings. Serde's normal externally tagged unit
// enum decoder also accepts objects like {"linux":null}, outside the format.
fn label<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<T, D::Error> {
    T::deserialize(serde::de::value::StringDeserializer::new(
        String::deserialize(d)?,
    ))
}

const EXAMPLE: Report = Report {
    schema_version: 1,
    synthetic: true,
    oms_version: [0, 0, 0],
    platform: Platform::Linux,
    install_method: InstallMethod::Release,
    goal_uses: 1,
    plan_uses: 2,
    code_mode_uses: 0,
    timeouts: 1,
    turns_by_tokens: [1, 2, 0, 1],
    turns_by_latency_ms: [2, 1, 1, 0],
};

fn valid(bytes: &[u8]) -> bool {
    // Serde structs can also deserialize from positional arrays; v1 is an
    // object. Deserialize from the original bytes, not a map that discards
    // duplicate fields. Never forward a parse error containing input text.
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return false;
    }
    let Ok(r) = serde_json::from_slice::<Report>(bytes) else {
        return false;
    };
    let total = |counts: [u8; 4]| counts.into_iter().map(u16::from).sum::<u16>();
    let turns = total(r.turns_by_tokens);
    r.schema_version == 1
        && r.synthetic
        && turns <= u16::from(u8::MAX)
        && turns == total(r.turns_by_latency_ms)
}

fn print_line(line: &str) -> Result<(), &'static str> {
    crate::ignore_broken_pipe(writeln!(io::stdout().lock(), "{line}"))
        .map_err(|_| "could not write telemetry command output")
}

pub(crate) fn run(cmd: TelemetryCommand) -> Result<(), &'static str> {
    match cmd {
        TelemetryCommand::Preview => {
            let json = serde_json::to_string_pretty(&EXAMPLE)
                .map_err(|_| "could not format the synthetic example")?;
            print_line(&json)
        }
        TelemetryCommand::Validate { unexpected } => {
            let stdin = io::stdin();
            if !unexpected.is_empty() || stdin.is_terminal() {
                return Err(PIPE_STDIN);
            }
            let mut bytes = Vec::new();
            stdin
                .lock()
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "could not read the synthetic JSON object")?;
            if bytes.len() > MAX_BYTES {
                return Err("synthetic JSON exceeds 4096 bytes");
            }
            if !valid(&bytes) {
                return Err(INVALID);
            }
            print_line(r#"{"valid":true,"schema_version":1}"#)
        }
    }
}
