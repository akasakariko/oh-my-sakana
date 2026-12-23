//! Byte identity, not a release signature, role certificate or a destination.
//! The production producer copies the sole bounded tar member out of the
//! already checksum-checked archive; never derive the expected hash from the
//! later staged path or from command-line input.

use super::{Result, Sha256, MAX_BINARY};
use anyhow::ensure;
use sha2::Digest;
use std::io::{self, Read, Write};

#[cfg_attr(test, derive(Clone))]
pub(super) struct MemberIdentity {
    length: u64,
    digest: [u8; 32],
}

impl MemberIdentity {
    pub(super) fn copy_member(
        input: &mut dyn Read,
        output: &mut dyn Write,
        length: u64,
    ) -> Result<(u64, Self)> {
        ensure!(
            (1..=MAX_BINARY).contains(&length),
            "invalid OMS member length"
        );
        let mut hash = Sha256::new();
        let mut remaining = length;
        let mut buf = [0u8; 16 * 1024];
        while remaining != 0 {
            let n = remaining.min(buf.len() as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            output.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            remaining -= n as u64;
        }
        ensure!(
            input.read(&mut buf[..1])? == 0,
            "unexpected OMS member tail"
        );
        Ok((
            length,
            Self {
                length,
                digest: hash.finalize().into(),
            },
        ))
    }

    pub(super) fn verify(&self, reader: &mut dyn Read) -> Result<()> {
        let (_, actual) = Self::copy_member(reader, &mut io::sink(), self.length)?;
        ensure!(
            actual.digest == self.digest,
            "staged OMS differs from extracted release member"
        );
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn parts(&self) -> (u64, [u8; 32]) {
        (self.length, self.digest)
    }

    #[cfg(test)]
    pub(super) fn fixture(length: u64, digest: [u8; 32]) -> Self {
        Self { length, digest }
    }
}
