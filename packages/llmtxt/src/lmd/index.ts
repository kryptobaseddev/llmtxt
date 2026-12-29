/**
 * Linked Markdown v1: scanning, linting, embed expansion, safe HTML rendering,
 * corpus maps and link graphs.
 *
 * All logic lives in `crates/llmtxt-core/src/lmd` (Rust/WASM). This module only
 * adds types and passes JSON across the boundary.
 *
 * @remarks
 * Every {@link Span} is in UTF-8 bytes unless `'utf16'` is passed to
 * {@link scan} or {@link lint}. Line numbers start at 1.
 *
 * @module lmd
 */
import * as wasmModule from '../../wasm/llmtxt_core.js';

// ── Types ───────────────────────────────────────────────────────

/**
 * Unit of the offsets in a {@link Span}. `'utf16'` offsets index JavaScript
 * strings, so `source.slice(span.start, span.end)` returns the spanned text.
 */
export type OffsetUnit = 'utf8' | 'utf16';

/** A half-open range of offsets into the source. */
export interface Span {
  /** Offset of the first unit. */
  start: number;
  /** Offset just past the last unit. */
  end: number;
}

/** A section. Together, the section spans cover the entire source. */
export interface Section {
  /** Stable identifier, for example `h-plan`. The preamble is `s0`. */
  id: string;
  /** Heading text, or an empty string for the preamble. */
  title: string;
  /** The section, including its heading line and trailing newline. */
  span: Span;
}

/** A Markdown heading. */
export interface Heading {
  /** Heading text. */
  title: string;
  /** Heading level, from 1 to 6. */
  level: number;
  /** Identifier of the enclosing {@link Section}. */
  sectionId: string;
  /** Range of the heading. */
  span: Span;
  /** Line of the heading. */
  line: number;
}

/** Syntax that produced a reference. */
export type ReferenceKind = 'link' | 'embed' | 'relation' | 'mention' | 'tag';

/** A wikilink, embed, typed relation, mention or tag. */
export interface Reference {
  /** Syntax that produced the reference. */
  kind: ReferenceKind;
  /** Includes any scheme and revision, or the leading `@` or `#`. */
  address: string;
  /** Scheme before the colon, for example `memory`. */
  scheme: string | null;
  /** Local target without the scheme, revision or prefix. */
  target: string;
  /** Pinned revision after `@`. */
  revision: string | null;
  /** Heading or section, or a block id including its leading caret. */
  fragment: string | null;
  /** Display label of a link or relation. */
  label: string | null;
  /** Requested view of an embed, as written. */
  view: string | null;
  /** Name of a typed relation, for example `supersedes`. */
  relation: string | null;
  /** The whole reference, including its markers. */
  span: Span;
  /** Line of the reference. */
  line: number;
}

/** An addressable block marked with `^id`. */
export interface BlockId {
  /** Identifier without the caret. */
  id: string;
  /** The marker, including its caret. */
  span: Span;
  /** The addressed text, without the marker. */
  block: Span;
  /** Line of the marker. */
  line: number;
}

/** A `:::name` fence, a `CleoQuery` element or a `cleo-html` page. */
export interface Component {
  /** Component name. */
  name: string;
  /** Attributes by name. */
  attributes: Record<string, string>;
  /** Index of the enclosing component in {@link LmdDoc.components}. */
  parent: number | null;
  /** The whole component. */
  span: Span;
  /** Its content, without the fences. */
  body: Span;
  /** Line of the opening fence. */
  line: number;
}

/** Structure of one document, as returned by {@link scan}. */
export interface LmdDoc {
  /** The YAML frontmatter, if there is any. */
  frontmatter: Span | null;
  /** Sections in source order. */
  sections: Section[];
  /** Headings in source order. */
  headings: Heading[];
  /** References in source order. */
  references: Reference[];
  /** Block identifiers in source order. */
  blockIds: BlockId[];
  /** Components in the order of their opening fences. */
  components: Component[];
  /** The first paragraph, if there is one. */
  firstParagraph: Span | null;
}

