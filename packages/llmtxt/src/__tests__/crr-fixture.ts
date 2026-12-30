import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath } from 'node:url';
import { drizzle } from 'drizzle-orm/node-sqlite';
import { migrate } from 'drizzle-orm/node-sqlite/migrator';
import { loadCrSqliteExtensionPath } from '../crsqlite-loader.js';
import { LocalBackend } from '../local/local-backend.js';

const nativePath = process.env.CRSQLITE_TEST_PATH;
export const skipReason = 'cr-sqlite native extension unavailable on this platform';

export async function isCrSqliteAvailable(): Promise<boolean> {
  // A missing optional binary can skip locally. CI and activation failures must fail.
  if (nativePath) return true;
  const path = await loadCrSqliteExtensionPath();
  if (!path) return false;
  const db = new DatabaseSync(':memory:', { allowExtension: true });
  try {
    db.enableLoadExtension(true);
    db.loadExtension(path);
    return true;
  } catch {
    return false;
  } finally {
    db.close();
  }
}

/**
 * Exercise LocalBackend and native crsql_changes on a disposable CRR fixture.
 * v0.16.3 rejects secondary UNIQUE indexes, nullable primary keys and required
 * columns without defaults in the shipped schema. Never relax these on user DBs.
 */
export function crrBackend(storagePath: string): LocalBackend {
  const path = join(storagePath, 'llmtxt.db');
  writeFileSync(path, '', { flag: 'wx' });
  const db = new DatabaseSync(path);
  try {
    migrate(drizzle({ client: db }), {
      migrationsFolder: fileURLToPath(new URL('../local/migrations/', import.meta.url)),
    });
    const tables = db.prepare(
      "SELECT name, sql FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*' AND name NOT GLOB '__*' AND name != 'blob_attachments'"
    ).all();
    for (const { name, sql } of tables) {
      // Recreate only the empty fixture tables, retaining column names, types and PK order.
      const compatible = String(sql)
        .replace(/text PRIMARY KEY/g, 'text PRIMARY KEY NOT NULL')
        .replace(/text NOT NULL/g, "text NOT NULL DEFAULT ''")
        .replace(/integer NOT NULL/g, 'integer NOT NULL DEFAULT 0')
        .replace(/blob NOT NULL/g, "blob NOT NULL DEFAULT X''");
      db.exec(`DROP TABLE "${name}"; ${compatible}`);
    }
  } finally {
    db.close();
  }
  return new LocalBackend({
    storagePath, wal: false, leaseReaperIntervalMs: 0,
    crsqliteExtPath: nativePath, crsqliteRequired: true,
  });
}
