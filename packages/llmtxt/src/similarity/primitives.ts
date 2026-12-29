// Mirrors crates/llmtxt-core/src/similarity.rs. String order in Rust is UTF-8
// byte order, equivalent to scalar order but different from JS UTF-16 order.
function compareScalars(a: string, b: string): number {
  for (let i = 0; i < a.length && i < b.length;) {
    const left = a.codePointAt(i)!;
    const right = b.codePointAt(i)!;
    if (left !== right) return left - right;
    i += left > 0xffff ? 2 : 1;
  }
  return a.length - b.length;
}

function windows(parts: string[], n: number, separator: string): string[] {
  n >>>= 0; // wasm-bindgen takes a u32.
  if (!n || n > parts.length) return [];
  const grams = new Set<string>();
  for (let i = 0; i <= parts.length - n; i++) grams.add(parts.slice(i, i + n).join(separator));
  return [...grams].sort(compareScalars);
}

function normalized(text: string): string {
  // wasm-bindgen encodes JS strings as UTF-8, replacing isolated surrogates.
  return text.replace(/[\ud800-\udfff]/gu, '\ufffd').toLowerCase();
}

export function extractNgrams(text: string, n = 3): string[] {
  const words = normalized(text).match(/\P{White_Space}+/gu) ?? [];
  return windows([...words.join(' ')], n, '');
}

export function extractWordShingles(text: string, n = 2): string[] {
  return windows(normalized(text).match(/[\p{Alphabetic}\p{Number}]+/gu) ?? [], n, ' ');
}

function jaccard(a: string[], b: string[]): number {
  if (!a.length && !b.length) return 1;
  const left = new Set(a);
  let common = 0;
  for (const gram of b) if (left.has(gram)) common++;
  return common / (a.length + b.length - common);
}

export function contentSimilarity(a: string, b: string): number {
  return jaccard(extractWordShingles(a), extractWordShingles(b));
}

export function jaccardSimilarity(a: string, b: string): number {
  return jaccard(extractNgrams(a), extractNgrams(b));
}

export function minHashFingerprint(text: string, numHashes = 64, ngramSize = 3): number[] {
  numHashes >>>= 0;
  // A wasm32 Vec<u32> cannot exceed isize::MAX bytes, including wrapped negative counts.
  if (numHashes > 0x1fffffff) throw new RangeError('Invalid hash count');
  const result = new Array<number>(numHashes).fill(0xffffffff);
  const encoder = new TextEncoder();
  for (const gram of extractNgrams(text, ngramSize)) {
    const bytes = encoder.encode(gram);
    for (let i = 0; i < result.length; i++) {
      let hash = 0x811c9dc5 + i;
      for (const byte of bytes) hash = Math.imul(hash ^ byte, 0x01000193);
      result[i] = Math.min(result[i], hash >>> 0);
    }
  }
  return result;
}

export function fingerprintSimilarity(a: number[], b: number[]): number {
  if (a.length !== b.length || a.length === 0) return 0;
  let matches = 0;
  for (let i = 0; i < a.length; i++) if (a[i] === b[i]) matches++;
  return matches / a.length;
}

export interface SimilarityRankResult {
  index: number;
  score: number;
}

export function rankBySimilarity(
  query: string,
  candidates: string[],
  options: { method?: 'ngram' | 'shingle'; threshold?: number } = {},
): SimilarityRankResult[] {
  // Rust parses candidates as a JSON array of valid Unicode strings.
  for (const candidate of candidates) {
    if (typeof candidate !== 'string' || /[\ud800-\udfff]/u.test(candidate)) {
      throw new Error('rankBySimilarity failed: Invalid candidates JSON');
    }
  }
  const similarity = options.method === 'ngram' ? jaccardSimilarity : contentSimilarity;
  const threshold = Number.isFinite(options.threshold) ? options.threshold! : 0;
  return candidates.map((candidate, index) => ({ index, score: similarity(query, candidate) }))
    .filter(({ score }) => score > threshold)
    .sort((a, b) => b.score - a.score);
}

export { jaccardSimilarity as textSimilarity };
