/**
 * Functions of Linked Markdown over either WASM build.
 *
 * This module loads nothing, so that each entry decides how WASM is loaded.
 *
 * @module lmd/api
 */
import type {
  AgentViewInput,
  AgentViewOptions,
  AkbPin,
  BlockIdMap,
  CheckedCitation,
  ComponentManifest,
  CorpusDocument,
  Diagnostic,
  DiagnosticsOptions,
  ExpandOptions,
  Expanded,
  JsonValue,
  Leaf,
  LinkGraph,
  LmdDoc,
  OffsetUnit,
  RenderOptions,
  Rendered,
  Resolver,
  ResolverRequest,
  Result,
  Rewrite,
  RewriteOptions,
  SectionEdit,
  Span,
  SubjectLookup,
  SubjectRecord,
  TrackedEdit,
} from './types.js';

export type * from './types.js';

/** The Linked Markdown functions, identical in both entries. */
export interface Lmd {
  /**
   * Scan a document for its structure and references.
   *
   * @param source - The document.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   * @returns The structure of the document.
   */
  scan(source: string, offsets?: OffsetUnit): LmdDoc;

  /**
   * Report zero-width characters, bidirectional controls and misplaced byte
   * order marks.
   *
   * @param source - The document.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   * @returns The hidden characters in source order.
   */
  lint(source: string, offsets?: OffsetUnit): Diagnostic[];

  /**
   * List the components and references of a page without resolving anything.
   *
   * @param source - The document.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   */
  componentManifest(source: string, offsets?: OffsetUnit): ComponentManifest;

  /**
   * Replace embeds with the documents they refer to, for one reader.
   *
   * @remarks
   * Every reference is checked, and included documents are checked again before
   * delivery. A refused reference becomes `…` and is not named in the result.
   *
   * @param source - The document.
   * @param resolver - The host's access check and store.
   * @param options - Limits, and a receiver for editor-only diagnostics.
   * @throws If an option is out of range or the resolver throws.
   */
  expand(source: string, resolver: Resolver, options?: ExpandOptions): Expanded;

  /**
   * Render a document as a safe HTML fragment.
   *
   * @remarks
   * With a resolver, references are checked as in {@link Lmd.expand}. Without one
   * the HTML names every reference, so show it only to authors.
   *
   * @param source - The document.
   * @param options - Resolver, URL settings and limits.
   * @throws If the resolver throws.
   */
  renderHtml(source: string, options?: RenderOptions): Rendered;

  /**
   * Check every citation and digest pin once. The result names withheld targets,
   * so it is for editors only.
   *
   * @param source - The citing document.
   * @param resolver - The host's store of revisions.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   * @returns One entry for each citation, in source order.
   */
  checkCitations(source: string, resolver: Resolver, offsets?: OffsetUnit): CheckedCitation[];

  /**
   * Write a checked citation such as `[[key@3~0:5:sha256]]`.
   *
   * @param address - A complete AKB address with its pin.
   * @param targetSource - The entire text of the pinned revision.
   * @param span - The cited range of `targetSource`, such as a block's span.
   * @param offsets - Unit of `span`, `'utf8'` by default.
   * @throws With `invalidSpan` or `invalidAddress` in the message.
   */
  cite(address: string, targetSource: string, span: Span, offsets?: OffsetUnit): string;

  /**
   * Read the pin of a complete AKB address.
   *
   * @param address - For example `project:space/key@3`.
   * @returns The pin, or null for any other address.
   */
  akbPin(address: string): AkbPin | null;

  /**
   * Find the current record for a subject. Outdated records never match.
   *
   * @param records - The records that this reader may see.
   * @param subject - Subject, compared exactly.
   * @param scope - Scope, compared exactly.
   */
  lookupSubject(records: readonly SubjectRecord[], subject: string, scope: string): SubjectLookup;

  /**
   * List the documents and sections of a corpus with their size, hash and link
   * counts, one tab-separated row each. Nothing is checked or withheld.
   *
   * @param docs - The corpus.
   * @param tokenBudget - Maximum size, at four UTF-8 bytes per token.
   * @returns As many whole rows as fit in the budget.
   */
  map(docs: readonly CorpusDocument[], tokenBudget: number): string;

