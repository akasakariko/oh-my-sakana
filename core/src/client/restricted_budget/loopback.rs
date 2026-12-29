//! HTTP/1 witness for the ledger, compiled only in unit tests. The only peer
//! is the listener owned by this fixture. No URL, credential, proxy, project
//! text, or provider enrollment can be supplied. This is not a TLS adapter.

use std::{
    net::{Ipv4Addr, TcpListener},
    time::Duration,
};
use wiremock::MockServer;

use super::*;

const INSTRUCTIONS: &str = "Fixture reviewer: return inert text only.";
const REVIEW_INSTRUCTIONS: &str = "Fixture reviewer: independently check the blue square.";
const TEXT: &str = "Synthetic task 199: describe a blue square.";
const CAP: u64 = 16;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recipient {
    OpenAi,
    London,
    Anthropic,
}

#[derive(Clone)]
pub(super) struct Peer {
    pub(super) recipient: Recipient,
    pub(super) server: Arc<MockServer>,
    #[cfg(target_os = "linux")]
    pub(super) pause: Option<Arc<FixtureDispatchPause>>,
}

impl Peer {
    // The mock server keeps the physical port bound for the entire peer
    // lifetime. No DNS, proxy, arbitrary port, remote client, or credential.
    async fn host(budget: u64, counts: u32, sends: u32, ttl: Duration) -> Arc<CountedHost> {
        let peer = Self::start(Recipient::OpenAi).await;
        let mut roles = BTreeMap::new();
        for (role, instructions) in [
            (SwarmRole::Worker, INSTRUCTIONS),
            (SwarmRole::Reviewer, REVIEW_INSTRUCTIONS),
        ] {
            let (count, generation) = CountedHost::prepare_bodies(instructions, TEXT, CAP).unwrap();
            roles.insert(
                role,
                ApprovedInvocation {
                    cap: CAP,
                    count,
                    generation,
                },
            );
        }
        Arc::new(
            CountedHost::new(
                Some(RoutingConsent {
                    enrollment: Enrollment {
                        authority: AUTHORITY,
                        model: CountedOpenAiModel::Gpt62Sol.into(),
                        revision: REVISION,
                    },
                    scope: InvocationScope::Exact {
                        expires: Instant::now() + ttl,
                        roles,
                    },
                }),
                budget,
                counts,
                sends,
                Carrier::Loopback(Box::new(peer)),
            )
            .unwrap(),
        )
    }

    fn get(host: &CountedHost) -> &Self {
        let Carrier::Loopback(peer) = &host.wire.carrier else {
            panic!("expected loopback fixture");
        };
        peer
    }

    pub(super) async fn start(recipient: Recipient) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        Self {
            recipient,
            server: Arc::new(MockServer::builder().listener(listener).start().await),
            #[cfg(target_os = "linux")]
            pause: None,
        }
    }
}

mod london_tests;
mod tests;

#[cfg(test)]
mod anthropic_tests;
