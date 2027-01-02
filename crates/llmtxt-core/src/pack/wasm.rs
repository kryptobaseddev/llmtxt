//! Flat LTXP packs for JavaScript. Only manifest metadata crosses as JSON.
use super::reader::{BlockBackend, ObjectTableBackend};
use super::{ManifestRow, PackBuilder, PackError, PackOptions, PackReader};
use js_sys::{Array, JsString, Reflect, Uint8Array};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use wasm_bindgen::prelude::*;

const MAX_VERSIONS: usize = 262_144;
// A build holds the bodies several times, and WASM memory ends at 4 GiB.
const MAX_BUILD_BYTES: usize = 512 << 20;
/// A listing of all versions has to fit, so that `list()` works on every pack we build.
const MAX_LISTING_BYTES: usize = 64 << 20;
const MAX_PACK_BYTES: usize = 128 << 20;
const MAX_QUERY_BYTES: usize = 64 << 10;
// The call blocks JavaScript, so bound the work a small hostile pack can cause.
const MAX_DECODE_BYTES: usize = 1 << 30;

// A &[u8] argument would copy the entire view into WASM before checking its size.
fn bytes(value: &JsValue, limit: usize) -> Result<Vec<u8>, JsError> {
    let view = value
        .dyn_ref::<Uint8Array>()
        .ok_or_else(|| JsError::new("expected Uint8Array"))?;
    if view.length() as usize > limit {
        return Err(JsError::new("pack byte limit exceeded"));
    }
    Ok(view.to_vec())
}

fn field(row: &JsValue, name: &str) -> Result<JsValue, JsError> {
    Reflect::get(row, &name.into()).map_err(|_| JsError::new("invalid pack version"))
}

fn text(value: &JsValue, limit: usize) -> Result<String, JsError> {
    let s = value
        .dyn_ref::<JsString>()
        .ok_or_else(|| JsError::new("expected string in pack version"))?;
    if s.length() as usize <= limit {
        let string = String::from(s);
        if string.len() <= limit {
            return Ok(string);
        }
    }
    Err(JsError::new("pack metadata field too long"))
}

fn key(row: &JsValue) -> Result<(String, String, String), JsError> {
    Ok((
        text(&field(row, "task")?, 1024)?,
        text(&field(row, "slug")?, 1024)?,
        text(&field(row, "versionUid")?, 512)?,
    ))
}

/// One version as `list()` shows it.
fn entry(row: &ManifestRow) -> serde_json::Value {
    json!({
        "task": row.task.as_str(),
        "slug": row.slug.as_str(),
        "versionUid": row.version_uid,
        "parentVersionUid": row.parent_version_uid,
        "mime": row.mime.as_str(),
        "byteSize": row.byte_size,
        "sha256": hex::encode(row.sha256),
        "cold": row.cold,
    })
}

/// Build one self-contained pack from version records and their raw byte views, with at most
/// `max_bytes` of bodies and names. What it returns can be opened and listed.
#[wasm_bindgen]
pub fn pack_build(versions: &JsValue, max_bytes: u32, archive: bool) -> Result<Vec<u8>, JsError> {
    let rows = versions
        .dyn_ref::<Array>()
        .ok_or_else(|| JsError::new("expected an array of pack versions"))?;
    let count = rows.length();
    if count as usize > MAX_VERSIONS {
        return Err(JsError::new("too many pack versions"));
    }
    let mut seen = HashSet::new();
    let mut remaining = MAX_BUILD_BYTES.min(max_bytes as usize);
    let mut listing = 2;
    let options = if archive {
        PackOptions::archive()
    } else {
        PackOptions::live()
    };
    let mut builder = PackBuilder::new(PackOptions {
        // Neither DEFLATE re-encoder is present in the npm builds.
        enable_unwrap: false,
        ..options
    });
    for i in 0..count {
        let row = rows.get(i);
        let id = key(&row)?;
        if !seen.insert(id.clone()) {
            return Err(JsError::new("duplicate pack version"));
        }
        let parent = field(&row, "parentVersionUid")?;
        let parent = (!parent.is_null_or_undefined())
            .then(|| text(&parent, 512))
            .transpose()?;
        let mime = text(&field(&row, "mime")?, 1024)?;
        let parent_len = parent.as_ref().map_or(0, String::len);
        let names = id.0.len() + id.1.len() + id.2.len() + parent_len + mime.len();
        remaining = remaining
            .checked_sub(names)
            .ok_or_else(|| JsError::new("pack byte limit exceeded"))?;
        let body = bytes(&field(&row, "bytes")?, remaining)?;
        remaining -= body.len();
        let size = body.len() as u64;
        let version = ManifestRow {
            task: id.0.into(),
            slug: id.1.into(),
            version_uid: id.2,
            parent_version_uid: parent,
            mime: mime.into(),
            sha256: builder.add_object(body),
            byte_size: size,
            cold: false,
        };
        listing += serde_json::to_vec(&entry(&version))?.len() + 1;
        if listing > MAX_LISTING_BYTES {
            return Err(JsError::new("pack listing exceeds metadata limit"));
        }
        builder.add_manifest_row(version);
    }
    let (pack, _) = builder.build_flat()?;
    if pack.len() > MAX_PACK_BYTES {
        return Err(JsError::new("the pack would exceed 128 MiB, build several"));
    }
    Ok(pack)
}