  /**
   * Make the map for one reader. Withheld references affect no title, size, hash
   * or count.
   *
   * @param docs - The documents that this reader may see.
   * @param tokenBudget - Maximum size, at four UTF-8 bytes per token.
   * @param resolver - The host's access check.
   * @param options - A receiver for editor-only diagnostics. Their spans index the
   * document that contains them, which they do not name.
   * @throws If the resolver throws.
   */
  readerMap(
    docs: readonly CorpusDocument[],
    tokenBudget: number,
    resolver: Resolver,
    options?: DiagnosticsOptions,
  ): Expanded;

  /**
   * Build the link graph of a corpus. Nothing is checked or withheld.
   *
   * @param docs - The corpus.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   */
  graph(docs: readonly CorpusDocument[], offsets?: OffsetUnit): LinkGraph;

  /**
   * Build the link graph for one reader, without withheld edges and targets.
   *
   * @remarks
   * Edge spans are always UTF-8 bytes of the redacted documents, which are not
   * returned. Do not use them to slice the originals.
   *
   * @param docs - The documents that this reader may see.
   * @param resolver - The host's access check.
   * @throws If the resolver throws.
   */
  readerGraph(docs: readonly CorpusDocument[], resolver: Resolver): LinkGraph;

  /**
   * Read a document, section, heading or block as written. Nothing is checked.
   *
   * @param docs - The corpus.
   * @param address - For example `guide`, `guide#h-plan` or `guide#^intro`.
   * @returns The exact text, or null if the address does not exist.
   */
  read(docs: readonly CorpusDocument[], address: string): string | null;

  /**
   * Replace a whole section if its hash still matches.
   *
   * @param source - The document.
   * @param sectionId - Id from {@link Lmd.scan}.
   * @param newText - Replacement, including the heading.
   * @param expectedSha256 - Hash of the section that the editor saw.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   */
  editSection(
    source: string,
    sectionId: string,
    newText: string,
    expectedSha256: string,
    offsets?: OffsetUnit,
  ): Result<SectionEdit>;

  /**
   * Replace a block if its hash still matches. Identical copies are refused as
   * `ambiguous`. Use {@link Lmd.editBlockAt} to choose one.
   *
   * @param source - The document.
   * @param blockId - Id from {@link Lmd.scan}.
   * @param newText - Replacement text.
   * @param expectedSha256 - Hash of the block that the editor saw.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   */
  editBlock(
    source: string,
    blockId: string,
    newText: string,
    expectedSha256: string,
    offsets?: OffsetUnit,
  ): Result<SectionEdit>;

  /**
   * Replace the block at an exact position if its hash still matches.
   *
   * @param source - The document.
   * @param span - The complete span of a block from {@link Lmd.scan}.
   * @param newText - Replacement text.
   * @param expectedSha256 - Hash of the block that the editor saw.
   * @param offsets - Unit of `span` and of the returned spans, `'utf8'` by default.
   */
  editBlockAt(
    source: string,
    span: Span,
    newText: string,
    expectedSha256: string,
    offsets?: OffsetUnit,
  ): Result<SectionEdit>;

  /**
   * Replace the local targets of references. All or none are replaced.
   *
   * @param source - The document.
   * @param mapping - New targets by current target.
   * @param options - Which references to rewrite. By default only plain links.
   */
  rewriteReferences(
    source: string,
    mapping: Readonly<Record<string, string>>,
    options?: RewriteOptions,
  ): Result<Rewrite>;

  /**
   * {@link Lmd.editSection}, carrying the caller's block ids over the edit.
   *
   * @param ids - The caller's ids for `source`.
   */
  editTrackedSection(
    ids: BlockIdMap,
    source: string,
    sectionId: string,
    newText: string,
    expectedSha256: string,
    offsets?: OffsetUnit,
  ): Result<TrackedEdit<SectionEdit>>;

