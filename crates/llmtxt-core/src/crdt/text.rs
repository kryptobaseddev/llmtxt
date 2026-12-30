//! Positional edits to one section. All positions refer to the unchanged base.

use super::load_doc;
use loro::{ExportMode, LoroDoc};
use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffTag, capture_diff_slices};
use unicode_segmentation::UnicodeSegmentation;

/// A zero-based Unicode scalar offset and, for deletion, a scalar count.
/// Both endpoints must fall on extended grapheme boundaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum CrdtTextOp {
    Insert { index: usize, text: String },
    Delete { index: usize, length: usize },
}

/// Coordinates accepted by [`crdt_convert_text_index`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrdtIndexUnit {
    /// Unicode scalar values, as in LoroText::insert and LoroText::delete.
    Scalar,
    /// UTF-8 bytes, as in Rust string slices.
    Utf8,
    /// UTF-16 code units, as in browser selection offsets.
    Utf16,
}

impl CrdtIndexUnit {
    fn length(self, text: &str) -> usize {
        match self {
            Self::Scalar => text.chars().count(),
            Self::Utf8 => text.len(),
            Self::Utf16 => text.encode_utf16().count(),
        }
    }
}

/// Convert one text offset. Convert both endpoints before subtracting for a range.
///
/// # Errors
/// Rejects positions outside the text or inside an extended grapheme cluster.
pub fn crdt_convert_text_index(
    text: &str,
    index: usize,
    from: CrdtIndexUnit,
    to: CrdtIndexUnit,
) -> Result<usize, String> {
    let (mut source, mut target) = (0, 0);
    for cluster in text.graphemes(true) {
        if source >= index {
            break;
        }
        source += from.length(cluster);
        target += to.length(cluster);
    }
    if source != index {
        return Err("Index outside text or inside a grapheme cluster".into());
    }
    Ok(target)
}

/// The synchronous diff budget was exceeded. Submit editor operations directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrdtDiffTooLarge;

/// Return a shortest insert/delete script in whole graphemes. Offsets and lengths
/// count Unicode scalars in `before`. Equal runs keep their original CRDT history.
///
/// # Errors
/// Reject either input above 4096 UTF-8 bytes before segmenting or running Myers.
pub fn crdt_diff_text(before: &str, after: &str) -> Result<Vec<CrdtTextOp>, CrdtDiffTooLarge> {
    if before.len().max(after.len()) > 4096 {
        return Err(CrdtDiffTooLarge);
    }
    let old: Vec<_> = before.graphemes(true).collect();
    let new: Vec<_> = after.graphemes(true).collect();
    let mut ops = Vec::new();
    let mut index = 0;
    for change in capture_diff_slices(Algorithm::Myers, &old, &new) {
        let (tag, removed, added) = change.as_tag_tuple();
        let length = old[removed]
            .iter()
            .map(|s| s.chars().count())
            .sum::<usize>();
        if tag != DiffTag::Equal {
            if length > 0 {
                ops.push(CrdtTextOp::Delete { index, length });
            }
            if !added.is_empty() {
                ops.push(CrdtTextOp::Insert {
                    index,
                    text: new[added].concat(),
                });
            }
        }
        index += length;
    }
    Ok(ops)
}

/// Applying operations one by one gets slow for large batches: 10,000 spread over a
/// section take under a second, 100,000 about a minute.
const MAX_TEXT_OPS: usize = 10_000;

/// Export only the edits to the base snapshot's `content` text. At the same
/// offset, delete first and insert in input order. An empty base starts a section.
///
/// # Errors
/// Rejects invalid or incomplete history, invalid boundaries, overlapping deletes,
/// inserts strictly inside a deleted range, and more than 10,000 operations.
/// No partial update is returned.
pub fn crdt_make_text_update(state: &[u8], ops: &[CrdtTextOp]) -> Result<Vec<u8>, String> {
    let doc = load_doc(state).ok_or("Invalid or incomplete Loro base state")?;
    edit_document(&doc, ops)
}