/// A paged pack reader. wasm-bindgen supplies free() for deterministic release.
#[wasm_bindgen]
pub struct PackArchive {
    reader: PackReader,
    /// Places of the versions in the manifest, sorted by their key.
    order: Vec<u32>,
}

fn key_of(row: &ManifestRow) -> (&str, &str, &str) {
    (row.task.as_str(), row.slug.as_str(), &row.version_uid)
}

#[wasm_bindgen]
impl PackArchive {
    /// Validate the pack directory before exposing any entries. Blocks stay lazy.
    #[wasm_bindgen(constructor)]
    pub fn new(data: &JsValue) -> Result<PackArchive, JsError> {
        let mut reader = PackReader::from_flat_owned(bytes(data, MAX_PACK_BYTES)?)?;
        reader.limits.max_decode_bytes = MAX_DECODE_BYTES;
        if let BlockBackend::Flat { metas, .. } = &reader.blocks {
            for block in metas {
                reader.codecs.get(&block.method)?;
                // A block that cannot fit would be decompressed again for every chunk.
                if block.raw_len as usize > reader.limits.max_cache_bytes {
                    return Err(JsError::new("pack block exceeds WASM cache limit"));
                }
            }
        }
        if let ObjectTableBackend::Paged(table) = &reader.objects {
            reader.stages.validate(&table.stage_dict)?;
            #[cfg(not(any(feature = "pack-zlib", feature = "pack-preflate")))]
            if table
                .stage_dict
                .iter()
                .any(|id| id == super::STAGE_DEFLATE_1)
            {
                return Err(JsError::new(
                    "deflate/1 requires pack-zlib or pack-preflate",
                ));
            }
        }
        if reader.list_manifest().len() > MAX_VERSIONS {
            return Err(JsError::new("too many pack versions"));
        }
        let rows = reader.list_manifest();
        let mut order: Vec<u32> = (0..rows.len() as u32).collect();
        order.sort_unstable_by_key(|&i| key_of(&rows[i as usize]));
        let same =
            |pair: &[u32]| key_of(&rows[pair[0] as usize]) == key_of(&rows[pair[1] as usize]);
        if order.windows(2).any(same) {
            return Err(JsError::new("duplicate pack version"));
        }
        for row in rows {
            if row.byte_size > reader.limits.max_object_len as u64
                || !reader.sha_to_obj.contains_key(&row.sha256)
            {
                return Err(JsError::new("invalid pack manifest object"));
            }
        }
        Ok(Self { reader, order })
    }

    /// List all aliases without decompressing any blocks.
    pub fn list(&self) -> Result<String, JsError> {
        self.entries(None)
    }

    /// Restore and verify the exact bytes of one logical version.
    pub fn read(&mut self, version: &JsValue) -> Result<Vec<u8>, JsError> {
        let (task, slug, uid) = key(version)?;
        let rows = self.reader.list_manifest();
        let wanted = (task.as_str(), slug.as_str(), uid.as_str());
        let place = self
            .order
            .binary_search_by_key(&wanted, |&i| key_of(&rows[i as usize]))
            .map_err(|_| JsError::new("pack version not found"))?;
        let row = &rows[self.order[place] as usize];
        let (sha, size) = (row.sha256, row.byte_size);
        let body = self.reader.get(&sha, None)?;
        if body.len() as u64 != size {
            return Err(JsError::new("pack version length mismatch"));
        }
        Ok(body)
    }

    /// Return all manifest aliases for exact indexed byte matches.
    pub fn search(&mut self, literal: &JsValue) -> Result<String, JsError> {
        let hits = self
            .reader
            .search(&bytes(literal, MAX_QUERY_BYTES)?, None)?;
        self.entries(Some(&hits))
    }

    /// Reconstruct and verify every object, including historical versions.
    pub fn verify(&mut self) -> Result<(), JsError> {
        let mut sizes = HashMap::new();
        for row in self.reader.list_manifest() {
            if sizes
                .insert(row.sha256, row.byte_size)
                .is_some_and(|n| n != row.byte_size)
            {
                return Err(JsError::new("pack version length mismatch"));
            }
        }
        self.reader.for_each_object(None, |sha, bytes| {
            if sizes.get(&sha).is_some_and(|&n| n != bytes.len() as u64) {
                return Err(PackError::CorruptData(
                    "pack version length mismatch".into(),
                ));
            }
            Ok(())
        })?;
        Ok(())
    }
}

impl PackArchive {
    fn entries(&self, hits: Option<&[[u8; 32]]>) -> Result<String, JsError> {
        let mut out = vec![b'['];
        for row in self.reader.list_manifest() {
            if hits.is_some_and(|ids| ids.binary_search(&row.sha256).is_err()) {
                continue;
            }
            if out.len() > 1 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, &entry(row))?;
            // Interned fields can expand many times over in JSON.
            if out.len() >= self.reader.limits.max_table_len {
                return Err(JsError::new("pack listing exceeds metadata limit"));
            }
        }
        out.push(b']');
        Ok(String::from_utf8(out)?)
    }
}
