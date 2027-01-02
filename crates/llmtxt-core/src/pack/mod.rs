//! LTXP v2 Pack Engine (`crates/llmtxt-core/src/pack/`).
//!
//! Pure bytes-in, bytes-out lossless pack, history, search, and verification engine:
//! - **Zero I/O in core**: never opens files, sockets, databases, or subprocesses.
//! - **Standalone by default**: Cleo Docs alone is the source of truth; no LLM and no git
//!   dependency. The generic [`Source`] hook is off by default (experimental opt-in).
//! - **Small & WASM-safe**: `zstd/1` is the default codec on native and `wasm32-unknown-unknown`;
//!   `xz/1`, stock `zlib`, and `preflate-rs` are optional Cargo features.
//! - **Pluggable by versioned ASCII id**:
//!   - Stages: `b64/1`, `zip/1`, `deflate/1`, `chunk/1`, `objref/1`, `ids/1`, `wrt/1`, `derive/1`.
//!   - Codecs: `zstd/1` (default), `raw/1`, `xz/1` (optional `pack-xz`).
//! - **Three layouts & pure `repack`**: with [`PackLayout::HeadsFirst`] the newest versions lie
//!   together in Tier 0 blocks, so reading one decodes a bounded number of blocks whatever its
//!   history, and older versions are grouped by document in Tier 1 blocks. With
//!   [`PackLayout::Families`] all versions of a document lie together, which is smaller.
//!   [`PackLayout::Sequence`] keeps the order of the input.
//! - **SQL-portable row model**: [`PackTables`] exposes `blocks`, `objects`, `manifest`,
//!   `identifiers`, `ref_graph`, `search_index`, `references`, and `meta` for SQLite or Postgres.
//! - **Read-only `CLEODOC1` importer**: imports Cleo task packs without ever writing that format.
//! - **Memory-safe & deterministic**: zero `unsafe`, bounded [`Limits`], typed [`ReadOutcome`].

pub mod atlas;
mod atlas_read;
pub mod builder;
pub mod chunk;
pub mod cleodoc_import;
pub mod codec;
pub mod error;
pub mod history;
pub mod ids;
pub mod index_web;
pub mod manifest;
pub mod reader;
mod reader_ext;
pub mod search;
pub mod stage;
pub mod tables;
pub mod unwrap;
#[cfg(feature = "wasm")]
pub mod wasm;
pub mod wrt;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_security;
#[cfg(test)]
mod tests_t868;
#[cfg(test)]
mod tests_t875;
#[cfg(test)]
mod tests_t926;

pub use atlas::{
    AddressReadResult, CorpusMapDocLine, CorpusMapResult, EntryMapResult, EntryPointLine,
    KindCount, LinkItem, LinksResult, ListFilter, ListLine, ListResult, LookupResult, MapLevel,
    OutlineEntry, OutlineResult, SearchHit, SearchOptions, SearchResult, StopReason, backlinks,
    corpus_map, entry, estimate_tokens, links, list, lookup, outline, read_address, search_atlas,
};
pub use builder::{PackBuilder, PackLayout, PackOptions, PackProfile, PackStats};
pub use chunk::{ChunkRef, DocKind};
pub use cleodoc_import::{
    CLEODOC_SKIPPABLE_MAGIC, CLEODOC_VERSION_1, CleoDocDirectory, CleoDocEntry, CleoDocImport,
    import_cleodoc1_into_builder, import_cleodoc1_to_flat, import_cleodoc1_to_tables,
    parse_cleodoc1,
};
#[cfg(feature = "pack-xz")]
pub use codec::XzCodec;
pub use codec::{
    BlockCodec, CODEC_RAW_1, CODEC_XZ_1, CODEC_ZSTD_1, CodecRegistry, RawCodec, ZstdCodec,
};
pub use error::{Limits, PackError, ReadOutcome, SharedStr, SourceError, sha256_bytes};
pub use history::{LooseObject, repack, repack_flat};
pub use ids::IdentifierRow;
pub use index_web::{
    BlockIndexRow, CompositionRow, DocumentIndexRow, INDEX_WEB_META_KEY, IdentOccurrenceRow,
    IndexBuildOptions, IndexProfile, IndexTableSizes, IndexWeb, SkippedObject, StampedRefRow,
    VersionChangeRow, VersionIndexRow, pack_digest,
};
pub use manifest::{ManifestAlias, ManifestRow, RefEdgeRow, SearchIndexRow};
pub use reader::{PackReader, VerifiedObject};
pub use search::{SearchIndexConfig, VocabFreeHybridIndex};
pub use stage::{
    STAGE_B64_1, STAGE_CHUNK_1, STAGE_DEFLATE_1, STAGE_DERIVE_1, STAGE_IDS_1, STAGE_OBJREF_1,
    STAGE_WRT_1, STAGE_ZIP_1, Source, StageRegistry,
};
pub use tables::{
    BlockRow, ChunkLoc, FLAT_FOOTER_LEN, FLAT_FOOTER_MAGIC, FLAT_HEADER_MAGIC, FORMAT_VERSION,
    FORMAT_VERSION_SHORT, ObjectRow, PackByteSource, PackTables, ReferenceRow,
};
