//! A user-operated verification command, not a tool for an advisor or a model.
//!
//! Only an actual child status in the restricted sandbox counts. No shell
//! output, model text, or middleware output can construct this receipt.
use anyhow::{ensure, Result};

/// Deliberately a direct executable and literal arguments, never shell syntax.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckCommand(String);

impl CheckCommand {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(
            !text.is_empty() && text.len() <= 512,
            "expected a command of at most 512 bytes"
        );
        let words: Vec<_> = text.split(' ').collect();
        ensure!(words.len() <= 32 && words.iter().all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"-+_./:=@,".contains(&b))), "use a direct executable and literal words separated by single spaces, without shell syntax");
        ensure!(
            !words[0].starts_with('-') && !words[0].contains('='),
            "expected an executable first"
        );
        Ok(Self(text.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(in crate::session) async fn run(
        &self,
        policy: &crate::policy::Policy,
        cwd: &std::path::Path,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<CheckedExit> {
        let code =
            crate::sandbox::verification::run(policy, cwd, self.0.split(' '), cancellation).await?;
        Ok(CheckedExit(code))
    }
}

/// Only issued by the live host after its registered command completed.
/// No command text, output, path or context travels in this receipt.
#[derive(Clone, Copy, Debug)]
pub struct CheckedExit(i32);

impl CheckedExit {
    pub fn code(self) -> i32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_literal_argv_only() {
        for good in [
            "cargo test --locked",
            "python3 -m unittest",
            "./check --golden=x",
            "go test ./...",
        ] {
            assert_eq!(CheckCommand::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "x  y",
            "x\ny",
            "cargo test;echo",
            "A=B cargo",
            "-c",
            "test | cat",
            "x $(echo)",
            "x 'a b'",
        ] {
            assert!(CheckCommand::parse(bad).is_err(), "{bad}");
        }
    }
}