/// Apply all operations to `doc` and export them, or change nothing.
pub(super) fn edit_document(doc: &LoroDoc, ops: &[CrdtTextOp]) -> Result<Vec<u8>, String> {
    use CrdtTextOp::{Delete, Insert};

    if ops.len() > MAX_TEXT_OPS {
        return Err("Too many text operations in one update (limit 10,000)".into());
    }
    let before = doc.oplog_vv();
    let text = doc.get_text("content");
    let mut boundaries = vec![0];
    let mut right = 0;
    for cluster in text.to_string().graphemes(true) {
        right += cluster.chars().count();
        boundaries.push(right);
    }

    // Stable sort, then apply right-to-left so no earlier base offset shifts.
    let mut edits: Vec<_> = ops.iter().collect();
    edits.sort_by_key(|op| match op {
        Insert { index, .. } => (*index, false),
        Delete { index, .. } => (*index, true),
    });
    let mut checked = Vec::with_capacity(edits.len());
    for op in edits.into_iter().rev() {
        let (index, length) = match *op {
            Insert { index, .. } => (index, 0),
            Delete { index, length } => (index, length),
        };
        let end = index.checked_add(length).ok_or("Text range overflow")?;
        if end > right {
            return Err("Overlapping or out-of-bounds text operation".into());
        }
        if boundaries.binary_search(&index).is_err() || boundaries.binary_search(&end).is_err() {
            return Err("Text operation splits a grapheme cluster".into());
        }
        // An operation that changes nothing does not limit the ones before it either.
        if !matches!(op, Insert { text, .. } if text.is_empty())
            && !matches!(op, Delete { .. } if length == 0)
        {
            checked.push((op, index, length));
            right = index;
        }
    }
    for (op, index, length) in checked {
        match op {
            Insert { text: value, .. } => text.insert(index, value),
            Delete { .. } => text.delete(index, length),
        }
        .map_err(|err| err.to_string())?;
    }

    doc.export(ExportMode::updates(&before))
        .map_err(|err| err.to_string())
}

#[cfg(feature = "wasm")]
mod wasm {
    use super::*;
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(js_name = crdt_make_text_update)]
    pub fn make_update(state: &[u8], operations: &str) -> Result<Vec<u8>, String> {
        let ops: Vec<CrdtTextOp> = serde_json::from_str(operations).map_err(|e| e.to_string())?;
        crdt_make_text_update(state, &ops)
    }

    #[wasm_bindgen(js_name = crdt_diff_text)]
    pub fn diff_text(before: &str, after: &str) -> Result<String, String> {
        match crdt_diff_text(before, after) {
            Ok(ops) => serde_json::to_string(&ops).map_err(|e| e.to_string()),
            Err(CrdtDiffTooLarge) => Ok(r#""too_large""#.into()),
        }
    }

    fn unit(name: &str) -> Result<CrdtIndexUnit, String> {
        match name {
            "scalar" => Ok(CrdtIndexUnit::Scalar),
            "utf8" => Ok(CrdtIndexUnit::Utf8),
            "utf16" => Ok(CrdtIndexUnit::Utf16),
            _ => Err("Unknown text index unit".into()),
        }
    }

    #[wasm_bindgen(js_name = crdt_convert_text_index)]
    pub fn convert_index(text: &str, index: f64, from: &str, to: &str) -> Result<usize, String> {
        if index.fract() != 0.0 || !(0.0..=u32::MAX as f64).contains(&index) {
            return Err("Invalid text index".into());
        }
        crdt_convert_text_index(text, index as usize, unit(from)?, unit(to)?)
    }
}

#[cfg(test)]
mod tests {
    use super::CrdtTextOp::{Delete, Insert};
    use super::*;
    use crate::crdt::{crdt_apply_update, crdt_get_text, crdt_merge_updates};

    fn insert(index: usize, text: &str) -> CrdtTextOp {
        Insert {
            index,
            text: text.into(),
        }
    }

    fn base(text: &str) -> Vec<u8> {
        let update = crdt_make_text_update(&[], &[insert(0, text)]).unwrap();
        crdt_apply_update(&[], &update).unwrap()
    }

