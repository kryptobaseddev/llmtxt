/** A version is unique within a document identified by task and slug. */
export interface VersionKey {
  /** Namespace, up to 1,024 UTF-8 bytes. */
  task: string;
  /** Document name, up to 1,024 UTF-8 bytes. */
  slug: string;
  /** Version identifier, up to 512 UTF-8 bytes. */
  versionUid: string;
}

/** A version to store. The body may contain any bytes, including invalid UTF-8. */
export interface PackVersion extends VersionKey {
  /** Previous version of this document, up to 512 UTF-8 bytes. */
  parentVersionUid?: string | null;
  /** Media type, up to 1,024 UTF-8 bytes. */
  mime: string;
  /** Exact body bytes. */
  bytes: Uint8Array;
}

/** One manifest alias. Multiple versions can share the same body. */
export interface PackEntry extends VersionKey {
  /** Previous version of this document, or null. */
  parentVersionUid: string | null;
  /** Media type as stored. */
  mime: string;
  /** Uncompressed length in bytes. */
  byteSize: number;
  /** Lowercase hex digest of the original bytes. */
  sha256: string;
  /** Whether the version is archived. */
  cold: boolean;
}

/** An open, read-only LTXP v2 pack. Call close() when finished. */
export interface Pack {
  /** List all versions, including archived ones, without decoding blocks. */
  list(): PackEntry[];
  /** Restore one exact version. Throws for missing versions or failed integrity checks. */
  read(version: VersionKey): Uint8Array;
  /** Indexed, case-sensitive byte substring search. Up to 64 KiB. Empty matches every version. */
  search(literal: Uint8Array): PackEntry[];
  /** Verify every object one at a time. Throws on corruption or a missing external source. */
  verify(): void;
  /** Release the reader, its pack bytes and its caches. */
  close(): void;
}

/** The synchronous API shared by Node and browser builds. */
export interface PackApi {
  /**
   * Build a zstd/1 pack with up to 16,384 versions and 16 MiB of total body
   * bytes before deduplication. Duplicate (task, slug, versionUid) keys throw.
   */
  build(versions: readonly PackVersion[]): Uint8Array;
  /**
   * Copy and open a flat pack of at most 128 MiB and 16,384 versions.
   * Validates the directory up front. Use verify() to check all payloads.
   * Supports raw/1 and zstd/1. Native xz and DEFLATE recipes are unavailable.
   *
   * @remarks
   * The reader allows 1,000,000 objects, 5,000,000 chunks and 65,536 blocks.
   * Each block expands to at most 128 MiB. Each metadata table, JSON listing
   * and restored object is limited to 64 MiB. A read touches at most 64 blocks
   * and 4,096 slices per object. Unwrapping allows four levels and 32 MiB of
   * expansion per object. The decode allocation budget is 256 MiB and caches
   * share 64 MiB. These budgets exclude the input copy and JavaScript results.
   */
  open(data: Uint8Array): Pack;
}

type Bindings = Pick<typeof import('../../wasm/llmtxt_core.js'), 'pack_build' | 'PackArchive'>;

/** Wrap the selected WASM instance without loading either target here. */
export function createPack(wasm: () => Bindings): PackApi {
  return {
    build: (versions) => wasm().pack_build(versions),
    open(data) {
      const { PackArchive } = wasm();
      const reader = new PackArchive(data);
      return {
        list: () => JSON.parse(reader.list()) as PackEntry[],
        read: (version) => reader.read(version),
        search: (literal) => JSON.parse(reader.search(literal)) as PackEntry[],
        verify: () => reader.verify(),
        close: () => reader.free(),
      };
    },
  };
}
