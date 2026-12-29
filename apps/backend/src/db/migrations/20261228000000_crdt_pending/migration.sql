-- Verify legacy rows on first replay. New verified rows explicitly store NULL.
ALTER TABLE section_crdt_updates ADD COLUMN pending_hash text DEFAULT '';
--> statement-breakpoint
CREATE INDEX section_crdt_updates_pending_idx
  ON section_crdt_updates (document_id, section_id, seq) WHERE pending_hash IS NOT NULL;
--> statement-breakpoint
CREATE TRIGGER require_verified_crdt_prune BEFORE DELETE ON section_crdt_updates
  WHEN OLD.pending_hash IS NOT 'verified-prune'
BEGIN
  SELECT RAISE(ABORT, 'CRDT prune requires verified coverage');
END;
