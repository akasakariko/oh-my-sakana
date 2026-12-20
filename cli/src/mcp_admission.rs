//! MCP grants are bound to the launch's verified profile snapshot and to the
//! policy of each conversation. Changing the policy cannot grant a new proof.

use std::fmt;
use std::path::Path;

use anyhow::Result;
use sakanacode_core::mcp::ServerGrant;

use crate::cli::PermissionMode;

/// Immutable operator authorization. No profile path or raw digest is kept
/// for a later model/provider/permission switch to reopen or reinterpret.
#[derive(Default)]
pub(crate) struct McpAdmission(Option<ProfileSnapshot>);

struct ProfileSnapshot {
    grants: Vec<ServerGrant>,
    verified_digest: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PolicyDenial {
    FullAccessWithoutDigest,
    UnenforceableNetworkDenial,
}

impl fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FullAccessWithoutDigest => {
                "full-access MCP requires an explicit --mcp-profile-sha256 pin"
            }
            Self::UnenforceableNetworkDenial => {
                "cannot enforce --deny-network for MCP in full-access mode; select a confined mode"
            }
        })
    }
}

impl std::error::Error for PolicyDenial {}

impl McpAdmission {
    pub(crate) fn load(
        profile: &Path,
        user: Option<&Path>,
        cwd: &Path,
        expected_sha256: Option<&str>,
        mode: PermissionMode,
        allow_network: bool,
    ) -> Result<Self> {
        // An incompatible explicit launch fails before opening the profile.
        // A supplied digest is proof only after the loader verifies the bytes.
        check_policy(mode, allow_network, expected_sha256.is_some())?;
        let grants = crate::mcp::profile::load(profile, user, cwd, expected_sha256)?;
        Ok(Self(Some(ProfileSnapshot {
            grants,
            verified_digest: expected_sha256.is_some(),
        })))
    }

    pub(crate) fn grants_for(
        &self,
        mode: PermissionMode,
        allow_network: bool,
    ) -> std::result::Result<&[ServerGrant], PolicyDenial> {
        let Some(snapshot) = &self.0 else {
            return Ok(&[]);
        };
        check_policy(mode, allow_network, snapshot.verified_digest)?;
        Ok(&snapshot.grants)
    }

    #[cfg(test)]
    pub(crate) fn fixture(verified_digest: bool) -> Self {
        Self(Some(ProfileSnapshot {
            grants: vec![ServerGrant {
                scope: "workspace".into(),
                name: "fixture".into(),
                endpoint: None,
                tools: vec![],
                allow: vec![],
            }],
            verified_digest,
        }))
    }
}

fn check_policy(
    mode: PermissionMode,
    allow_network: bool,
    verified_digest: bool,
) -> std::result::Result<(), PolicyDenial> {
    if mode == PermissionMode::FullAccess {
        if !verified_digest {
            return Err(PolicyDenial::FullAccessWithoutDigest);
        }
        if !allow_network {
            return Err(PolicyDenial::UnenforceableNetworkDenial);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_and_rebind_share_the_full_access_admission() {
        let unread = Path::new("not-an-absolute-profile");
        for (digest, allow_network, denial) in [
            (None, true, PolicyDenial::FullAccessWithoutDigest),
            (
                Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                false,
                PolicyDenial::UnenforceableNetworkDenial,
            ),
        ] {
            let Err(start) = McpAdmission::load(
                unread,
                None,
                Path::new("."),
                digest,
                PermissionMode::FullAccess,
                allow_network,
            ) else {
                panic!("must reject before loading the relative path");
            };
            assert_eq!(start.downcast_ref::<PolicyDenial>(), Some(&denial));

            let profile = McpAdmission::fixture(digest.is_some());
            assert_eq!(
                profile
                    .grants_for(PermissionMode::FullAccess, allow_network)
                    .unwrap_err(),
                denial,
            );
        }
    }
}
