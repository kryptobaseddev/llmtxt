//! A live editing session on one section.

use super::text::edit_document;
use super::{CrdtTextOp, load_doc};
use loro::{ExportMode, LoroDoc, VersionVector};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Keeps one section open for many edits.
///
/// Loro records an author identity with every edit. [`crdt_make_text_update`] has to use a
/// new one each time, which grows a section by about 65 bytes per edit. A session uses one
/// for all its edits. The identity is random and never leaves the session: two different
/// edits with the same identity would be mixed without an error, so it must not be saved,
/// copied or reused. After a restart, open a new session from the saved state.
///
/// [`crdt_make_text_update`]: super::crdt_make_text_update
pub struct CrdtTextSession {
    doc: LoroDoc,
    /// Updates that came before the edits they build on, by digest.
    early: HashMap<[u8; 32], Early>,
    early_bytes: usize,
}

struct Early {
    end: VersionVector,
    bytes: usize,
}

/// Loro keeps early updates in memory until their base arrives, which may be never.
const MAX_EARLY_BYTES: usize = 16 << 20;

impl CrdtTextSession {
    /// Open a section from its saved state. An empty state starts a new section.
    ///
    /// # Errors
    /// Rejects an invalid or incomplete state.
    pub fn new(state: &[u8]) -> Result<Self, String> {
        let doc = load_doc(state).ok_or("Invalid or incomplete Loro base state")?;
        Ok(Self {
            doc,
            early: HashMap::new(),
            early_bytes: 0,
        })
    }

    /// Edit the current text and return the update for the others. See
    /// [`crdt_make_text_update`](super::crdt_make_text_update) for the operations.
    ///
    /// # Errors
    /// Rejects invalid operations. The text then stays as it was.
    pub fn edit(&mut self, ops: &[CrdtTextOp]) -> Result<Vec<u8>, String> {
        edit_document(&self.doc, ops)
    }

    /// Take in an update or a whole state from someone else, in any order and any number
    /// of times.
    ///
    /// # Errors
    /// Reports invalid bytes, and an update whose earlier edits are missing. The session
    /// keeps such an update and applies it as soon as the missing edits arrive. After 16 MiB
    /// of early updates it takes in only what it can apply at once.
    pub fn receive(&mut self, update: &[u8]) -> Result<(), String> {
        const WAITING: &str = "Missing earlier edits: this update waits until they arrive";

        let digest: [u8; 32] = Sha256::digest(update).into();
        if self.early.contains_key(&digest) {
            // Loro would store another copy.
            return Err(WAITING.into());
        }
        if self.early_bytes >= MAX_EARLY_BYTES {
            // Only what can be applied now, such as the edits the others wait for.
            let trial = self.doc.fork();
            if trial
                .import(update)
                .map_err(|e| e.to_string())?
                .pending
                .is_some()
            {
                return Err("Too many updates wait for earlier edits. Open a new session".into());
            }
        }
        let status = self.doc.import(update).map_err(|e| e.to_string())?;
        if status.pending.is_some() {
            let end = LoroDoc::decode_import_blob_meta(update, true)
                .map_err(|e| e.to_string())?
                .partial_end_vv;
            let bytes = update.len();
            self.early.insert(digest, Early { end, bytes });
            self.early_bytes = self.early_bytes.saturating_add(bytes);
        }
        if !self.early.is_empty() {
            let known = self.doc.oplog_vv();
            let bytes = &mut self.early_bytes;
            self.early.retain(|_, early| {
                let waits = !known.includes_vv(&early.end);
                if !waits {
                    *bytes = bytes.saturating_sub(early.bytes);
                }
                waits
            });
        }
        if status.pending.is_some() {
            return Err(WAITING.into());
        }
        Ok(())
    }

    /// The current text.
    #[must_use]
    pub fn text(&self) -> String {
        self.doc.get_text("content").to_string()
    }

    /// The state to save. It leaves out updates that still wait for earlier edits.
    ///
    /// # Errors
    /// Reports a failed export.
    pub fn state(&self) -> Result<Vec<u8>, String> {
        self.doc
            .export(ExportMode::Snapshot)
            .map_err(|e| e.to_string())
    }

    /// The version to send to others, so that they can answer with what is missing here.
    #[must_use]
    pub fn state_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }
}