  /**
   * Replace the block that has a caller id, and carry all ids over the edit.
   *
   * @param ids - The caller's ids for `source`.
   * @param id - A key of `ids.blocks`.
   */
  editTrackedBlock(
    ids: BlockIdMap,
    source: string,
    id: string,
    newText: string,
    expectedSha256: string,
    offsets?: OffsetUnit,
  ): Result<TrackedEdit<SectionEdit>>;

  /**
   * {@link Lmd.rewriteReferences}, carrying the caller's block ids over the edit.
   *
   * @param ids - The caller's ids for `source`.
   */
  rewriteTrackedReferences(
    ids: BlockIdMap,
    source: string,
    mapping: Readonly<Record<string, string>>,
    options?: RewriteOptions,
  ): Result<TrackedEdit<Rewrite>>;

  /**
   * Split a revision into leaves.
   *
   * @remarks
   * In a record, JavaScript shows `1.0` as `1` and rounds large integers. Such a
   * leaf is refused by {@link Lmd.humanView} and {@link Lmd.agentView}.
   *
   * @param source - The document.
   * @param ids - An id for every block, including separators.
   */
  leaves(source: string, ids: BlockIdMap): Result<Leaf[]>;

  /**
   * Create a record leaf.
   *
   * @param id - The caller's id.
   * @param fields - The typed fields.
   */
  recordLeaf(id: string, fields: Readonly<Record<string, JsonValue>>): Leaf;

  /**
   * Join leaves into the Markdown document.
   *
   * @param leaves - All leaves in document order.
   * @throws If the content of a leaf does not match its hash.
   */
  humanView(leaves: readonly Leaf[]): string;

  /**
   * Emit the compact, editable view for an agent.
   *
   * @remarks
   * A view that stops at the budget ends with `!cut remaining=… cursor=…`. Pass the
   * cursor with the same input and filters to continue.
   *
   * @param input - The document with its ids, or its leaves.
   * @param options - Selection, budget and cursor.
   * @throws If the content of a leaf does not match its hash.
   */
  agentView(input: AgentViewInput, options?: AgentViewOptions): Result<string>;

  /**
   * Apply an edited agent view to the document it was made from.
   *
   * @param baseSource - The document.
   * @param ids - The ids that the view was made with.
   * @param editedView - The view with changed payloads.
   * @param offsets - Unit of the spans, `'utf8'` by default. Use `'utf16'` to slice strings.
   */
  fromAgentView(
    baseSource: string,
    ids: BlockIdMap,
    editedView: string,
    offsets?: OffsetUnit,
  ): Result<TrackedEdit<Rewrite>>;
}

/** Answers a resolver request in JSON, or null for a refusal. */
type Ask = (method: keyof Resolver, request: string) => string | null;

/** The WASM exports that {@link createLmd} needs. Structured values are JSON. */
export interface LmdBindings {
  lmd_scan(source: string, offsets: string): string;
  lmd_lint(source: string, offsets: string): string;
  lmd_component_manifest(source: string, offsets: string): string;
  lmd_expand(source: string, options: string, ask: Ask): string;
  lmd_render_html(source: string, options: string, ask?: Ask): string;
  lmd_check_citations(source: string, offsets: string, ask: Ask): string;
  lmd_cite(address: string, targetSource: string, span: string, offsets: string): string;
  lmd_akb_pin(address: string): string;
  lmd_lookup_subject(records: string, subject: string, scope: string): string;
  lmd_map(docs: string, tokenBudget: number): string;
  lmd_reader_map(docs: string, tokenBudget: number, ask: Ask): string;
  lmd_graph(docs: string, offsets: string): string;
  lmd_reader_graph(docs: string, ask: Ask): string;
  lmd_read(docs: string, address: string): string | undefined;
  lmd_edit_section(
    source: string,
    id: string,
    newText: string,
    sha256: string,
    ids: string | undefined,
    offsets: string,
  ): string;
  lmd_edit_block(
    source: string,
    id: string,
    newText: string,
    sha256: string,
    ids: string | undefined,
    offsets: string,
  ): string;
  lmd_edit_block_at(
    source: string,
    span: string,
    newText: string,
    sha256: string,
    offsets: string,
  ): string;
  lmd_rewrite_references(
    source: string,
    input: string,
    ids: string | undefined,
    offsets: string,
  ): string;
  lmd_leaves(source: string, ids: string): string;
  lmd_record_leaf(id: string, fields: string): string;
  lmd_human_view(leaves: string): string;
  lmd_agent_view(input: string, options: string): string;
  lmd_from_agent_view(source: string, ids: string, view: string, offsets: string): string;
}

