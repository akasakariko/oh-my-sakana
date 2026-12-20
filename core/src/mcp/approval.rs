//! Binding-private, one-shot approvals. Never an authorization source for another
//! server, call, argument object, or a newly rebound conversation.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::error::ToolCancelled;

/// An exact, one-shot display of the entire argument object.
///
/// It is
/// ASCII JSON, so terminal controls, directionality marks and zero-width
/// text cannot disguise what is being approved. No truncated approvals.
#[derive(Clone, Debug)]
pub struct ApprovalView {
    pub id: u64,
    pub server: String,
    pub tool: String,
    pub arguments: String,
}

#[derive(Debug, Default)]
pub(super) struct Approvals {
    queue: Mutex<BTreeMap<u64, (ApprovalView, oneshot::Sender<bool>)>>,
}

static IDS: AtomicU64 = AtomicU64::new(1);

fn ascii_json(args: &Map<String, Value>) -> Option<String> {
    let s = serde_json::to_string(args).ok()?;
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_graphic() || ch == ' ' {
            out.push(ch);
        } else {
            for u in ch.encode_utf16(&mut [0; 2]) {
                write!(out, "\\u{u:04x}").ok()?;
            }
        }
        if out.len() > 2048 {
            return None;
        }
    }
    Some(out)
}

impl Approvals {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, (ApprovalView, oneshot::Sender<bool>)>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn first(&self) -> Option<ApprovalView> {
        self.lock()
            .first_key_value()
            .map(|(_, (view, _))| view.clone())
    }

    pub(super) fn decide(&self, id: u64, allow: bool) -> bool {
        let mut queue = self.lock();
        if queue
            .first_key_value()
            .is_none_or(|(front, _)| *front != id)
        {
            return false;
        }
        queue
            .remove(&id)
            .is_some_and(|(_, tx)| tx.send(allow).is_ok())
    }

    pub(super) async fn request(
        &self,
        server: &str,
        tool: &str,
        args: &Map<String, Value>,
        cancel: &CancellationToken,
        closed: &CancellationToken,
    ) -> Result<()> {
        let arguments = ascii_json(args)
            .context("MCP arguments exceed the interactive approval display limit")?;
        let (tx, rx) = oneshot::channel();
        let id = IDS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .context("MCP approval slots exhausted")?;
        {
            let mut queue = self.lock();
            if queue.len() >= 16 {
                bail!("too many pending MCP approvals");
            }
            queue.insert(
                id,
                (
                    ApprovalView {
                        id,
                        server: server.to_owned(),
                        tool: tool.to_owned(),
                        arguments,
                    },
                    tx,
                ),
            );
        }
        // Dropped futures (turn cancellation, rebind, shutdown) must remove
        // their pending request even when this function is not polled again.
        let _remove = Pending {
            approvals: self,
            id,
        };
        tokio::select! {
            biased;
            ()=cancel.cancelled()=> Err(ToolCancelled("MCP request cancelled").into()),
            ()=closed.cancelled()=> Err(ToolCancelled("MCP session closed").into()),
            res=tokio::time::timeout(Duration::from_secs(90),rx)=> match res {
                Ok(Ok(true))=>Ok(()),
                Ok(Ok(false))=> Err(anyhow::anyhow!("MCP request denied")),
                _=>Err(anyhow::anyhow!("MCP approval expired")),
            }
        }
    }
}

struct Pending<'a> {
    approvals: &'a Approvals,
    id: u64,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.approvals.lock().remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[tokio::test]
    async fn belongs_to_one_binding_and_one_call_only() {
        let a = Arc::new(Approvals::default());
        let other = Approvals::default();
        let copy = Arc::clone(&a);
        let f = tokio::spawn(async move {
            copy.request(
                "workspace/demo",
                "echo",
                &Map::new(),
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
        });
        tokio::task::yield_now().await;
        let id = a.first().unwrap().id;
        assert!(!other.decide(id, true));
        assert!(a.decide(id, true));
        f.await.unwrap().unwrap();
        assert!(!a.decide(id, true));
    }
    #[test]
    fn renders_full_json_or_refuses() {
        let args = Map::from_iter([("note".into(), Value::from("😊\u{202e}\n"))]);
        let printed = ascii_json(&args).unwrap();
        assert!(printed.is_ascii());
        assert_eq!(
            serde_json::from_str::<Map<String, Value>>(&printed).unwrap(),
            args
        );
        assert!(ascii_json(&Map::from_iter([(
            "text".into(),
            Value::from("x".repeat(2100))
        )]))
        .is_none());
    }
}
