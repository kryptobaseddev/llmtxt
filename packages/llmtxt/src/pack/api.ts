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
  /**
   * Lowercase hex digest of the original bytes, all 64 digits. Null in a pack with short
   * addresses, which does not hold it: see `list({ fullAddresses: true })`.
   */
  sha256: string | null;
  /** Whether the version is archived. */
  cold: boolean;
}

/** An open, read-only LTXP pack. Call close() when finished. */
export interface Pack {
  /**
   * List all versions, including archived ones, without decoding blocks.
   *
   * With `fullAddresses` no `sha256` is null. In a pack with short addresses that restores
   * every object once, at the cost and with the limits of verify().
   */
  list(options?: { fullAddresses?: boolean }): PackEntry[];
  /** Restore one exact version. Throws for missing versions or failed integrity checks. */
  read(version: VersionKey): Uint8Array;
  /** Indexed, case-sensitive byte substring search. Up to 64 KiB. Empty matches every version. `sha256` is null in a pack with short addresses. */
  search(literal: Uint8Array): PackEntry[];
  /** Verify every object one at a time. Throws on corruption or a missing external source. */
  verify(): void;
  /**
   * Release the reader, its pack bytes and its caches. Safe to call twice.
   * Forgetting close() keeps them in WASM memory until garbage collection
   * runs the wasm-bindgen finalizer, which may never happen.
   */
  close(): void;
}

/** How to build a pack. */
export interface PackBuildOptions {
  /**
   * `'live'` (default) puts the newest version of every document into blocks of their own,
   * of 4 MiB. `'archive'` keeps all versions of a document together in blocks of 16 MiB,
   * which is smaller and slower to read from.
   */
  profile?: 'live' | 'archive';
  /**
   * `'history'` (default) groups the versions of each document, as `profile` says.
   * `'sequence'` keeps them in the order of the array, whatever their document. That is
   * smaller for many short records that follow each other, such as mail or logs, and another
   * order of the array then gives other bytes.
   */
  order?: 'history' | 'sequence';
  /**
   * Store only the first bytes of each SHA-256, as many as tell the objects of the pack
   * apart. Saves about 30 bytes for each different body. list() and search() then give
   * `sha256: null`. Every object is still checked when it is read: the blocks by their full
   * SHA-256, the object by the stored bytes. Readers from before this option refuse such a
   * pack. Default false.
   */
  shortAddresses?: boolean;
  /**
   * Most bytes of one block before compression, 4 KiB to 16 MiB. A read decompresses whole
   * blocks, so smaller ones read faster and compress less. The default follows `profile`.
   * A build throws when one version would need more than 64 blocks.
   */
  blockBytes?: number;
  /**
   * Most bytes to accept, bodies and names together, before deduplication. 16 MiB by
   * default, 512 MiB at most. The call blocks JavaScript and needs several times the
   * content as memory, which the process keeps afterwards. Raise it for your own content
   * only.
   */
  maxBytes?: number;
}

const DEFAULT_BUILD_BYTES = 16 * 2 ** 20;
const MAX_BUILD_BYTES = 512 * 2 ** 20;
const MAX_VERSIONS = 262_144;
const MIN_BLOCK_BYTES = 4 * 2 ** 10;
const MAX_BLOCK_BYTES = 16 * 2 ** 20;

/** The synchronous API shared by Node and browser builds. */
export interface PackApi {
  /**
   * Build a zstd/1 pack with up to 262,144 versions and, unless `maxBytes` says otherwise,
   * 16 MiB of bodies and names. What it returns can be opened and listed: it throws when the
   * pack would exceed 128 MiB or the listing 64 MiB. Duplicate (task, slug, versionUid) keys throw. The same versions
   * and options give the same bytes, in any order unless `order` is `'sequence'`.
   *
   * @throws RangeError for more versions, or a `maxBytes` or `blockBytes` out of range.
   * @throws TypeError for an unknown option or a value of the wrong type.
   */
  build(versions: readonly PackVersion[], options?: PackBuildOptions): Uint8Array;
  /**
   * Copy and open a flat pack of at most 128 MiB and 262,144 versions.
   * Validates the directory up front. Use verify() to check all payloads.
   * Supports raw/1 and zstd/1. Native xz and DEFLATE recipes are unavailable.
   *
   * @remarks
   * The reader allows 1,000,000 objects, 5,000,000 chunks and 65,536 blocks.
   * Each block expands to at most 64 MiB. Each metadata table, JSON listing
   * and restored object is limited to 64 MiB. A read touches at most 64 blocks
   * and 4,096 slices per object. Unwrapping allows four levels and 32 MiB of
   * expansion per object. The decode allocation budget is 256 MiB and caches
   * share 64 MiB. These budgets exclude the input copy and JavaScript results.
   * Each read, search or verify allows 1 GiB of combined block decompression
   * and decoded chunk bytes across all objects. Repeated decompressions and
   * each use of a cached chunk count toward that limit, as do object tables.
   * verify() spends about twice the content size and a broad search up to three
   * times. With more than about 500 MB of content verify() can throw, and with
   * more than about 340 MB a broad search. Such packs still open, and single
   * versions can be read. Use the native library for the rest.
   */
  open(data: Uint8Array): Pack;
}

