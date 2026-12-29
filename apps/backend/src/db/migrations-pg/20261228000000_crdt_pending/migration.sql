-- Verify legacy rows on first replay. New verified rows explicitly store NULL.
ALTER TABLE section_crdt_updates ADD COLUMN IF NOT EXISTS pending_hash text DEFAULT '';
--> statement-breakpoint
CREATE INDEX IF NOT EXISTS section_crdt_updates_pending_idx
  ON section_crdt_updates (document_id, section_id, seq) WHERE pending_hash IS NOT NULL;
