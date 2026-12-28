//! Persisted snapshot/generation format shared by platform-specific managed stores.
//! The receipt itself cannot attest bytes: each admission rechecks the official
//! archive/member observation and the local immutable worker.
use super::{
    selected_release::{OfficialMemberProof, OfficialSourceObservation},
    Channel,
};
use anyhow::{bail, ensure, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
pub(super) const WORKER_PREFIX: &str = "oms-worker-";
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    schema: u8,
    pub(super) generation: u64,
    pub(super) version: Version,
    channel: String,
    pub(super) member: String,
    pub(super) official: OfficialSourceObservation,
}
impl Receipt {
    /// Construct a candidate only from an authenticated official archive member.
    /// Validate the caller's requested route against the same snapshot.
    pub(super) fn from_proof(
        generation: u64,
        channel: Channel,
        proof: &OfficialMemberProof<'_>,
    ) -> Result<Self> {
        ensure!(
            channel == proof.channel(),
            "selected channel differs from verified release"
        );
        let (_, digest) = proof.member().parts();
        let member = digest.iter().map(|x| format!("{x:02x}")).collect();
        let candidate = Self {
            schema: 2,
            generation,
            version: proof.version().clone(),
            channel: channel.to_string(),
            member,
            official: proof.observation(),
        };
        candidate.check()?;
        Ok(candidate)
    }
    pub(super) fn channel(&self) -> Result<Channel> {
        match self.channel.as_str() {
            "stable" => Ok(Channel::Stable),
            "nightly" => Ok(Channel::Nightly),
            _ => bail!("invalid managed OMS channel"),
        }
    }
    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            self.schema == 2
                && self.generation != 0
                && self.member.len() == 64
                && self
                    .member
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid managed OMS generation"
        );
        self.channel()?;
        self.official.validate(&self.version, &self.channel)
    }
    pub(super) fn file(&self) -> String {
        format!(
            "{WORKER_PREFIX}{}{}",
            self.member,
            std::env::consts::EXE_SUFFIX
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BootstrapReceipt {
    pub(super) version: Version,
    pub(super) official: OfficialSourceObservation,
}
