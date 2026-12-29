//! A native user registers a finite, offline black-box check. The manifest is
//! data, not a shell command or a provider tool. Expected stdout stays in the
//! native host; only explicitly named input bytes and pinned ELF images enter
//! a fresh process namespace. No result attests to unregistered behaviours.

use std::collections::BTreeSet;
use std::fmt;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::time::Duration;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::{storage, ProjectCheckCancellation, ProjectCheckJob};
use crate::swarm::CheckStatus;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod capture;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux;

const MAX_SPEC: usize = 16 * 1024;
const MAX_CASE_BYTES: usize = 4096;
const MAX_RUNTIME_IMAGES: usize = 16;
const MAX_ARGV: usize = 24;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Program {
    path: String,
    sha256: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RuntimeImage {
    path: String,
    mount: String,
    sha256: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OracleCase {
    stdin: String,
    expected_stdout: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    program: Program,
    argv: Vec<String>,
    cwd: String,
    inputs: Vec<String>,
    runtime: Vec<RuntimeImage>,
    cases: Vec<OracleCase>,
    timeout_ms: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::swarm) struct ApprovedNativeCheck {
    spec: Manifest,
    canonical: String,
    digest: String,
}

// The full registration contains private host paths, arguments and expected
// data. Never add it to Debug output, a model prompt, logs or a repair note.
impl fmt::Debug for ApprovedNativeCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovedNativeCheck")
            .field("manifest_sha256", &self.digest)
            .field("cases", &self.case_count())
            .finish_non_exhaustive()
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) struct GuestFile {
    path: String,
    bytes: Vec<u8>,
    executable: bool,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) struct CaseOutput {
    stdout: Vec<u8>,
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn leaf(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && s.len() <= 120
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn library_source(path: &str) -> Option<&str> {
    let tail = path.strip_prefix("/usr/lib/")?;
    (!tail.is_empty()
        && tail.len() <= 200
        && tail.split('/').count() <= 5
        && tail.split('/').all(leaf)
        && tail.rsplit('/').next()?.contains(".so"))
    .then_some(tail)
}

// Optional user enrollment is one named binary in a checker-only directory,
// not an arbitrary checkout, home directory, general PATH search or script.
fn private_leaf(path: &str) -> Option<&str> {
    let p = std::path::Path::new(path);
    let name = p.file_name()?.to_str()?;
    if !leaf(name) {
        return None;
    }
    let expected = dirs::home_dir()?
        .join(".local/lib/oms/approved-checkers")
        .join(name);
    (expected.to_str()? == path).then_some(name)
}

fn program_mount(path: &str) -> Option<String> {
    match path {
        // Distribution tools here execute the checked-in file given by -f;
        // arbitrary inline shell/interpreter commands are not an interface.
        "/usr/bin/mawk" | "/usr/bin/jq" => Some(path.to_owned()),
        _ => private_leaf(path).map(|s| format!("/check/{s}")),
    }
}

// Only qualified guest loader roots can satisfy DT_NEEDED. A private
// executable at /check/libfoo.so.1 is never proof of a shared dependency.
fn library_mount_leaf(path: &str) -> Option<&str> {
    let (dir, name) = path.rsplit_once('/')?;
    if path == "/lib64/ld-linux-x86-64.so.2" {
        return Some(name);
    }
    (matches!(
        dir,
        "/lib" | "/usr/lib" | "/lib/x86_64-linux-gnu" | "/usr/lib/x86_64-linux-gnu"
    ) && leaf(name)
        && name.contains(".so"))
    .then_some(name)
}

fn permitted_image_mount(image: &RuntimeImage) -> bool {
    if let Some(name) = private_leaf(&image.path) {
        return image.mount == format!("/check/{name}");
    }
    if library_mount_leaf(&image.mount).is_none() {
        return false;
    }
    let Some(tail) = library_source(&image.path) else {
        return false;
    };
    if image.mount == image.path || image.mount == format!("/lib/{tail}") {
        return true;
    }
    // A real versioned library can be mounted under its *own* SONAME, in
    // the same architecture directory. Capture independently verifies the
    // actual pinned ELF DT_SONAME; no host symlink is followed or guessed.
    if let Some(guest) = image
        .mount
        .strip_prefix("/lib/")
        .or_else(|| image.mount.strip_prefix("/usr/lib/"))
    {
        let (source_dir, source_name) = tail.rsplit_once('/').unwrap_or(("", tail));
        let (guest_dir, guest_name) = guest.rsplit_once('/').unwrap_or(("", guest));
        if source_dir == guest_dir
            && leaf(guest_name)
            && guest_name.contains(".so.")
            && source_name
                .strip_prefix(guest_name)
                .and_then(|suffix| suffix.strip_prefix('.'))
                .is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix.split('.').all(|field| {
                            !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit())
                        })
                })
        {
            return true;
        }
    }
    // The x86-64 ELF interpreter has a stable ABI pathname. Accept only
    // this alias and the same actual loader basename, never a guest rewrite.
    image.mount == "/lib64/ld-linux-x86-64.so.2"
        && tail.rsplit('/').next() == Some("ld-linux-x86-64.so.2")
}

