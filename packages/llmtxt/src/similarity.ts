/**
 * Lightweight content similarity using n-gram fingerprinting.
 *
 * Portable TypeScript, checked against crates/llmtxt-core in CI.
 *
 * Note: `cosine_similarity` lives in semantic.rs (from Wave A, T116).
 * This module covers Jaccard/MinHash/ranking variants.
 *
 * @module similarity
 */

export type { SimilarityRankResult } from './similarity/primitives.js';

export {
  contentSimilarity,
  extractNgrams,
  extractWordShingles,
  fingerprintSimilarity,
  jaccardSimilarity,
  minHashFingerprint,
  rankBySimilarity,
} from './similarity/primitives.js';

// textSimilarity delegates to jaccardSimilarity (n-gram based) for backward compat.
export { jaccardSimilarity as textSimilarity } from './similarity/primitives.js';
