-- Verify legacy rows on first replay. New verified rows explicitly store NULL.
ALTER TABLE section_crdt_updates ADD COLUMN IF NOT EXISTS pending_hash text DEFAULT '';
--> statement-breakpoint
CREATE INDEX IF NOT EXISTS section_crdt_updates_pending_idx
  ON section_crdt_updates (document_id, section_id, seq) WHERE pending_hash IS NOT NULL;
--> statement-breakpoint
-- Old replicas cannot set this transaction-local row marker. Abort their whole compaction.
CREATE OR REPLACE FUNCTION guard_crdt_prune() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF OLD.pending_hash IS DISTINCT FROM 'verified-prune' THEN
    RAISE EXCEPTION 'CRDT prune requires verified coverage';
  END IF;
  RETURN OLD;
END $$;
--> statement-breakpoint
DO $$
BEGIN
  CREATE TRIGGER require_verified_crdt_prune BEFORE DELETE ON section_crdt_updates
    FOR EACH ROW EXECUTE FUNCTION guard_crdt_prune();
EXCEPTION WHEN duplicate_object THEN NULL;
END $$;
