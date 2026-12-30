/**
 * Types of Linked Markdown, shared by the Node and web entries.
 *
 * @module lmd/types
 */
// Used by the documentation links below.
import type { Lmd, utf16Span } from './api.js';

/**
 * Unit of the offsets in a {@link Span}. `'utf16'` offsets index JavaScript
 * strings, so `source.slice(span.start, span.end)` returns the spanned text.
 */
export type OffsetUnit = 'utf8' | 'utf16';

/**
 * A half-open range of offsets. Each function that returns spans says which
 * text they index. They count UTF-8 bytes unless it was asked for `'utf16'`.
 */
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
  /** SHA-256 of its UTF-8 bytes, for {@link Lmd.editSection}. */
  sha256: string;
  /** Heading text, or an empty string for the preamble. */
  title: string;
  /** The section, including its heading line and trailing newline. */
  span: Span;
}

/** Syntax of a top-level {@link Block}. */
export type BlockKind =
  | 'paragraph'
  | 'heading'
  | 'list'
  | 'table'
  | 'frontmatter'
  | 'codeFence'
  | 'component'
  | 'cleo-html'
  | 'thematicBreak'
  | 'blockQuote'
  | 'htmlBlock'
  | 'other';

/** A top-level block. Together, the block spans cover the entire source. */
export interface Block {
  /** `b-` and the hash, with `~2` and so on for identical copies. */
  id: string;
  /** Syntax of the block. */
  kind: BlockKind;
  /** The block, including its line endings. */
  span: Span;
  /** SHA-256 of its UTF-8 bytes, for the edit functions. */
  sha256: string;
}

/** A fenced code block. */
export interface Fence {
  /** The whole fence. */
  span: Span;
  /** The opening line, including its info string and line ending. */
  opening: Span;
  /** The code. */
  body: Span;
  /** The closing line, or null if the fence is never closed. */
  closing: Span | null;
}

/** A Markdown heading. */
export interface Heading {
  /** Heading text. */
  title: string;
  /** Heading level, from 1 to 6. */
  level: number;
  /** Identifier of the enclosing {@link Section}. */
  sectionId: string;
  /** The opening hashes or the Setext underline. */
  markerSpan: Span;
  /** The title. */
  textSpan: Span;
  /** Range of the heading. */
  span: Span;
  /** Line of the heading. */
  line: number;
}

/** Syntax that produced a reference. */
export type ReferenceKind = 'link' | 'embed' | 'relation' | 'mention' | 'tag';

/** The `~start:end:sha256` suffix of a checked citation. */
export interface Passage {
  /** The cited range in the target. Always UTF-8 bytes. */
  bytes: Span;
  /** SHA-256 of the cited bytes. */
  sha256: string;
  /** The suffix in the citing document. */
  span: Span;
  /** The start offset in the citing document. */
  startSpan: Span;
  /** The end offset in the citing document. */
  endSpan: Span;
  /** The hash in the citing document. */
  sha256Span: Span;
}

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
  /** Cited passage. Left out for an ordinary reference. */
  passage?: Passage;
  /** Heading or section, or a block id including its leading caret. */
  fragment: string | null;
  /** Display label of a link or relation. */
  label: string | null;
  /** Requested view of an embed, as written. */
  view: string | null;
  /** Name of a typed relation, for example `supersedes`. */
  relation: string | null;
  /** Range of {@link Reference.target}. */
  targetSpan: Span;
  /** Range of {@link Reference.fragment}. */
  fragmentSpan: Span | null;
  /** Range of {@link Reference.revision}. */
  revisionSpan: Span | null;
  /** Range of {@link Reference.label}. */
  labelSpan: Span | null;
  /** Range of {@link Reference.view}. */
  viewSpan: Span | null;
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
  /** The opening line. */
  opening: Span;
  /** Its content, without the fences. */
  body: Span;
  /** The closing line, or null if there is none. */
  closing: Span | null;
  /** Line of the opening fence. */
  line: number;
}

