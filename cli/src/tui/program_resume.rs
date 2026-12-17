//! Program Resume reports (`OSC 7577`): the terminal learns the command that
//! reopens this session, to run it again after the terminal restarts.
//!
//! A terminal with the protocol puts a token in `OSC7577_TOKEN`, and every
//! report is signed with it, so text the session merely prints cannot forge
//! one. Whoever holds the token can make the terminal run any command, which
//! is why it leaves the environment at startup: the commands the agent runs
//! would inherit it.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::terminal::emit;

const TOKEN_VAR: &str = "OSC7577_TOKEN";

/// The longest sequence every terminal accepts.
const MAX_SEQUENCE: usize = 2048;
/// The most arguments every terminal accepts.
const MAX_ARGV: usize = 64;

/// The terminal's token; `None` inside when the terminal offers none.
static TOKEN: OnceLock<Option<String>> = OnceLock::new();

/// Move the terminal's token out of the environment. Call before any thread
/// starts: removing a variable races every thread that reads the environment.
pub fn take_token() {
    TOKEN.get_or_init(|| {
        let token = std::env::var(TOKEN_VAR).ok().filter(|t| !t.is_empty());
        std::env::remove_var(TOKEN_VAR);
        token
    });
}

/// A message each time the process continues after a stop (`SIGCONT`):
/// whatever had the terminal meanwhile may have replaced or withdrawn the
/// command on record. Closed at once where there is no such signal.
pub fn continued() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel(1);
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(mut continued) = signal(SignalKind::from_raw(libc::SIGCONT)) else {
            return;
        };
        while continued.recv().await.is_some() && tx.send(()).await.is_ok() {}
    });
    #[cfg(not(unix))]
    drop(tx);
    rx
}

/// Tell the terminal to run `argv` to resume. A command the protocol cannot
/// carry withdraws the one on record instead. Best-effort.
pub fn advertise(argv: &[String]) {
    send(argv_pair(argv).as_deref());
}

/// Withdraw the command on record.
pub fn withdraw() {
    send(None);
}

fn send(argv: Option<&str>) {
    let Some(Some(token)) = TOKEN.get() else {
        return;
    };
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    emit(&report(token, std::process::id(), time, argv));
}

/// `argv=…` with each argument in base64; `None` for a command the protocol
/// cannot carry.
fn argv_pair(argv: &[String]) -> Option<String> {
    let carried = !argv.is_empty()
        && argv.len() <= MAX_ARGV
        && !argv[0].is_empty()
        && argv.iter().all(|arg| !arg.chars().any(char::is_control));
    let encoded: Vec<String> = argv.iter().map(|arg| BASE64.encode(arg)).collect();
    carried.then(|| format!("argv={}", encoded.join(",")))
}

/// The signed sequence: `argv` advertises that command, `None` withdraws the
/// one on record. A command too long for the sequence is a withdrawal too.
fn report(token: &str, pid: u32, time: u64, argv: Option<&str>) -> String {
    let signed = |payload: &str| {
        let body = format!("pid={pid}:time={time}:{payload}");
        let mac = Sha256::digest(format!("{body}:{token}"));
        format!("\x1b]7577;{body}:mac={mac:x}\x1b\\")
    };
    argv.map(signed)
        .filter(|sequence| sequence.len() <= MAX_SEQUENCE)
        .unwrap_or_else(|| signed("clear=1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|arg| arg.to_string()).collect()
    }

    /// The protocol's own test vector.
    #[test]
    fn a_withdrawal_is_signed_as_the_protocol_specifies() {
        assert_eq!(
            report("dummy-token-replace-me", 74877, 1795543200, None),
            "\x1b]7577;pid=74877:time=1795543200:clear=1\
             :mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    /// Arguments travel in base64, and the mac covers everything before it
    /// plus the token, which never appears.
    #[test]
    fn a_command_is_carried_in_base64_and_signed() {
        let argv = argv_pair(&args(&["oms", "resume", "0199-ab", "-C", "/my repo"])).unwrap();
        assert_eq!(argv, "argv=b21z,cmVzdW1l,MDE5OS1hYg==,LUM=,L215IHJlcG8=");

        let sequence = report("secret-token", 7, 100, Some(&argv));
        let body = format!("pid=7:time=100:{argv}");
        let mac = Sha256::digest(format!("{body}:secret-token"));
        assert_eq!(sequence, format!("\x1b]7577;{body}:mac={mac:x}\x1b\\"));
        assert!(!sequence.contains("secret-token"));
    }

    /// What the protocol cannot carry is never sent as a command.
    #[test]
    fn an_uncarriable_command_is_withdrawn() {
        assert_eq!(argv_pair(&args(&[])), None);
        assert_eq!(argv_pair(&args(&["", "resume"])), None);
        assert_eq!(argv_pair(&args(&["oms", "-C", "/a\nb"])), None);
        assert_eq!(argv_pair(&vec!["oms".to_string(); MAX_ARGV + 1]), None);

        let long = argv_pair(&args(&["oms", "-C", &"d".repeat(MAX_SEQUENCE)])).unwrap();
        let sequence = report("t", 7, 100, Some(&long));
        assert!(sequence.starts_with("\x1b]7577;pid=7:time=100:clear=1:mac="));
    }
}
