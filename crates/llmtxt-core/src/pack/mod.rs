//! LTXP v2: Pluggable, lossless, verified document pack engine (T853).
//!
//! Pure bytes-in, bytes-out core library — never opens a file, socket, database, or subprocess.
//!
//! # Architecture
//! - **Pluggable stages** (versioned ASCII ids):
//!   - `b64/1`, `zip/1`, `deflate/1`: recursive unwrap of canonical Base64 and ZIP DEFLATE members
//!     (stock zlib via `pack-zlib`, arbitrary DEFLATE via `pack-preflate`, or pass-through).
//!   - `chunk/1`: content-aware structural chunk deduplication, SimHash-TSP ordering, and free
//!     chunk borrowing from external [`Source`] objects.
//!   - `objref/1`: back-references for SHA-256 digests naming another object in the pack.
//!   - `ids/1`: sorted fixed-width binary dictionaries for 64-hex SHA-256, 40-hex SHA-1, and UUIDs,
//!     doubling as a zero-vocabulary exact identifier search index.
//!   - `wrt/1`: high-bit corpus-adapted Word-Replacement Transform.
//!   - `derive/1`: external [`Source`] references (e.g. read-only git blobs), verified by SHA-256.
//! - **Pluggable block codecs**:
//!   - `zstd/1` (required, WASM-compatible), `raw/1`, and optional `xz/1` (`pack-xz` feature).
//! - **Backends**:
//!   - Self-verifying flat file (`LTXPACK2` header + blocks + tables + index + 56-byte `LTXPEND2` footer).
//!   - SQL-portable row structs ([`PackTables`]) ready for SQLite or Postgres without linking any DB crate.

pub mod builder;
pub mod chunk;
pub mod codec;
pub mod error;
pub mod ids;
pub mod reader;
pub mod search;
pub mod stage;
pub mod tables;
pub mod unwrap;
pub mod wrt;

#[cfg(test)]
mod tests;

pub use builder::{PackBuilder, PackOptions, PackProfile, PackStats};
pub use chunk::{ChunkRef, DocKind};
#[cfg(feature = "pack-xz")]
pub use codec::XzCodec;
pub use codec::{
    BlockCodec, CODEC_RAW_1, CODEC_XZ_1, CODEC_ZSTD_1, CodecRegistry, RawCodec, ZstdCodec,
};
pub use error::{Limits, PackError, SourceError, sha256_bytes};
pub use ids::{IdentDict, IdentifierRow};
pub use reader::{PackReader, VerifiedObject};
pub use search::{SearchIndexConfig, VocabFreeHybridIndex};
pub use stage::{
    STAGE_B64_1, STAGE_CHUNK_1, STAGE_DEFLATE_1, STAGE_DERIVE_1, STAGE_IDS_1, STAGE_OBJREF_1,
    STAGE_WRT_1, STAGE_ZIP_1, Source, StageRegistry,
};
pub use tables::{
    BlockRow, ChunkLoc, FLAT_FOOTER_LEN, FLAT_FOOTER_MAGIC, FLAT_HEADER_MAGIC, FORMAT_VERSION,
    ObjectRow, PackTables, ReferenceRow,
};
pub use unwrap::{DeflateRecipe, StoredUnwrapTree, StoredZipNode, ZipMemberRecipe};
pub use wrt::WrtDict;