/** Structure of one document, as returned by {@link Lmd.scan}. */
export interface LmdDoc {
  /** The YAML frontmatter, if there is any. */
  frontmatter: Span | null;
  /** Sections in source order. */
  sections: Section[];
  /** Top-level blocks in source order. */
  blocks: Block[];
  /** Fenced code blocks in source order. */
  fences: Fence[];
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
  | 'passageNotFound'
  | 'digestMismatch'
  | 'duplicateBlockId'
  | 'resolutionLimit'
  | 'unsafeUrl'
  | 'cycle'
  | 'depthLimit'
  | 'embedLimit'
  | 'byteLimit'
  | 'unknownView'
  | 'zeroWidth'
  | 'bidiControl'
  | 'unexpectedBom';

/**
 * A problem found in a document. It can name a withheld reference, so show
 * diagnostics only to someone who may edit the document.
 */
export interface Diagnostic {
  /** Reason for the diagnostic. */
  code: DiagnosticCode;
  /** Canonical address of the embedded document it occurred in, if not the input. */
  address: string | null;
  /** Location in the input, or in the selected part of the document at `address`. */
  span: Span;
  /** Line of the problem. */
  line: number;
}

/** Limit that made a result incomplete. */
export type LimitCode = 'resolutionLimit' | 'depthLimit' | 'byteLimit' | 'embedLimit';

/** The reference that a {@link Resolver} has to look up. */
export type ResolverRequest = Pick<
  Reference,
  'kind' | 'address' | 'scheme' | 'target' | 'revision' | 'fragment' | 'view' | 'relation'
>;

/** A document supplied by the host. */
export interface ResolvedDocument {
  /** The entire authorized document, not only the referenced fragment. */
  text: string;
  /** Canonical address, the same for every alias of the document. */
  address: string;
  /** Content hash. It is compared between the two checks and never delivered. */
  hash: string;
}

/** Standing of a pinned revision. */
export type RevisionState =
  | { kind: 'current' }
  | { kind: 'changed' }
  | { kind: 'replaced'; successor: string };

/** The pinned revision that the host served for a citation. */
export interface CitationTarget {
  /** Canonical address, the same as in {@link ResolvedDocument.address}. */
  address: string;
  /** The revision actually served. */
  revision: string;
  /** The entire text of that revision. */
  text: string;
  /** Standing of that revision. */
  state: RevisionState;
}

/** The record behind a `ref:id@digest` pin. Choose the kind from its type. */
export type DigestTarget =
  | ({ kind: 'document' } & CitationTarget)
  | {
      kind: 'section';
      /** Canonical address, the same as on other routes to the section. */
      address: string;
      /** The section id in the pinned object. */
      id: string;
      /** The section text in the pinned object. */
      text: string;
      /** The title. Leave it out if the object has none. Null is refused. */
      title?: string;
      /** Standing of the section. */
      state: RevisionState;
    };

/**
 * The host's access check and store. Return `null` for a target that does not
 * exist and for one that this reader may not see.
 *
 * @remarks
 * The methods are synchronous. The engine calls them for every occurrence and
 * again before it delivers an inclusion, so that access revoked in between is
 * honoured. Decide access on every call. Answers prepared in advance are only
 * as recent as the moment they were prepared.
 *
 * Expansion, resolver-backed rendering, reader maps and reader graphs allow
 * 256 embed attempts and 1,024 resolver calls per try, including misses and
 * delivery checks. Access changes can trigger up to four tries in total
 * (4,096 calls). Citation checking has a separate limit of 1,024 calls.
 *
 * If a method throws, the whole operation fails with that error.
 */
export interface Resolver {
  /** Look up an ordinary reference. */
  resolve(reference: ResolverRequest): ResolvedDocument | null;
  /** Look up a pinned revision. Without this method, checked citations are missing. */
  resolveCitation?(reference: ResolverRequest): CitationTarget | null;
  /** Look up a digest pin. Defaults to the document from `resolveCitation`. */
  resolveDigest?(reference: ResolverRequest): DigestTarget | null;
}

/** Options for functions that keep editor-only details out of their result. */
export interface DiagnosticsOptions {
  /**
   * Receives the diagnostics, with spans in UTF-8 bytes of the input. Convert
   * them with {@link utf16Span}. For a non-null `address`, they are relative to
   * the selected part of that document.
   */
  onDiagnostics?: (diagnostics: Diagnostic[]) => void;
}

/** How an embed shows its document. */
export type View = 'full' | 'outline' | 'summary' | 'card';

/** Options for {@link Lmd.expand}. */
export interface ExpandOptions extends DiagnosticsOptions {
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
  /** SHA-256 of the text that this embed contributed. */
  hash: string;
}

/** Result of {@link Lmd.expand} and {@link Lmd.readerMap}, safe for the reader. */
export interface Expanded {
  /** The text. `…` stands for a withheld reference, `⟨incomplete⟩` for a limit. */
  text: string;
  /** The first limit that was reached. Left out if the text is complete. */
  incomplete?: LimitCode;
  /** Unique documents used, in order of first use. */
  sources: Source[];
}

/** Options for {@link Lmd.renderHtml}. */
export interface RenderOptions extends DiagnosticsOptions {
  /**
   * Checks every reference and includes the authorized embeds. Without it the
   * HTML shows all references unchecked, which is only for authors.
   */
  resolver?: Resolver;
  /** URL that loads an embed on reveal. `{ref}` becomes the encoded address. */
  embedUrlTemplate?: string;
  /** HTTP(S) URL against which relative links and images are resolved. */
  baseUrl?: string;
  /**
   * Maximum size of the source, and of its expansion, in UTF-8 bytes. A larger
   * source returns empty HTML and `byteLimit`. Defaults to 5 MiB.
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

/** Result of {@link Lmd.renderHtml}, safe for the reader if a resolver was given. */
export interface Rendered {
  /** HTML fragment with all document HTML escaped. */
  html: string;
  /** Headings in document order, if requested. */
  toc: TocEntry[];
  /** The first limit that was reached. Left out if the HTML is complete. */
  incomplete?: LimitCode;
  /**
   * The frontmatter, which is not in the HTML, in UTF-8 bytes of the input. With
   * a resolver, the bytes are those of the input after redaction.
   */
  frontmatter: Span | null;
  /** Title from the frontmatter or first heading. Escape it before inserting it into HTML. */
  title: string | null;
  /** Summary from the frontmatter. Escape it before inserting it into HTML. */
  summary: string | null;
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
  /** Location in the `from` document. */
  span: Span;
}

/** Result of {@link Lmd.graph}. */
export interface LinkGraph {
  /** One edge for each reference. */
  edges: Edge[];
  /** Sorted addresses of the referring documents, by target. */
  backlinks: Record<string, string[]>;
  /** Sorted targets that are not in the corpus, including fragments. */
  dangling: string[];
  /** Whether some references could not be checked within the limits. */
  truncated: boolean;
}

/** Outcome of checking one citation. */
export type CitationStatus =
  | { kind: 'current' }
  | { kind: 'changed' }
  | { kind: 'replaced'; successor: string }
  | { kind: 'missing' }
  | { kind: 'passageNotFound' }
  | { kind: 'digestMismatch' }
  | { kind: 'resolutionLimit' }
  | { kind: 'byteLimit' };

/** One citation, as returned by {@link Lmd.checkCitations}. For editors only. */
export interface CheckedCitation {
  /** Address as written. */
  address: string;
  /** The citation in the source. */
  span: Span;
  /** Outcome of the check. */
  status: CitationStatus;
  /** The verified passage, also from an outdated revision. */
  text: string | null;
}

/** Pin of a complete AKB address: a revision counter or a content digest. */
export type AkbPin = { kind: 'revision'; value: number } | { kind: 'digest'; value: string };

/** A candidate for {@link Lmd.lookupSubject}. */
export interface SubjectRecord {
  /** Subject, compared exactly. */
  subject: string;
  /** Scope, compared exactly. */
  scope: string;
  /** Address of this particular revision. */
  address: string;
  /** The revision itself. */
  target: CitationTarget;
}

/** Result of {@link Lmd.lookupSubject}. */
export type SubjectLookup =
  | { kind: 'missing' }
  | { kind: 'found'; address: string; revision: string; text: string }
  | { kind: 'conflict'; addresses: string[] };

/** Why an edit or a view was refused. Nothing was changed. */
export type EditConflict =
  | { kind: 'unknownSection' }
  | { kind: 'unknownBlock' }
  | { kind: 'invalidView' }
  | { kind: 'budgetTooSmall' }
  | { kind: 'baseMismatch'; currentSha256: string }
  | { kind: 'invalidIdentity'; id: string }
  | { kind: 'missingSectionNewline' }
  | { kind: 'invalidTarget'; span: Span }
  | { kind: 'ambiguous'; ids: string[] }
  | { kind: 'hashMismatch'; currentSha256: string };

/** A value, or the conflict that prevented it. */
export type Result<T> = { ok: true; value: T } | { ok: false; conflict: EditConflict };

/** A replaced section or block. */
export interface SectionEdit {
  /** The edited document. */
  source: string;
  /** The replaced range of the original document. */
  oldSpan: Span;
  /** The new text in the edited document. */
  newSpan: Span;
}

/** One replacement of a {@link Rewrite}. */
export interface SpanChange {
  /** Range of the original document. */
  oldSpan: Span;
  /** Range of the edited document. */
  newSpan: Span;
}

/** Several replacements, made at once. */
export interface Rewrite {
  /** The edited document. */
  source: string;
  /** The replacements in source order. */
  changes: SpanChange[];
}

/** Position and content of a block in one revision. */
export interface BlockAnchor {
  /** Always UTF-8 bytes. Take it from a `'utf8'` scan. */
  span: Span;
  /** SHA-256 of the block. */
  sha256: string;
}

/** The caller's own block ids for one revision. It may cover only some blocks. */
export interface BlockIdMap {
  /** SHA-256 of the whole source. */
  baseSha256: string;
  /** Anchors by caller id. */
  blocks: Record<string, BlockAnchor>;
}

/** An edit that carried the caller's ids to the new revision. */
export type TrackedEdit<T> = T & {
  /** The map for the edited document. Its spans are always UTF-8 bytes. */
  preserved: BlockIdMap;
  /** Ids whose blocks are gone. */
  deleted: string[];
};

/** Components and references of a page, with nothing resolved or executed. */
export interface ComponentManifest {
  /** Components in the order of their opening fences. */
  components: Component[];
  /** All references in source order. */
  unresolvedReferences: Reference[];
  /** SHA-256 and size in bytes of the source. */
  provenance: { sha256: string; bytes: number };
}

/** A value that JSON can represent. */
export type JsonValue =
  | string
  | number
  | boolean
  | null
  | JsonValue[]
  | { [key: string]: JsonValue };

/** Content of a {@link Leaf}: exact Markdown, or the fields of a record. */
export type LeafContent =
  | { kind: 'heading' | 'prose' | 'code' | 'table' | 'list'; value: string }
  | { kind: 'record'; value: Record<string, JsonValue> };

/** An independently addressed part of a document. */
export type Leaf = LeafContent & {
  /** The caller's id. */
  id: string;
  /** SHA-256 of its Markdown. */
  sha256: string;
  /** Addresses that it refers to, with pins and fragments. */
  outgoing: string[];
};

/**
 * Input of {@link Lmd.agentView}. Prefer the source: JavaScript turns `1.0` into
 * `1` and rounds large integers, and a leaf changed that way is refused.
 */
export type AgentViewInput = { source: string; ids: BlockIdMap } | { leaves: readonly Leaf[] };

/** Options for {@link Lmd.agentView}. */
export interface AgentViewOptions {
  /** Only these leaves. */
  leafIds?: readonly string[];
  /** Only the leaves of this section. */
  section?: string;
  /** Where to resume, from the `!cut` line of the previous view. */
  cursor?: number;
  /** Maximum size in UTF-8 bytes. */
  maxBytes?: number;
  /** Maximum size at four UTF-8 bytes per token. */
  maxTokens?: number;
}

/** Options for {@link Lmd.rewriteReferences}. */
export interface RewriteOptions {
  /** Syntax to rewrite. Defaults to `'link'`. */
  kind?: ReferenceKind;
  /** Scheme to rewrite. By default only references without a scheme. */
  scheme?: string | null;
  /** Unit of the returned spans, `'utf8'` by default. */
  offsets?: OffsetUnit;
}
