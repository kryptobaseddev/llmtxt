# Section CRDT rollout and rollback

Take and restore-test a backup of both section CRDT tables first. Drain old
replicas before switching traffic. The migration installs a delete trigger
even for roles that bypass row-level security. Only rows marked after a
verified snapshot write can be pruned in that transaction. The legacy
compactor and six-hour cleanup will fail on the trigger instead of dropping
rows. Keep the trigger and column in place across versions.

## Rollback

1. **Disable the old six-hour cleanup first** by removing the
   `startCrdtCompactionJob()` startup call from the rollback image. Also
   disable the old close-triggered compactor. Verify the image does neither
   before starting any old replica.
2. Stop writes, drain WebSockets and stop every replica. Take a second
   backup and inventory retained, quarantined and unverified rows. Preserve
   the migration and both backups. Do not downgrade or truncate these tables.
3. Start the rollback build with collaborative writes disabled. The old
   engine cannot replay retained history safely. Keep collaboration read-only
   until a verified repair build restores it. Compare row IDs and bytes with
   the backup, then replay pending history with the fixed engine.

## Migration on populated PostgreSQL tables

Use PostgreSQL 11 or newer. The constant empty-string default marks existing
updates unverified without rewriting their blobs. Treat older rows as an
uncapped backlog. The deploy runner uses one connection and separate autocommit
statements. Do not wrap this migration in a transaction. A five-second lock
timeout bounds lock acquisition for the column, trigger and index. The column
still needs a brief exclusive lock. The partial index initially covers every
old row and builds concurrently with ordinary writes. Check free disk space,
long transactions and the lock queue before starting.

If the build is interrupted, startup fails. Inspect `pg_index.indisvalid`
and `indisready`. Drop an invalid index with
`DROP INDEX CONCURRENTLY section_crdt_updates_pending_idx` outside a
transaction, then retry the migration. Keep the guard trigger installed.
