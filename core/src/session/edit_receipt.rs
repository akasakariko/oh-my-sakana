//! Display-only evidence of where this host appended diagnostics to an edit.
//! Never conveys authority to run a tool, nor a reason to offer a download.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EditReceipt {
    /// Pending ordinary shipped edit_file output. Cleared only after all
    /// success/filter checks; never accepted from or written to a transcript.
    #[serde(skip)]
    Ordinary,
    /// Filters, a host cap, or an interrupted call invalidate the original.
    Withheld,
    Pristine {
        end: usize,
        /// Correlate a local annotation with one exact call and final text. This
        /// digest is not a signature; provenance comes from native dispatch, not
        /// from recognizing text or trusting input from a model or extension.
        digest: [u8; 32],
    },
}

impl EditReceipt {
    pub(super) fn new(id: &str, args: &str, output: &str, end: usize) -> Self {
        Self::Pristine {
            end,
            digest: Self::digest(id, args, output, end),
        }
    }

    fn digest(id: &str, args: &str, output: &str, end: usize) -> [u8; 32] {
        let mut h = Sha256::new();
        for bytes in [id.as_bytes(), args.as_bytes(), output.as_bytes()] {
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        }
        h.update((end as u64).to_le_bytes());
        h.finalize().into()
    }

    pub(super) fn verified_end(&self, id: &str, args: &str, output: &str) -> usize {
        let Self::Pristine { end, digest } = self else {
            return 0;
        };
        if *end == 0 || *end >= output.len() || !output.is_char_boundary(*end) {
            return 0;
        }
        if &Self::digest(id, args, output, *end) == digest {
            *end
        } else {
            0
        }
    }
}
