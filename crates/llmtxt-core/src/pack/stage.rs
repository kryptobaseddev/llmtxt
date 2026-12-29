//! Host external [`Source`] trait and versioned stage identifiers for LTXP v2.
//!
//! The core crate never performs file, socket, database, or subprocess I/O.
//! External objects (such as read-only git blobs in project-conditional mode)
//! are resolved exclusively through [`Source`].

use crate::pack::error::{PackError, SourceError};
use std::collections::BTreeSet;

/// Canonical base64 run unwrap stage.
pub const STAGE_B64_1: &str = "b64/1";
/// ZIP archive member extraction stage.
pub const STAGE_ZIP_1: &str = "zip/1";
/// Exact DEFLATE stream recipe/reconstruction stage (stock zlib, preflate, or pass-through).
pub const STAGE_DEFLATE_1: &str = "deflate/1";
/// Content-aware structural chunk deduplication and external borrowing stage.
pub const STAGE_CHUNK_1: &str = "chunk/1";
/// Back-reference stage for SHA-256 digests naming another object in the pack.
pub const STAGE_OBJREF_1: &str = "objref/1";
/// Typed binary dictionary stage for 64-hex SHA-256, 40-hex SHA-1, and UUID tokens.
pub const STAGE_IDS_1: &str = "ids/1";
/// High-bit corpus-adapted Word-Replacement Transform stage.
pub const STAGE_WRT_1: &str = "wrt/1";
/// External-source reference stage (e.g. `kind = "git"`).
pub const STAGE_DERIVE_1: &str = "derive/1";

/// Host-provided external object resolver (e.g. read-only git blob fetcher).
///
/// The reader ALWAYS verifies the SHA-256 of returned bytes against the stored
/// object digest and returns [`PackError::ExternalDigestMismatch`] on mismatch.
pub trait Source: Send + Sync {
    /// Fetch the raw bytes of an external object identified by `(kind, locator)`.
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError>;

    /// Optional batched fetch for high-throughput hosts (e.g. single-pipe `git cat-file --batch`).
    /// Defaults to calling [`Source::fetch`] sequentially.
    fn fetch_batch(&self, requests: &[(&str, &[u8])]) -> Result<Vec<Vec<u8>>, SourceError> {
        let mut out = Vec::with_capacity(requests.len());
        for &(kind, locator) in requests {
            out.push(self.fetch(kind, locator)?);
        }
        Ok(out)
    }
}

/// Pluggable stage registry controlling which stage ids a reader accepts.
///
/// Any object declaring a stage id not present in the registry fails with
/// [`PackError::UnknownStage`] — readers never guess or silently skip unknown stages.
#[derive(Debug, Clone)]
pub struct StageRegistry {
    known: BTreeSet<String>,
}

impl Default for StageRegistry {
    fn default() -> Self {
        let mut reg = Self {
            known: BTreeSet::new(),
        };
        for id in [
            STAGE_B64_1,
            STAGE_ZIP_1,
            STAGE_DEFLATE_1,
            STAGE_CHUNK_1,
            STAGE_OBJREF_1,
            STAGE_IDS_1,
            STAGE_WRT_1,
            STAGE_DERIVE_1,
        ] {
            reg.known.insert(id.to_string());
        }
        reg
    }
}

impl StageRegistry {
    /// Register an additional known stage id.
    pub fn register(&mut self, id: impl Into<String>) {
        self.known.insert(id.into());
    }

    /// Validate that every stage id in `stages` is known to this reader.
    pub fn validate<S: AsRef<str>>(&self, stages: &[S]) -> Result<(), PackError> {
        for s in stages {
            let s_ref = s.as_ref();
            if !self.known.contains(s_ref) {
                return Err(PackError::UnknownStage(s_ref.to_string()));
            }
        }
        Ok(())
    }
}