    fn assert_convergence(state: &[u8], a: &[u8], b: &[u8], expected: &str) {
        for (first, second) in [(a, b), (b, a)] {
            let once = crdt_apply_update(state, first).unwrap();
            let twice = crdt_apply_update(&once, second).unwrap();
            assert_eq!(crdt_get_text(&twice).as_deref(), Some(expected));
            let merged = crdt_merge_updates(&[state, first, second]).unwrap();
            assert_eq!(crdt_get_text(&merged).as_deref(), Some(expected));
            assert_eq!(
                load_doc(&twice).unwrap().oplog_vv(),
                load_doc(&merged).unwrap().oplog_vv(),
            );
        }
    }

    #[test]
    fn empty_section_keeps_both_initial_inserts_in_peer_order() {
        let state = base("");
        let a = crdt_make_text_update(&[], &[insert(0, "left")]).unwrap();
        let b = crdt_make_text_update(&[], &[insert(0, "right")]).unwrap();
        let merged = crdt_merge_updates(&[&a, &b]).unwrap();
        let text = crdt_get_text(&merged).unwrap();
        assert!(matches!(text.as_str(), "leftright" | "rightleft"));
        assert_convergence(&state, &a, &b, &text);
    }

    #[test]
    fn operations_that_change_nothing_do_not_get_in_the_way() {
        let state = base("0123456789");
        let ops = [
            insert(6, ""),
            Delete {
                index: 7,
                length: 0,
            },
            Delete {
                index: 5,
                length: 3,
            },
        ];
        let update = crdt_make_text_update(&state, &ops).unwrap();
        let state = crdt_apply_update(&state, &update).unwrap();
        assert_eq!(crdt_get_text(&state).as_deref(), Some("0123489"));
        // Their positions are still checked.
        assert!(crdt_make_text_update(&state, &[insert(99, "")]).is_err());
    }

    #[test]
    fn one_update_takes_a_bounded_number_of_operations() {
        let mut ops = vec![insert(0, "a"); MAX_TEXT_OPS];
        let update = crdt_make_text_update(&[], &ops).unwrap();
        let state = crdt_apply_update(&[], &update).unwrap();
        assert_eq!(crdt_get_text(&state).unwrap().len(), MAX_TEXT_OPS);
        ops.push(insert(0, "a"));
        assert!(crdt_make_text_update(&[], &ops).is_err());
    }

    #[test]
    fn diff_budget_counts_bytes_before_segmentation() {
        let exact = "😀".repeat(1024);
        assert!(crdt_diff_text(&exact, &exact).unwrap().is_empty());
        let over = exact + "a";
        assert_eq!(crdt_diff_text(&over, ""), Err(CrdtDiffTooLarge));
        assert_eq!(crdt_diff_text("", &over), Err(CrdtDiffTooLarge));
    }

    #[test]
    fn minimal_diff_preserves_the_middle_for_a_concurrent_editor() {
        let state = base("a middle b");
        let ops = crdt_diff_text("a middle b", "XX middle Y").unwrap();
        assert_eq!(
            ops,
            vec![
                Delete {
                    index: 0,
                    length: 1
                },
                insert(0, "XX"),
                Delete {
                    index: 9,
                    length: 1
                },
                insert(9, "Y"),
            ]
        );
        let a = crdt_make_text_update(&state, &ops).unwrap();
        let b = crdt_make_text_update(&state, &[insert(5, "!")]).unwrap();
        assert_convergence(&state, &a, &b, "XX mid!dle Y");
    }

    #[test]
    fn positional_delta_requires_its_base_and_replay_is_idempotent() {
        let state = base("abcd");
        let update = crdt_make_text_update(&state, &[insert(2, "X")]).unwrap();
        assert!(crdt_apply_update(&[], &update).is_err());
        assert!(crdt_merge_updates(&[&update]).is_err());
        assert!(crdt_make_text_update(&update, &[insert(0, "lost")]).is_err());
        let once = crdt_apply_update(&state, &update).unwrap();
        let twice = crdt_apply_update(&once, &update).unwrap();
        assert_eq!(crdt_get_text(&twice).as_deref(), Some("abXcd"));
        assert_eq!(
            load_doc(&once).unwrap().oplog_vv(),
            load_doc(&twice).unwrap().oplog_vv()
        );
    }