/** Reason for a {@link Diagnostic}. */
export type DiagnosticCode =
  | 'missing'
  | 'unsafeUrl'
  | 'cycle'
  | 'depthLimit'
  | 'embedLimit'
  | 'byteLimit'
  | 'unknownView'
  | 'zeroWidth'
  | 'bidiControl'
  | 'unexpectedBom';

/** A problem found in a document. */
export interface Diagnostic {
  /** Reason for the diagnostic. */
  code: DiagnosticCode;
  /** Canonical address of the expanded document it occurred in, if not the input. */
  address: string | null;
  /** Location in the input, or in the selected part of the document at `address`. */
  span: Span;
  /** Line of the problem. */
  line: number;
}

/** A document supplied by the host. */
export interface ResolvedDocument {
  /** The entire authorized document, not only the referenced fragment. */
  text: string;
  /** Canonical address, used to detect cycles. */
  address: string;
  /** Content hash to record in {@link Expanded.sources}. */
  hash: string;
}

/**
 * Documents by {@link Reference.address}. Use `null` for a document that does
 * not exist or that the reader may not see. Leave out what was not fetched yet.
 */
export type ResolvedDocuments = Record<string, ResolvedDocument | null>;

/** How an embed shows its document. */
export type View = 'full' | 'outline' | 'summary' | 'card';

/** Options for {@link expand}. */
export interface ExpandOptions {
  /** Documents fetched so far. */
  resolved?: ResolvedDocuments;
  /** Maximum nesting of embeds, from 0 to 255. Defaults to 3. */
  maxDepth?: number;
  /** Maximum size of the expansion in UTF-8 bytes. Defaults to 5 MiB. */
  maxBytes?: number;
  /** View for embeds that do not name one. Defaults to `'full'`. */
  defaultView?: View;
}

/** A document that contributed to an expansion. */
export interface Source {
  /** Canonical address. */
  address: string;
  /** Content hash supplied by the host. */
  hash: string;
}

/** Result of {@link expand}. */
export interface Expanded {
  /** The text, in which unresolved embeds remain as written. */
  text: string;
  /** Embeds that were not expanded. */
  diagnostics: Diagnostic[];
  /** Unique documents used, in order of first use. */
  sources: Source[];
  /** Sorted addresses that were needed but are not in `resolved`. */
  missing: string[];
}

/** Options for {@link renderHtml}. */
export interface RenderOptions {
  /**
   * Documents fetched so far. Embeds are expanded with the default limits, and
   * unavailable references are marked. When omitted, references are not checked
   * and embeds are left for the host to load.
   */
  resolved?: ResolvedDocuments;
  /** URL that loads an embed on reveal. `{ref}` becomes the encoded address. */
  embedUrlTemplate?: string;
  /** HTTP(S) URL against which relative links and images are resolved. */
  baseUrl?: string;
  /**
   * Maximum size of the source, and of its expansion, in UTF-8 bytes. A larger
   * source returns empty HTML and a `byteLimit` diagnostic. Defaults to 5 MiB.
   */
  maxBytes?: number;
  /** Whether to fill {@link Rendered.toc}. Defaults to `false`. */
  toc?: boolean;
}

/** An entry of the table of contents. */
export interface TocEntry {
  /** Heading level, from 1 to 6. */
  level: number;
  /** HTML id of the heading. */
  id: string;
  /** Heading as plain text. Escape it before inserting it into HTML. */
  title: string;
}

/** Result of {@link renderHtml}. */
export interface Rendered {
  /** HTML fragment with all document HTML escaped. */
  html: string;
  /** Headings in document order, if requested. */
  toc: TocEntry[];
  /** Hidden characters, unsafe URLs, exceeded limits and unresolved references. */
  diagnostics: Diagnostic[];
  /** The frontmatter of the input in UTF-8 bytes. It is not in the HTML. */
  frontmatter: Span | null;
  /** Title from the frontmatter or first heading. Escape it before inserting it into HTML. */
  title: string | null;
  /** Summary from the frontmatter. Escape it before inserting it into HTML. */
  summary: string | null;
  /** Sorted addresses that were needed but are not in `resolved`, if given. */
  missing: string[];
}

/** A document of a corpus, as a pair of unique address and source. */
export type CorpusDocument = readonly [address: string, source: string];

