//! Flat LTXP packs for JavaScript. Only manifest metadata crosses as JSON.
use super::reader::{BlockBackend, ObjectTableBackend};
use super::{PackBuilder, PackError, PackOptions, PackReader};
use js_sys::{Array, JsString, Reflect, Uint8Array};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use wasm_bindgen::prelude::*;

const MAX_VERSIONS: usize = 262_144;
// A build holds the bodies several times, and WASM memory ends at 4 GiB.
const MAX_BUILD_BYTES: usize = 512 << 20;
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

/// Build one self-contained pack from version records and their raw byte views, with at most
/// `max_bytes` of bodies.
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
        let body = bytes(&field(&row, "bytes")?, remaining)?;
        remaining -= body.len();
        builder.add_version(id.0, id.1, id.2, parent, mime, body);
    }
    Ok(builder.build_flat()?.0)
}

/// A paged pack reader. wasm-bindgen supplies free() for deterministic release.
#[wasm_bindgen]
pub struct PackArchive(PackReader);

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
        let mut seen = HashSet::new();
        for row in reader.list_manifest() {
            if !seen.insert((&row.task, &row.slug, &row.version_uid)) {
                return Err(JsError::new("duplicate pack version"));
            }
            if row.byte_size > reader.limits.max_object_len as u64
                || !reader.sha_to_obj.contains_key(&row.sha256)
            {
                return Err(JsError::new("invalid pack manifest object"));
            }
        }
        Ok(Self(reader))
    }

    /// List all aliases without decompressing any blocks.
    pub fn list(&self) -> Result<String, JsError> {
        self.entries(None)
    }

    /// Restore and verify the exact bytes of one logical version.
    pub fn read(&mut self, version: &JsValue) -> Result<Vec<u8>, JsError> {
        let (task, slug, uid) = key(version)?;
        let row = self
            .0
            .list_manifest()
            .iter()
            .find(|m| m.task == task && m.slug == slug && m.version_uid == uid)
            .ok_or_else(|| JsError::new("pack version not found"))?;
        let (sha, size) = (row.sha256, row.byte_size);
        let body = self.0.get(&sha, None)?;
        if body.len() as u64 != size {
            return Err(JsError::new("pack version length mismatch"));
        }
        Ok(body)
    }

    /// Return all manifest aliases for exact indexed byte matches.
    pub fn search(&mut self, literal: &JsValue) -> Result<String, JsError> {
        let hits = self.0.search(&bytes(literal, MAX_QUERY_BYTES)?, None)?;
        self.entries(Some(&hits))
    }

    /// Reconstruct and verify every object, including historical versions.
    pub fn verify(&mut self) -> Result<(), JsError> {
        let mut sizes = HashMap::new();
        for row in self.0.list_manifest() {
            if sizes
                .insert(row.sha256, row.byte_size)
                .is_some_and(|n| n != row.byte_size)
            {
                return Err(JsError::new("pack version length mismatch"));
            }
        }
        self.0.for_each_object(None, |sha, bytes| {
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
        for row in self.0.list_manifest() {
            if hits.is_some_and(|ids| ids.binary_search(&row.sha256).is_err()) {
                continue;
            }
            if out.len() > 1 {
                out.push(b',');
            }
            serde_json::to_writer(
                &mut out,
                &json!({
                    "task": row.task.as_str(),
                    "slug": row.slug.as_str(),
                    "versionUid": row.version_uid,
                    "parentVersionUid": row.parent_version_uid,
                    "mime": row.mime.as_str(),
                    "byteSize": row.byte_size,
                    "sha256": hex::encode(row.sha256),
                    "cold": row.cold,
                }),
            )?;
            // Interned fields can expand many times over in JSON.
            if out.len() >= self.0.limits.max_table_len {
                return Err(JsError::new("pack listing exceeds metadata limit"));
            }
        }
        out.push(b']');
        Ok(String::from_utf8(out)?)
    }
}