type Bindings = Pick<typeof import('../../wasm/llmtxt_core.js'), 'pack_build' | 'PackArchive'>;

// Reject detached buffers in JS and give WASM an unmodified length getter.
function byteView(value: Uint8Array): Uint8Array {
  if (!(value instanceof Uint8Array)) throw new TypeError('expected Uint8Array');
  const length = value.length;
  const view = new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  if (view.length !== length) throw new TypeError('invalid Uint8Array length');
  return view;
}

const BUILD_OPTIONS = ['profile', 'order', 'shortAddresses', 'blockBytes', 'maxBytes'];

// A misspelled option would otherwise be ignored, and the caller gets another pack than asked for.
function checkOptions(options: unknown, known: readonly string[]): void {
  if (typeof options !== 'object' || options === null || Array.isArray(options)) {
    throw new TypeError('expected options');
  }
  for (const name of Object.keys(options)) {
    if (!known.includes(name)) throw new TypeError(`unknown pack option: ${name}`);
  }
}

/** Wrap the selected WASM instance without loading either target here. */
export function createPack(wasm: () => Bindings): PackApi {
  return {
    build(versions, options = {}) {
      const { pack_build } = wasm();
      checkOptions(options, BUILD_OPTIONS);
      const {
        profile = 'live', order = 'history', shortAddresses = false,
        maxBytes = DEFAULT_BUILD_BYTES, blockBytes,
      } = options;
      if (!Array.isArray(versions)) throw new TypeError('expected an array of pack versions');
      // Bound the temporary array before mapping the input for Rust.
      if (versions.length > MAX_VERSIONS) throw new RangeError('too many pack versions');
      if (!Number.isInteger(maxBytes) || maxBytes < 0 || maxBytes > MAX_BUILD_BYTES) {
        throw new RangeError('maxBytes must be a whole number up to 512 MiB');
      }
      if (profile !== 'live' && profile !== 'archive') throw new TypeError('unknown pack profile');
      if (order !== 'history' && order !== 'sequence') throw new TypeError('unknown pack order');
      if (typeof shortAddresses !== 'boolean') throw new TypeError('shortAddresses must be a boolean');
      if (blockBytes !== undefined
        && (!Number.isInteger(blockBytes) || blockBytes < MIN_BLOCK_BYTES || blockBytes > MAX_BLOCK_BYTES)) {
        throw new RangeError('blockBytes must be a whole number from 4 KiB to 16 MiB');
      }
      const rows = versions.map(({ task, slug, versionUid, parentVersionUid, mime, bytes }) => ({
        task, slug, versionUid, parentVersionUid, mime, bytes: byteView(bytes),
      }));
      try {
        return pack_build(
          rows, maxBytes, profile === 'archive', order === 'sequence', shortAddresses, blockBytes,
        );
      } catch (error) {
        if (blockBytes !== undefined && String(error).includes('max_blocks_per_read')) {
          throw new RangeError('blockBytes is too small: one version needs more than 64 blocks', { cause: error });
        }
        throw error;
      }
    },
    open(data) {
      const { PackArchive } = wasm();
      let reader: InstanceType<typeof PackArchive> | null = new PackArchive(byteView(data));
      function current() {
        if (!reader) throw new Error('pack is closed');
        return reader;
      }
      return {
        list(options = {}) {
          checkOptions(options, ['fullAddresses']);
          const { fullAddresses = false } = options;
          if (typeof fullAddresses !== 'boolean') throw new TypeError('fullAddresses must be a boolean');
          return JSON.parse(current().list(fullAddresses)) as PackEntry[];
        },
        read: (version) => current().read(version),
        search: (literal) => JSON.parse(current().search(byteView(literal))) as PackEntry[],
        verify: () => current().verify(),
        close() {
          reader?.free();
          reader = null;
        },
      };
    },
  };
}