    #[test]
    fn concurrent_deletes_and_interior_inserts_converge() {
        let state = base("abcdef");
        let a = crdt_make_text_update(
            &state,
            &[Delete {
                index: 1,
                length: 3,
            }],
        )
        .unwrap();
        let b = crdt_make_text_update(
            &state,
            &[Delete {
                index: 3,
                length: 2,
            }],
        )
        .unwrap();
        assert_convergence(&state, &a, &b, "af");
        let c = crdt_make_text_update(&state, &[insert(2, "X")]).unwrap();
        assert_convergence(&state, &a, &c, "aXef");
    }

    #[test]
    fn scalar_offsets_and_conversions_respect_grapheme_boundaries() {
        use CrdtIndexUnit::{Scalar, Utf8, Utf16};
        let s = "a😀e\u{301}z";
        let state = base(s);
        for (scalars, bytes, units) in [(0, 0, 0), (1, 1, 1), (2, 5, 3), (4, 8, 5), (5, 9, 6)] {
            assert_eq!(crdt_convert_text_index(s, scalars, Scalar, Utf8), Ok(bytes));
            assert_eq!(crdt_convert_text_index(s, bytes, Utf8, Utf16), Ok(units));
            assert_eq!(
                crdt_convert_text_index(s, units, Utf16, Scalar),
                Ok(scalars)
            );
        }
        for (unit, index) in [(Scalar, 3), (Utf8, 2), (Utf16, 2), (Utf16, 4), (Scalar, 6)] {
            assert!(crdt_convert_text_index(s, index, unit, Scalar).is_err());
        }
        assert!(crdt_make_text_update(&state, &[insert(3, "x")]).is_err());
        assert!(
            crdt_make_text_update(
                &state,
                &[Delete {
                    index: 2,
                    length: 1
                }]
            )
            .is_err()
        );
        let ops = crdt_diff_text(s, "a😀e\u{308}z").unwrap();
        assert_eq!(
            ops,
            vec![
                Delete {
                    index: 2,
                    length: 2
                },
                insert(2, "e\u{308}")
            ]
        );
        let a = crdt_make_text_update(&state, &ops).unwrap();
        let b = crdt_make_text_update(&state, &[insert(4, "!")]).unwrap();
        assert_convergence(&state, &a, &b, "a😀e\u{308}!z");
    }

    #[test]
    fn invalid_ranges_reject_the_entire_batch() {
        let state = base("abc");
        for invalid in [
            vec![insert(0, "valid"), insert(4, "outside")],
            vec![Delete {
                index: 1,
                length: usize::MAX,
            }],
            vec![
                Delete {
                    index: 0,
                    length: 2,
                },
                insert(1, "inside"),
            ],
            vec![
                Delete {
                    index: 0,
                    length: 2,
                },
                Delete {
                    index: 1,
                    length: 2,
                },
            ],
        ] {
            assert!(crdt_make_text_update(&state, &invalid).is_err());
        }
        let ops = [insert(3, "!"), insert(1, "X"), insert(1, "Y")];
        let update = crdt_make_text_update(&state, &ops).unwrap();
        let out = crdt_apply_update(&state, &update).unwrap();
        assert_eq!(crdt_get_text(&out).as_deref(), Some("aXYbc!"));
    }

    #[test]
    fn before_after_roundtrip_including_unchanged_and_empty_sections() {
        for (before, after) in [
            ("", "new"),
            ("old", ""),
            ("equal", "equal"),
            ("👩‍💻 road", "👩‍🚀 path"),
            ("aaaa", "aa"),
            ("abc", "cba"),
            ("one\r\ntwo", "one\ntwo"),
        ] {
            let state = base(before);
            let ops = crdt_diff_text(before, after).unwrap();
            if before == after {
                assert!(ops.is_empty());
            }
            let delta = crdt_make_text_update(&state, &ops).unwrap();
            let changed = crdt_apply_update(&state, &delta).unwrap();
            assert_eq!(crdt_get_text(&changed).as_deref(), Some(after));
        }
    }
}