/**
 * Convert a UTF-8 span of `text` to UTF-16, to slice `text` with it.
 *
 * @param text - The exact text that the span indexes.
 * @param span - A span in UTF-8 bytes.
 */
export function utf16Span(text: string, span: Span): Span {
  const bytes = new TextEncoder().encode(text);
  const decoder = new TextDecoder('utf-8', { ignoreBOM: true });
  const start = decoder.decode(bytes.subarray(0, span.start)).length;
  return { start, end: start + decoder.decode(bytes.subarray(span.start, span.end)).length };
}

function answer(resolver: Resolver, method: keyof Resolver, request: ResolverRequest): unknown {
  if (method === 'resolve') return resolver.resolve(request);
  if (method === 'resolveDigest' && resolver.resolveDigest) return resolver.resolveDigest(request);
  const target = resolver.resolveCitation?.(request);
  return method === 'resolveDigest' && target ? { ...target, kind: 'document' } : target;
}

/**
 * Build the typed functions over a set of bindings.
 *
 * @param bindings - Returns the bindings, or throws if they are not loaded yet.
 * @returns Functions that do not depend on `this`.
 *
 * @internal
 */
export function createLmd(bindings: () => LmdBindings): Lmd {
  // The bindings throw strings. Callers get an Error.
  const call = <T>(run: (wasm: LmdBindings) => T): T => {
    try {
      return run(bindings());
    } catch (error) {
      throw error instanceof Error ? error : new Error(`lmd: ${String(error)}`);
    }
  };
  const query = <T>(run: (wasm: LmdBindings) => string): T => JSON.parse(call(run)) as T;

  // Refuse everything after the host's first error, then rethrow that error.
  const hosted = (resolver: Resolver, run: (wasm: LmdBindings, ask: Ask) => string): string => {
    const failures: unknown[] = [];
    const ask: Ask = (method, request) => {
      if (failures.length) return null;
      try {
        const value = answer(resolver, method, JSON.parse(request) as ResolverRequest);
        if (value instanceof Promise) {
          value.catch(() => {});
          throw new TypeError(`lmd: ${method}() must be synchronous`);
        }
        return value == null ? null : JSON.stringify(value);
      } catch (error) {
        failures.push(error);
        return null;
      }
    };
    const output = call((wasm) => run(wasm, ask));
    if (failures.length) throw failures[0];
    return output;
  };

  // Diagnostics name withheld references. They never become part of the result.
  const deliver = <T>(output: string, { onDiagnostics }: DiagnosticsOptions): T => {
    const { result, diagnostics } = JSON.parse(output) as { result: T; diagnostics: Diagnostic[] };
    onDiagnostics?.(diagnostics);
    return result;
  };

  // Budgets are u32 in WASM, to which Infinity and negatives would wrap.
  const u32 = (value: number) => Math.min(Math.max(value, 0), 0xffff_ffff);

  const rewrite = <T>(
    source: string,
    mapping: Readonly<Record<string, string>>,
    { kind = 'link', scheme = null, offsets = 'utf8' }: RewriteOptions,
    ids?: BlockIdMap,
  ) =>
    query<T>((wasm) =>
      wasm.lmd_rewrite_references(
        source,
        JSON.stringify({ mapping, kind, scheme }),
        ids && JSON.stringify(ids),
        offsets,
      ),
    );

  return {
    scan: (source, offsets = 'utf8') => query((wasm) => wasm.lmd_scan(source, offsets)),
    lint: (source, offsets = 'utf8') => query((wasm) => wasm.lmd_lint(source, offsets)),
    componentManifest: (source, offsets = 'utf8') =>
      query((wasm) => wasm.lmd_component_manifest(source, offsets)),
    expand: (source, resolver, { onDiagnostics, ...limits } = {}) =>
      deliver(
        hosted(resolver, (wasm, ask) => wasm.lmd_expand(source, JSON.stringify(limits), ask)),
        { onDiagnostics },
      ),
    renderHtml: (source, { resolver, onDiagnostics, ...settings } = {}) => {
      const options = JSON.stringify(settings);
      return deliver(
        resolver
          ? hosted(resolver, (wasm, ask) => wasm.lmd_render_html(source, options, ask))
          : call((wasm) => wasm.lmd_render_html(source, options)),
        { onDiagnostics },
      );
    },
    checkCitations: (source, resolver, offsets = 'utf8') =>
      JSON.parse(
        hosted(resolver, (wasm, ask) => wasm.lmd_check_citations(source, offsets, ask)),
      ) as CheckedCitation[],
    cite: (address, targetSource, span, offsets = 'utf8') =>
      call((wasm) => wasm.lmd_cite(address, targetSource, JSON.stringify(span), offsets)),
    akbPin: (address) => query((wasm) => wasm.lmd_akb_pin(address)),
    lookupSubject: (records, subject, scope) =>
      query((wasm) => wasm.lmd_lookup_subject(JSON.stringify(records), subject, scope)),
    map: (docs, tokenBudget) =>
      call((wasm) => wasm.lmd_map(JSON.stringify(docs), u32(tokenBudget))),
    readerMap: (docs, tokenBudget, resolver, options = {}) =>
      deliver(
        hosted(resolver, (wasm, ask) =>
          wasm.lmd_reader_map(JSON.stringify(docs), u32(tokenBudget), ask),
        ),
        options,
      ),
    graph: (docs, offsets = 'utf8') =>
      query((wasm) => wasm.lmd_graph(JSON.stringify(docs), offsets)),
    readerGraph: (docs, resolver) =>
      JSON.parse(
        hosted(resolver, (wasm, ask) => wasm.lmd_reader_graph(JSON.stringify(docs), ask)),
      ) as LinkGraph,
    read: (docs, address) => call((wasm) => wasm.lmd_read(JSON.stringify(docs), address)) ?? null,
    editSection: (source, id, newText, sha256, offsets = 'utf8') =>
      query((wasm) => wasm.lmd_edit_section(source, id, newText, sha256, undefined, offsets)),
    editBlock: (source, id, newText, sha256, offsets = 'utf8') =>
      query((wasm) => wasm.lmd_edit_block(source, id, newText, sha256, undefined, offsets)),
    editBlockAt: (source, span, newText, sha256, offsets = 'utf8') =>
      query((wasm) =>
        wasm.lmd_edit_block_at(source, JSON.stringify(span), newText, sha256, offsets),
      ),
    rewriteReferences: (source, mapping, options = {}) => rewrite(source, mapping, options),
    editTrackedSection: (ids, source, id, newText, sha256, offsets = 'utf8') =>
      query((wasm) =>
        wasm.lmd_edit_section(source, id, newText, sha256, JSON.stringify(ids), offsets),
      ),
    editTrackedBlock: (ids, source, id, newText, sha256, offsets = 'utf8') =>
      query((wasm) =>
        wasm.lmd_edit_block(source, id, newText, sha256, JSON.stringify(ids), offsets),
      ),
    rewriteTrackedReferences: (ids, source, mapping, options = {}) =>
      rewrite(source, mapping, options, ids),
    leaves: (source, ids) => query((wasm) => wasm.lmd_leaves(source, JSON.stringify(ids))),
    recordLeaf: (id, fields) => query((wasm) => wasm.lmd_record_leaf(id, JSON.stringify(fields))),
    humanView: (leaves) => call((wasm) => wasm.lmd_human_view(JSON.stringify(leaves))),
    agentView: (input, options = {}) =>
      query((wasm) => wasm.lmd_agent_view(JSON.stringify(input), JSON.stringify(options))),
    fromAgentView: (baseSource, ids, editedView, offsets = 'utf8') =>
      query((wasm) =>
        wasm.lmd_from_agent_view(baseSource, JSON.stringify(ids), editedView, offsets),
      ),
  };
}