/** One occurrence of a reference in a corpus. */
export interface Edge {
  /** Address of the document containing the reference. */
  from: string;
  /** Address of the target, including any scheme and revision. */
  to: string;
  /** Syntax that produced the reference. */
  kind: ReferenceKind;
  /** Name of a typed relation. */
  relation: string | null;
  /** Referenced heading, section or block. */
  fragment: string | null;
  /** Location in the `from` document, in UTF-8 bytes. */
  span: Span;
}

/** Result of {@link graph}. */
export interface LinkGraph {
  /** One edge for each reference. */
  edges: Edge[];
  /** Sorted addresses of the referring documents, by target. */
  backlinks: Record<string, string[]>;
  /** Sorted targets that are not in the corpus, including fragments. */
  dangling: string[];
}

// ── Functions ───────────────────────────────────────────────────

/** Call a binding, turning the string it throws into an `Error`. */
function call(run: () => string): string {
  try {
    return run();
  } catch (error) {
    throw error instanceof Error ? error : new Error(`lmd: ${String(error)}`);
  }
}

/**
 * Scan a document for its sections, headings, references, block ids and
 * components.
 *
 * @param source - The document.
 * @param offsets - Unit of the returned spans. Use `'utf16'` to slice `source`.
 * @returns The structure of the document.
 */
export function scan(source: string, offsets: OffsetUnit = 'utf8'): LmdDoc {
  return JSON.parse(call(() => wasmModule.lmd_scan(source, offsets))) as LmdDoc;
}

/**
 * Report zero-width characters, bidirectional controls and misplaced byte
 * order marks.
 *
 * @param source - The document.
 * @param offsets - Unit of the returned spans.
 * @returns The hidden characters in source order.
 */
export function lint(source: string, offsets: OffsetUnit = 'utf8'): Diagnostic[] {
  return JSON.parse(call(() => wasmModule.lmd_lint(source, offsets))) as Diagnostic[];
}

/**
 * Replace embeds with the documents they refer to.
 *
 * @remarks
 * Fetch the documents in `missing`, add them to `resolved` (`null` if
 * unavailable) and call again until `missing` is empty. Newly supplied
 * documents can contain further embeds.
 *
 * @param source - The document.
 * @param options - Fetched documents and limits.
 * @returns The expanded text with its sources and unresolved embeds.
 * @throws If an option is out of range.
 */
export function expand(source: string, options: ExpandOptions = {}): Expanded {
  const input = JSON.stringify(options);
  return JSON.parse(call(() => wasmModule.lmd_expand(source, input))) as Expanded;
}

/**
 * Render a document as a safe HTML fragment.
 *
 * @remarks
 * With `resolved`, use the same loop as for {@link expand}. Start with an empty
 * object to learn what is needed. Links, mentions and tags are looked up too,
 * so that unavailable ones can be marked. Always supply whole documents,
 * because an embed may use the same address as a link.
 *
 * @param source - The document.
 * @param options - Fetched documents and URL settings.
 * @returns The HTML with metadata and diagnostics.
 */
export function renderHtml(source: string, options: RenderOptions = {}): Rendered {
  const input = JSON.stringify(options);
  return JSON.parse(call(() => wasmModule.lmd_render_html(source, input))) as Rendered;
}

/**
 * List the documents and sections of a corpus with their size, hash and link
 * counts, one tab-separated row each.
 *
 * @param docs - The corpus.
 * @param tokenBudget - Maximum size, at four UTF-8 bytes per token.
 * @returns As many whole rows as fit in the budget.
 */
export function map(docs: readonly CorpusDocument[], tokenBudget: number): string {
  // The binding takes a u32, to which Infinity and negatives would wrap.
  const budget = Math.min(Math.max(tokenBudget, 0), 0xffff_ffff);
  return call(() => wasmModule.lmd_map(JSON.stringify(docs), budget));
}

/**
 * Build the link graph of a corpus.
 *
 * @param docs - The corpus.
 * @returns Edges, backlinks and dangling targets.
 */
export function graph(docs: readonly CorpusDocument[]): LinkGraph {
  return JSON.parse(call(() => wasmModule.lmd_graph(JSON.stringify(docs)))) as LinkGraph;
}
