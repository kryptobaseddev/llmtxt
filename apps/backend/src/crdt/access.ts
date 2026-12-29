import { eq } from 'drizzle-orm';
import type { FastifyInstance } from 'fastify';
import { db, dbDriver, schema } from '../db/index.js';
import { withRlsContext, type RlsContext } from '../db/rls.js';
import { loadSectionState } from './persistence.js';
import { crdt_state_vector } from './primitives.js';

// The shared SDK read interface has no actor. Keep the authenticated PG
// queries in the server and continue to use the adapter for local storage.
export async function readDocument(app: FastifyInstance, slug: string, userId: string) {
  if (dbDriver !== 'postgres') return app.backendCore.getDocumentBySlug(slug);
  const d = schema.documents;
  return withRlsContext(db, { userId }, async (tx: typeof db) => {
    const [doc] = await tx.select({ ownerId: d.ownerId }).from(d).where(eq(d.slug, slug)).limit(1);
    return doc;
  });
}

export async function readState(app: FastifyInstance, slug: string, sid: string, actor: RlsContext) {
  if (dbDriver !== 'postgres') return app.backendCore.getCrdtState(slug, sid);
  const row = await loadSectionState(slug, sid, actor);
  if (!row) return null;
  return {
    snapshotBase64: row.crdtState.toString('base64'),
    stateVectorBase64: crdt_state_vector(row.crdtState).toString('base64'),
    updatedAt: row.updatedAt?.getTime() ?? Date.now(),
  };
}
