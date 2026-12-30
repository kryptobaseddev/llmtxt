//! Detects two different edits that carry the same identity.
//!
//! Loro names every character by peer and counter, and skips the names it already has.
//! If a session's peer is reused from an older state, two edits get the same names and
//! the importer silently keeps parts of each.

use loro::{
    ContainerID, Frontiers, ID, IdSpan, JsonChange, JsonOpContent, JsonTextOp, LoroDoc, PeerID,
    VersionVector,
};

/// Check the operations in `frame` that `doc` already has under the same names.
/// Frames without any, which is the usual case, only cost reading their header.
///
/// # Errors
/// Names the peer when an operation differs, or when that cannot be ruled out.
pub(super) fn check_repeats(doc: &LoroDoc, frame: &[u8]) -> Result<(), String> {
    let meta = LoroDoc::decode_import_blob_meta(frame, true).map_err(|e| e.to_string())?;
    let (starts, ends) = (&meta.partial_start_vv, &meta.partial_end_vv);
    let counter = |vv: &VersionVector, peer: &PeerID| vv.get(peer).copied().unwrap_or(0);
    let known = doc.oplog_vv();
    let spans: Vec<IdSpan> = ends
        .iter()
        .map(|(peer, &end)| {
            let start = counter(starts, peer);
            IdSpan::new(*peer, start, end.min(counter(&known, peer)).max(start))
        })
        .filter(|span| span.counter.start < span.counter.end)
        .collect();
    let Some(first) = spans.first() else {
        return Ok(());
    };
    let conflict = |peer| {
        Err(format!(
            "Conflicting edits with the same identity: session {peer} was reused from an older state"
        ))
    };

    // Rebuild the frame on the history it needs from outside, so that its own version of
    // the operations is read instead of ours.
    let ours: Vec<Vec<JsonChange>> = spans
        .iter()
        .map(|span| doc.export_json_in_id_span(*span))
        .collect();
    let mut base = VersionVector::default();
    let outside =
        |id: &ID| id.counter < counter(starts, &id.peer) || id.counter >= counter(ends, &id.peer);
    let before = spans
        .iter()
        .filter(|span| span.counter.start > 0)
        .map(|span| ID::new(span.peer, span.counter.start - 1));
    let deps = ours
        .iter()
        .flatten()
        .flat_map(|change| change.deps.iter().copied());
    for id in deps.filter(outside).chain(before) {
        let needed = doc
            .frontiers_to_vv(&Frontiers::from_id(id))
            .ok_or("Cannot check repeated edits: their base is missing")?;
        base.merge(&needed);
    }
    let alone = if base.is_empty() {
        LoroDoc::new()
    } else {
        doc.fork_at(&doc.vv_to_frontiers(&base))
    };
    let loaded = alone.oplog_vv();
    if spans
        .iter()
        .any(|s| counter(&loaded, &s.peer) > s.counter.start)
    {
        return conflict(first.peer);
    }
    let status = alone.import(frame).map_err(|e| e.to_string())?;
    if status.pending.is_some() {
        return conflict(first.peer);
    }
    for (span, ours) in spans.iter().zip(&ours) {
        if !atoms(ours).eq(atoms(&alone.export_json_in_id_span(*span))) {
            return conflict(span.peer);
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Atom {
    Insert(u32, char),
    Delete(i32, ID),
    Other(String),
}

/// One entry per character, because Loro joins neighbouring operations when it can.
fn atoms(changes: &[JsonChange]) -> impl Iterator<Item = (i32, u32, &ContainerID, Atom)> {
    changes.iter().flat_map(|change| {
        change.ops.iter().flat_map(|op| {
            let part = |i: i32| match &op.content {
                JsonOpContent::Text(JsonTextOp::Delete { pos, len, start_id }) => {
                    // A negative length deletes backwards from the last character.
                    let (at, id) = if *len < 0 {
                        (pos - i, -len - 1 - i)
                    } else {
                        (*pos, i)
                    };
                    Atom::Delete(at, start_id.inc(id))
                }
                other => Atom::Other(serde_json::to_string(other).unwrap_or_default()),
            };
            let (chars, parts) = match &op.content {
                JsonOpContent::Text(JsonTextOp::Insert { pos, text }) => (Some((*pos, text)), 0),
                JsonOpContent::Text(JsonTextOp::Delete { len, .. }) => (None, len.abs()),
                _ => (None, 1),
            };
            let inserted = chars.into_iter().flat_map(|(pos, text)| {
                (0..)
                    .zip(text.chars())
                    .map(move |(i, c)| (i, Atom::Insert(pos + i as u32, c)))
            });
            inserted
                .chain((0..parts).map(move |i| (i, part(i))))
                .map(|(i, atom)| {
                    let counter = op.counter + i;
                    let lamport = change.lamport + (counter - change.id.counter) as u32;
                    (counter, lamport, &op.container, atom)
                })
        })
    })
}

#[cfg(test)]
mod tests {
    use crate::crdt::{
        CrdtTextOp::{self, Delete, Insert},
        crdt_apply_update, crdt_get_text, crdt_make_text_update, crdt_merge_updates,
    };

    fn insert(index: usize, text: &str) -> Vec<CrdtTextOp> {
        vec![Insert {
            index,
            text: text.into(),
        }]
    }

    fn edit(state: &[u8], ops: &[CrdtTextOp], session: u64) -> (Vec<u8>, Vec<u8>) {
        let update = crdt_make_text_update(state, ops, Some(session)).unwrap();
        (crdt_apply_update(state, &update).unwrap(), update)
    }

    #[test]
    fn different_edits_with_one_identity_are_reported_in_both_orders() {
        let (base, _) = edit(&[], &insert(0, "base "), 1);
        for (a, b) in [
            ("AAAA", "BBBB"),
            ("AAAA", "BBBBBB"),
            ("aa", "a"),
            ("ab", "ac"),
        ] {
            let (with_a, a) = edit(&base, &insert(5, a), 7);
            let (with_b, b) = edit(&base, &insert(5, b), 7);
            let same_start = with_a.len() != with_b.len();
            for (state, update) in [(&with_a, &b), (&with_b, &a)] {
                match crdt_apply_update(state, update) {
                    Err(error) => assert!(error.contains("session 7"), "{error}"),
                    // "a" is the start of "aa": the same names mean the same characters.
                    Ok(merged) => {
                        assert!(same_start);
                        assert_eq!(crdt_get_text(&merged).unwrap(), "base aa");
                    }
                }
            }
            for order in [[&a, &b], [&b, &a]] {
                let merged = crdt_merge_updates(&[&base, order[0], order[1]]);
                assert_eq!(merged.is_ok(), crdt_apply_update(&with_a, &b).is_ok());
            }
            // Whole states, not only updates.
            assert_eq!(
                crdt_merge_updates(&[&with_a, &with_b]).is_ok(),
                crdt_apply_update(&with_a, &b).is_ok()
            );
        }
        // The same visible result from different deletions is still a conflict.
        let (twins, _) = edit(&[], &insert(0, "xaax"), 1);
        let first = edit(
            &twins,
            &[Delete {
                index: 1,
                length: 1,
            }],
            7,
        )
        .0;
        let second = edit(
            &twins,
            &[Delete {
                index: 2,
                length: 1,
            }],
            7,
        )
        .1;
        assert!(crdt_apply_update(&first, &second).is_err());
    }

    #[test]
    fn repeated_deliveries_are_accepted_in_any_mix() {
        let mut seed = 1u64;
        let mut random = move |n: usize| {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let z = (seed ^ (seed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            ((z ^ (z >> 27)) >> 33) as usize % n
        };
        for _ in 0..60 {
            // Three sessions, each with its own state, that sometimes exchange updates.
            let (seed_state, first) = edit(&[], &insert(0, "0123456789"), 9);
            let mut states = vec![seed_state; 3];
            let mut updates = vec![first];
            for _ in 0..25 {
                let who = random(3);
                let len = crdt_get_text(&states[who]).unwrap().chars().count();
                let op = if len > 4 && random(3) == 0 {
                    let index = random(len - 2);
                    Delete {
                        index,
                        length: 1 + random(2),
                    }
                } else {
                    let index = if random(2) == 0 { len } else { random(len + 1) };
                    Insert {
                        index,
                        text: ["a", "bc", "é😀"][random(3)].into(),
                    }
                };
                let (state, update) = edit(&states[who], &[op], who as u64 + 20);
                states[who] = state;
                updates.push(update);
                if random(3) == 0 {
                    let other = states[random(3)].clone();
                    states[who] = crdt_merge_updates(&[&states[who], &other]).unwrap();
                }
            }
            let all: Vec<&[u8]> = updates.iter().map(Vec::as_slice).collect();
            let merged = crdt_merge_updates(&all).unwrap();
            let text = crdt_get_text(&merged);
            for repeat in updates.iter().chain(&states) {
                let again = crdt_apply_update(&merged, repeat).unwrap();
                assert_eq!(crdt_get_text(&again), text);
            }
        }
    }

    #[test]
    fn one_session_keeps_the_history_small() {
        let run = |session: Option<u64>| {
            let mut state = Vec::new();
            for i in 0..1_000 {
                let update = crdt_make_text_update(&state, &insert(i, "a"), session).unwrap();
                state = crdt_apply_update(&state, &update).unwrap();
            }
            state.len()
        };
        let (one, fresh) = (run(Some(7)), run(None));
        assert!(one < 2_000 && fresh > 30 * one, "{one} and {fresh} bytes");
    }
}