#[cfg(feature = "wasm")]
mod wasm {
    use super::CrdtTextSession;
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(js_name = CrdtTextSession)]
    pub struct Session(CrdtTextSession);

    #[wasm_bindgen(js_class = CrdtTextSession)]
    impl Session {
        #[wasm_bindgen(constructor)]
        pub fn new(state: &[u8]) -> Result<Session, String> {
            CrdtTextSession::new(state).map(Self)
        }

        pub fn edit(&mut self, operations: &str) -> Result<Vec<u8>, String> {
            let ops = serde_json::from_str::<Vec<_>>(operations).map_err(|e| e.to_string())?;
            self.0.edit(&ops)
        }

        pub fn receive(&mut self, update: &[u8]) -> Result<(), String> {
            self.0.receive(update)
        }

        pub fn text(&self) -> String {
            self.0.text()
        }

        pub fn state(&self) -> Result<Vec<u8>, String> {
            self.0.state()
        }

        pub fn state_vector(&self) -> Vec<u8> {
            self.0.state_vector()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crdt::{crdt_apply_update, crdt_get_text, crdt_make_text_update};

    fn insert(index: usize, text: &str) -> Vec<CrdtTextOp> {
        vec![CrdtTextOp::Insert {
            index,
            text: text.into(),
        }]
    }

    #[test]
    fn one_session_keeps_the_history_small() {
        let mut session = CrdtTextSession::new(&[]).unwrap();
        let mut separate = Vec::new();
        for i in 0..1_000 {
            session.edit(&insert(i, "a")).unwrap();
            let update = crdt_make_text_update(&separate, &insert(i, "a")).unwrap();
            separate = crdt_apply_update(&separate, &update).unwrap();
        }
        let state = session.state().unwrap();
        assert_eq!(crdt_get_text(&state).unwrap(), "a".repeat(1_000));
        assert!(state.len() < 2_000 && separate.len() > 30 * state.len());
    }

    #[test]
    fn sessions_from_one_saved_state_keep_every_edit() {
        let mut first = CrdtTextSession::new(&[]).unwrap();
        first.edit(&insert(0, "base ")).unwrap();
        let saved = first.state().unwrap();
        // The first session goes on. Two restarts continue from the older state.
        let a = first.edit(&insert(5, "AAAA")).unwrap();
        let mut second = CrdtTextSession::new(&saved).unwrap();
        let b = second.edit(&insert(5, "BBBBBB")).unwrap();
        let mut third = CrdtTextSession::new(&saved).unwrap();
        let c = third.edit(&insert(5, "CC")).unwrap();
        let mut texts = Vec::new();
        for order in [[&a, &b, &c], [&c, &a, &b], [&b, &c, &a]] {
            let mut reader = CrdtTextSession::new(&saved).unwrap();
            for update in order.into_iter().chain(order) {
                reader.receive(update).unwrap();
            }
            texts.push(reader.text());
        }
        assert!(texts.iter().all(|text| *text == texts[0]));
        for part in ["base ", "AAAA", "BBBBBB", "CC"] {
            assert!(texts[0].contains(part), "{}", texts[0]);
        }
    }

    #[test]
    fn a_refused_edit_changes_nothing() {
        let mut session = CrdtTextSession::new(&[]).unwrap();
        session.edit(&insert(0, "abc")).unwrap();
        let version = session.state_vector();
        // The insert is valid, the deletion reaches past the end.
        let mut ops = insert(3, "x");
        ops.push(CrdtTextOp::Delete {
            index: 1,
            length: 9,
        });
        assert!(session.edit(&ops).is_err());
        ops[1] = CrdtTextOp::Delete {
            index: 1,
            length: 1,
        };
        ops.push(CrdtTextOp::Insert {
            index: 99,
            text: "y".into(),
        });
        assert!(session.edit(&ops).is_err());
        assert_eq!(
            (session.text().as_str(), session.state_vector()),
            ("abc", version)
        );
    }

    #[test]
    fn an_early_update_waits_for_the_missing_edits() {
        let mut writer = CrdtTextSession::new(&[]).unwrap();
        let first = writer.edit(&insert(0, "one ")).unwrap();
        let second = writer.edit(&insert(4, "two")).unwrap();
        let mut reader = CrdtTextSession::new(&[]).unwrap();
        assert!(reader.receive(&second).is_err());
        assert_eq!(reader.text(), "");
        reader.receive(&first).unwrap();
        assert_eq!(reader.text(), "one two");
        reader.receive(&second).unwrap();
        assert!(reader.receive(&[1, 2, 3]).is_err());
        assert_eq!(reader.text(), "one two");
    }

    #[test]
    fn early_updates_take_a_limited_amount_of_memory() {
        let mut writer = CrdtTextSession::new(&[]).unwrap();
        let first = writer.edit(&insert(0, "sent last")).unwrap();
        let mut reader = CrdtTextSession::new(&[]).unwrap();
        let mut noise = 1u64;
        let mut early = |writer: &mut CrdtTextSession| {
            // Text that does not compress well.
            let text: String = (0..500_000)
                .map(|_| {
                    noise = noise
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    char::from_u32(0x4E00 + (noise >> 40) as u32 % 20_000).unwrap()
                })
                .collect();
            writer.edit(&insert(0, &text)).unwrap()
        };
        let update = early(&mut writer);
        for _ in 0..5 {
            assert!(reader.receive(&update).unwrap_err().contains("waits"));
        }
        assert_eq!(reader.early_bytes, update.len(), "repeats are kept once");
        let full = (0..40).find(|_| {
            let error = reader.receive(&early(&mut writer)).unwrap_err();
            error.contains("Open a new session")
        });
        assert!(full.is_some());
        assert!(reader.early_bytes < MAX_EARLY_BYTES + 2 * update.len());
        // The first edit is still welcome, and it settles all that wait.
        let state = writer.state().unwrap();
        reader.receive(&first).unwrap();
        assert_eq!((reader.early.len(), reader.early_bytes), (0, 0));
        assert_eq!(reader.state_vector().len(), writer.state_vector().len());
        reader.receive(&state).unwrap();
        assert_eq!(reader.text(), writer.text());

        // Updates that arrive early and are settled soon never add up.
        for _ in 0..12 {
            let base = early(&mut writer);
            let next = early(&mut writer);
            assert!(reader.receive(&next).is_err());
            reader.receive(&base).unwrap();
        }
        assert_eq!(
            (reader.text() == writer.text(), reader.early_bytes),
            (true, 0)
        );
        let mut reader = CrdtTextSession::new(&[]).unwrap();
        // Its own work goes on and can be saved.
        reader.edit(&insert(0, "mine")).unwrap();
        assert_eq!(
            crdt_get_text(&reader.state().unwrap()).as_deref(),
            Some("mine")
        );
    }
}