fn safe_argument(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 180
        && !matches!(s, "-c" | "-e" | "--eval" | "--command")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/+-=_.:".contains(&b))
}
fn case_text(s: &str) -> bool {
    s.len() <= MAX_CASE_BYTES
        && s.chars()
            .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
}

impl ApprovedNativeCheck {
    pub(in crate::swarm) fn new(path: &str, json: &str) -> Result<Self> {
        ensure!(
            json.len() <= MAX_SPEC,
            "native check manifest exceeds 16 KiB"
        );
        let spec = serde_json::from_str(json)
            .map_err(|_| anyhow::anyhow!("expected one strict native check JSON manifest"))?;
        Self::validated(path, spec)
    }

    pub(in crate::swarm) fn prefix<'a>(path: &str, rest: &'a str) -> Result<(Self, &'a str)> {
        let prefix = &rest[..rest.floor_char_boundary(rest.len().min(MAX_SPEC))];
        let mut stream = serde_json::Deserializer::from_str(prefix).into_iter::<Manifest>();
        let spec = stream
            .next()
            .transpose()
            .map_err(|_| anyhow::anyhow!("expected a bounded strict native check manifest"))?
            .context("missing native check manifest")?;
        let next = &rest[stream.byte_offset()..];
        ensure!(
            next.is_empty() || next.starts_with(char::is_whitespace),
            "native manifest must be followed by whitespace or end of command"
        );
        Ok((Self::validated(path, spec)?, next.trim_start()))
    }

    fn validated(path: &str, spec: Manifest) -> Result<Self> {
        ensure!(
            storage::safe_relative_name(path) && path.len() <= 112,
            "invalid primary native check path"
        );
        let program_guest = program_mount(&spec.program.path).context("unsupported native program: choose a supported system tool or a separately installed ELF checker")?;
        ensure!(
            valid_digest(&spec.program.sha256) && spec.cwd == "/work",
            "native check requires an exact SHA256 and fixed /work cwd"
        );
        ensure!(
            (100..=30_000).contains(&spec.timeout_ms),
            "native check timeout must be 100..30000 ms for the complete recipe"
        );
        ensure!(
            (1..=super::MAX_FILES).contains(&spec.inputs.len())
                && spec.inputs.iter().any(|p| p == path)
                && spec.inputs.iter().all(|p| storage::safe_relative_name(p)),
            "native check must explicitly select its finite input files"
        );
        let inputs: BTreeSet<_> = spec.inputs.iter().map(|s| s.to_ascii_lowercase()).collect();
        ensure!(
            inputs.len() == spec.inputs.len() && super::no_file_descendants(&inputs),
            "repeated or overlapping native inputs"
        );
        let primary_arg = format!("/work/{path}");
        ensure!(
            (1..=MAX_ARGV).contains(&spec.argv.len())
                && spec.argv.iter().all(|a| safe_argument(a))
                && spec.argv.contains(&primary_arg),
            "native check requires exact literal arguments including its primary /work file"
        );
        if matches!(spec.program.path.as_str(), "/usr/bin/mawk" | "/usr/bin/jq") {
            ensure!(
                spec.argv.len() == 2 && spec.argv[0] == "-f" && spec.argv[1] == primary_arg,
                "this system tool accepts only -f and the exact selected program file"
            );
        }
        ensure!(
            spec.runtime.len() <= MAX_RUNTIME_IMAGES,
            "too many registered native runtime images"
        );
        let mut mounts = BTreeSet::from([program_guest]);
        for image in &spec.runtime {
            ensure!(
                valid_digest(&image.sha256)
                    && permitted_image_mount(image)
                    && mounts.insert(image.mount.clone()),
                "invalid, unregistered or repeated native ELF runtime path or digest"
            );
        }
        ensure!(
            super::no_file_descendants(&mounts),
            "overlapping native runtime mount points"
        );
        ensure!((1..=8).contains(&spec.cases.len()) && spec.cases.iter().all(|c|
            case_text(&c.stdin) && case_text(&c.expected_stdout) && !c.expected_stdout.is_empty()),
            "native checks require 1..8 bounded independent stdout examples; zero cases or an empty oracle is not verification");
        let canonical = serde_json::to_string(&spec)?;
        ensure!(
            canonical.len() <= MAX_SPEC,
            "canonical native manifest too large"
        );
        Ok(Self {
            digest: super::digest(canonical.as_bytes()),
            canonical,
            spec,
        })
    }
    pub(in crate::swarm) fn manifest(&self) -> &str {
        &self.canonical
    }
    pub(in crate::swarm) fn digest(&self) -> &str {
        &self.digest
    }
    pub(in crate::swarm) fn inputs(&self) -> &[String] {
        &self.spec.inputs
    }
    pub(in crate::swarm) fn case_count(&self) -> usize {
        self.spec.cases.len()
    }

    pub(in crate::swarm) fn preflight(&self) -> Result<()> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            capture::check_metadata(&self.spec)?;
            linux::preflight()
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        anyhow::bail!("approved offline native checks require the qualified Linux x86-64 sandbox; no fallback")
    }

    /// After trusted project/manifest consent, before the first provider count
    /// or generation: snapshot+hash only the named installed ELF images. No
    /// project data is read, no registered program executed and no receipt
    /// created here. Revalidate and recapture on every later launch approval.
    pub(in crate::swarm) fn prepare_before_roles(&self, retired: &dyn Fn() -> bool) -> Result<()> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let expires = Instant::now() + Duration::from_secs(8);
            let stop = || retired() || Instant::now() >= expires;
            ensure!(!stop(), "native readiness retired");
            drop(capture::snapshot(&self.spec, &stop)?);
            ensure!(!stop(), "native ELF readiness expired");
            linux::preflight()?;
            ensure!(!stop(), "native sandbox readiness expired");
            Ok(())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = retired;
            anyhow::bail!("approved native checks require a qualified offline Linux sandbox")
        }
    }

    pub(in crate::swarm) fn run(
        &self,
        job: &ProjectCheckJob,
        stopping: &ProjectCheckCancellation<'_>,
        launch_until: Instant,
    ) -> Result<(CheckStatus, String)> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            ensure!(
                job.session.is_some(),
                "registered native check requires its current trusted native session"
            );
            let window = stopping
                .deadline
                .context("missing exact native check deadline")?
                .expires;
            let expires = window
                .min(launch_until)
                .min(Instant::now() + Duration::from_millis(self.spec.timeout_ms));
            let retired = || {
                stopping.is_cancelled()
                    || Instant::now() >= expires
                    || !job.owner.live().is_ok_and(|s| {
                        s.current
                            .as_ref()
                            .is_some_and(|v| v.matches_tree(job.revision, &job.digest))
                    })
            };
            ensure!(
                !retired(),
                "native check approval expired or was retired before capture"
            );
            let mut files = capture::snapshot(&self.spec, &retired)?;
            for path in &self.spec.inputs {
                ensure!(!retired(), "native check retired while freezing inputs");
                let file = job
                    .files
                    .get(path)
                    .context("unselected native check input; no path discovery")?;
                let bytes = file
                    .bytes
                    .as_deref()
                    .context("declared native input absent; cannot discover a substitute")?;
                ensure!(!file.executable && storage::safe_text(bytes), "native check currently admits bounded, non-executable existing text inputs only");
                files.push(GuestFile {
                    path: format!("/work/{path}"),
                    bytes: bytes.as_bytes().to_vec(),
                    executable: false,
                });
            }
            let program = program_mount(&self.spec.program.path)
                .context("approved native executable location changed")?;
            for (i, case) in self.spec.cases.iter().enumerate() {
                ensure!(
                    !retired(),
                    "native check retired before launching a registered case"
                );
                let out = linux::run_case(
                    &files,
                    &program,
                    &self.spec.argv,
                    case.stdin.as_bytes(),
                    expires,
                    &retired,
                )?;
                ensure!(
                    !retired(),
                    "native check retired before checking joined output"
                );
                if out.stdout != case.expected_stdout.as_bytes() {
                    return Ok((CheckStatus::Failed, format!("Native offline case {}/{}: stdout differs from the independent host expectation; process namespace joined.", i+1, self.case_count())));
                }
            }
            Ok((CheckStatus::Passed, format!("Native offline: {0}/{0} explicitly registered stdout cases matched after successful exit and whole-namespace join; only these inputs and behaviours were tested.", self.case_count())))
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (job, stopping, launch_until);
            anyhow::bail!(
                "approved native checker is unavailable on this platform; no fallback or receipt"
            )
        }
    }
}

#[cfg(test)]
mod tests;
