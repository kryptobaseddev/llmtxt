# Linked Markdown v1

Import `llmtxt_core::lmd`. The scanner borrows the original UTF-8 text. A `Span` is a half-open `Range<usize>` in **bytes**. Lines start at 1. Slice with `&source[node.span.clone()]`. If you apply several edits, apply them in descending order of their start offsets.

## Public functions

```rust
pub fn scan(source: &str) -> LmdDoc<'_>
pub fn scan_utf16(source: &str) -> LmdDoc<'_>
pub fn edit_section(source: &str, section_id: &str, new_text: &str, expected_sha256: &str)
    -> Result<SectionEdit, EditConflict>
pub fn edit_block(source: &str, block_id: &str, new_text: &str, expected_sha256: &str)
    -> Result<SectionEdit, EditConflict>
pub fn edit_block_at(source: &str, span: Span, new_text: &str, expected_sha256: &str)
    -> Result<SectionEdit, EditConflict>
pub fn rewrite_references_in<K: Borrow<str> + Ord, V: AsRef<str>>(
    source: &str, kind: ReferenceKind, scheme: Option<&str>, mapping: &BTreeMap<K, V>
) -> Result<Rewrite, EditConflict>
pub fn rewrite_references<K: Borrow<str> + Ord, V: AsRef<str>>(
    source: &str, mapping: &BTreeMap<K, V>
) -> Result<Rewrite, EditConflict>
pub fn component_manifest(source: &str) -> ComponentManifest<'_>
pub fn cite(address: &str, target_source: &str, bytes: Span) -> Result<String, CiteError>
pub fn check_citations<'a>(source: &'a str, resolver: &'a dyn Resolver)
    -> impl Iterator<Item = CheckedCitation<'a>>
pub fn lookup_subject<'a>(records: &[SubjectRecord<'a>], subject: &str, scope: &str)
    -> SubjectLookup<'a>
pub fn lint(source: &str) -> Vec<Diagnostic>
pub fn expand(source: &str, resolver: &dyn Resolver, options: ExpandOptions) -> Expanded
pub fn render_html(source: &str, options: RenderOptions<'_>) -> Rendered
pub fn graph<'a>(docs: &[(&'a str, &'a str)]) -> LinkGraph<'a>
pub fn reader_graph<'a>(docs: &[(&'a str, &'a str)], resolver: &dyn Resolver) -> LinkGraph<'a>
pub fn map(docs: &[(&str, &str)], token_budget: usize) -> String
pub fn reader_map(docs: &[(&str, &str)], token_budget: usize, resolver: &dyn Resolver) -> Expanded
pub fn read<'a>(docs: &[(&str, &'a str)], address: &str) -> Option<&'a str>
```

`scan` returns `frontmatter`, `sections`, `blocks`, `fences`, `headings`, `references`, `block_ids`, `components` and `first_paragraph`. Sections and top-level blocks each partition the entire source. CLEO splits on LF alone, at every literal `## ` line, even inside code. Lone CR stays in the section title used for slugging. Markdown and diagnostic line numbers still recognize lone CR. A preamble has ID `s0`. Headings such as `## Plan` yield `h-plan`, then `h-plan~2` on repetition. Each section keeps its trailing newline.

`lint` reports hidden controls and noninitial BOMs. Each `Diagnostic` carries `code`, `span`, `line` and an optional enclosing document `address`.

## Editing

`scan_utf16` reports every span in UTF-16 code units for JavaScript `source.slice(start, end)`. All other Rust functions use UTF-8 byte offsets. In particular, section and block edits, reference rewrites, manifests and diagnostics (including HTML and expansion diagnostics) accept and return byte spans only. Convert those spans against the corresponding original or edited string before slicing in JavaScript. Both scans preserve the original text, including BOM, tabs, combining marks, CRLF, CR and LF. Each line ending counts once. Both modes compute lowercase SHA-256 over the **original UTF-8 bytes** of each section and block.

Top-level blocks include paragraphs, headings, lists, tables, block quotes, thematic breaks, frontmatter, HTML, fenced code, components and `cleo-html`. A list or quote owns its children. The `other` kind covers unclassified content such as indented code, standalone separators, a BOM and blank lines. Concatenating all block slices reconstructs the input exactly.

The block ID is `b-` followed by its full SHA-256. Repeated identical blocks receive `~2`, `~3` and so on in document order. Moving a unique block or editing a different block preserves its ID. Editing its own bytes changes its ID. Inserting or removing an identical earlier copy can change the suffix. These generated IDs are separate from authored `^id` markers in `block_ids`.

* A heading has `marker_span` for the opening hashes or Setext underline and `text_span` for the title.
* Each reference has a whole `span`, a local `target_span` and optional `revision_span`, `fragment_span`, `label_span` and `view_span`. They slice to the corresponding values without the surrounding separators. The block fragment retains its caret.
* Components and code fences expose `opening`, `body` and optional `closing` ranges. The opening line includes the info string or attributes and its line ending. An unclosed fence has no closer. A standalone CleoQuery occupies the opening range and has an empty body.

`edit_section` replaces the entire section, including its heading and line endings, after checking its current SHA-256. A nonempty replacement before another section must end with LF or CRLF, otherwise the edit returns `MissingSectionNewline`. Deletion and the final section need no terminator. The result contains `source`, `old_span` and `new_span`. On `UnknownSection` or `HashMismatch { current_sha256 }` no edit is applied.

`edit_block` refuses every duplicate hash ID, including the first occurrence, with `Ambiguous`. Supply a complete current block span to `edit_block_at` to choose a specific copy. Both verify the expected SHA-256.

`rewrite_references` maps only bare links. Mapping `foo` to `bar` changes `[[foo]]` and leaves `@foo`, `#foo`, `![[foo]]` and `[[task:foo]]` untouched. Use `rewrite_references_in` with an exact kind and scheme for other namespaces. Both replace local target spans simultaneously and validate that each replacement parses with the same kind, namespace, pin and suffix. Invalid substitutions abort the entire batch. Both calls report `InvalidTarget` with the offending source span.

### Live block identities

The free `edit_block` takes a scanned block ID and checks the exact block hash. For live IDs, keep a `BlockIdMap` outside the document. Its `base_sha256` is the SHA-256 of the complete base source. Its `blocks` maps opaque caller IDs to `BlockAnchor { span, sha256 }` in that snapshot. The map may be sparse. Its IDs always take precedence over generated IDs, even when the strings coincide.

```rust
let input = "First\n\nLast";
let doc = scan(input);
let ids = BlockIdMap {
    base_sha256: llmtxt_core::hash_content(input),
    blocks: [("opaque".into(), BlockAnchor::from(&doc.blocks[0]))].into(),
};
let result = ids.edit_block(input, "opaque", "Revised\n", &doc.blocks[0].sha256)?;
assert_eq!(result.edit.source, "Revised\n\nLast");
assert_eq!(result.preserved.blocks["opaque"].span, 0..8);
```

The map methods `edit_block`, `edit_section`, `rewrite_references` and `rewrite_references_in` take the same arguments as their free functions, with a caller ID for `edit_block`. They return `Result<TrackedEdit<SectionEdit>, EditConflict>` or `Result<TrackedEdit<Rewrite>, EditConflict>`. Keep the returned `preserved` map for the new revision, remove `deleted` IDs, and mint IDs for inserts yourself. A stale base, invalid anchor, shared span or failed expected hash aborts the whole edit.

Direct replacements and rewrites project the original boundaries through the edit, so inserting an identical block in a preceding section preserves the original ID. Within a replaced section, unique byte matches follow moves. Unmatched old IDs are deleted and unmatched new blocks need fresh caller IDs, even with exactly one of each. To explicitly retain identity through a content change, call the mapped `edit_block` method. Indistinguishable copies, uncertain splits and merges return `Ambiguous { ids }` without committing any match. Use a narrower edit or provide a fresh mapping after resolving the ambiguity.

`component_manifest` provides the scanner's component declarations, all reference occurrences as `unresolved_references`, and source provenance (`sha256`, `bytes`). It never resolves a target, fetches data or executes a component.

The [fixture manifest](fixtures/manifest.json) lists versioned raw sources and their complete JSON scans in both offset modes. Read each source as bytes, then decode UTF-8 **without stripping the BOM or converting newlines**. JSON field names use camel case. ASCII inputs share one expectation for both modes.

## Worked example

Pass these three LF-separated lines to `scan`. The initial `É` occupies two bytes.

```text
É @Ada #ops [[slug]] [[team/doc]] [[memory:M1]]
[[project:space/key@3]] [[guide#Plan|notes]] ![[guide#^start|outline]]
supersedes:: [[old]]
```

The `references` vector contains these nine entries in source order.

| Line | Byte span | Kind | Address | Target | Other fields |
|---|---|---|---|---|---|
| 1 | `3..7` | mention | `@Ada` | `Ada` | |
| 1 | `8..12` | tag | `#ops` | `ops` | |
| 1 | `13..21` | link | `slug` | `slug` | |
| 1 | `22..34` | link | `team/doc` | `team/doc` | |
| 1 | `35..48` | link | `memory:M1` | `M1` | scheme `memory` |
| 2 | `49..72` | link | `project:space/key@3` | `space/key` | scheme `project`, revision `3` |
| 2 | `73..93` | link | `guide` | `guide` | fragment `Plan`, label `notes` |
| 2 | `94..119` | embed | `guide` | `guide` | fragment `^start`, view `outline` |
| 3 | `120..140` | relation | `old` | `old` | relation `supersedes` |

The embed span includes `!` and the relation span includes `supersedes:: `. For the AKB citation, the host interprets `project:space` as the space and `key` as the key. The original address keeps its pin.

Wikilinks accept up to 256 Unicode code points between the brackets. Mentions and tags accept up to 96 letters, numbers, underscores, slashes or hyphens after the marker. A slash or hyphen cannot start the name. A preceding letter, number or character from `_.+/-` prevents a match. Markdown escapes, link destinations, code, raw HTML, comments and frontmatter do not contribute references.

## Components

A `Component` has `name`, `attributes`, `span`, `body`, `line` and an optional `parent` index in `components`. The scanner recognizes nested `:::name` fences, a standalone `<CleoQuery q="open tasks" />` with only a double-quoted `q` (1–180 UTF-16 units), and code fences with the exact info string `cleo-html`. The latter exposes the sandboxed page as an opaque body span. Scanning never executes queries or HTML.

## Rendering HTML

```rust
use llmtxt_core::lmd::{RenderOptions, render_html};

let page = render_html("## Notes\n\n![[guide]]", RenderOptions {
    include_toc: true,
    base_url: Some("https://example.org/docs/"),
    embed_url_template: Some("/fragment?ref={ref}"),
    ..Default::default()
});
assert_eq!(page.toc[0].id, "lmd-h-notes");
assert!(page.html.contains("hx-get=\"https://example.org/fragment?ref=guide\""));
```

`Rendered` contains the HTML fragment, diagnostics, the frontmatter span, title and summary. Reader spans refer to the redacted text. The title falls back to the first heading and the summary to the description field. **The host must escape `title`, `summary` and every `toc[].title` before placing them in HTML.** They are plain text. With `include_toc`, the separate `toc` vector lists the host document's heading levels, titles and HTML IDs in document order.

The renderer reserves the `lmd-` ID prefix. Only the literal `## ` heading opening a section receives its section ID, so `h-notes` becomes `lmd-h-notes` in HTML. Other headings use their level and slug, such as `lmd-h2-notes` for a Setext heading. Repeated slugs at that level use `~2`, `~3` and so on. A block marker `^intro` becomes `lmd-b-intro` and the footnote `[^app]` becomes `lmd-fn-app`. Repeated block markers get `~2`, `~3` and a `DuplicateBlockId` diagnostic. Local links such as `#^intro` and footnote references point to the first occurrence. Each embedded document has its own ID prefix such as `lmd-e1-` and its own Markdown definitions and fences.

Fenced component attributes live under `data-attr-*`. For example, `:::note {title="Read me"}` produces `data-block="note"` and `data-attr-title="Read me"`. The standalone `CleoQuery` syntax uses `data-q`. Treat these values as untrusted text when upgrading components.

For reader output pass `resolver: Some(&resolver)`. Authorized embeds are inlined. Reader checks include frontmatter, component attributes, mentions and tags. Every refused reference becomes the same `…` marker before Markdown parsing, including in heading titles, IDs and the TOC. Only checked occurrences can become navigation. A word boundary created by redaction cannot create a new link. Frontmatter stays out of the HTML, including in expanded documents. Without a resolver this is an authoring view that retains the original addresses for host handling. For an unexpanded embed, the optional host template substitutes a percent-encoded address for `{ref}` and enables HTMX loading on reveal.

The renderer escapes document HTML, including `cleo-html` bodies. It accepts HTTP, HTTPS, mailto, relative paths and fragments. An HTTP(S) `base_url` resolves relative links and images. Unsafe URLs produce an `UnsafeUrl` diagnostic and leave the label or alt text visible. The renderer omits `hx-get` for addresses containing a `.` or `..` path segment, including percent-encoded dots and separators.

`RenderOptions::max_source_bytes` defaults to 5 MiB. Larger sources return empty HTML and a `ByteLimit` diagnostic before scanning. The limit counts UTF-8 source bytes. HTML can be larger, so choose an input limit appropriate to the host. The host and all embedded documents share the resolver and expansion limits below.

## Checked citations

Write `[[key@3~start:end:sha256|label]]`. The label is optional. The address remains a regular pinned wikilink, so a reader can identify the record and revision directly. The range selects a passage without a text search or a Markdown parsing dependency on the target. The full lowercase SHA-256 authenticates the exact selected bytes against the fingerprint supplied by the writer. The fingerprint alone proves neither authorship nor the truth of a claim.

```rust
let target = "hello";
let link = cite("project:demo/greeting@3", target, 0..5)?;
assert_eq!(link, "[[project:demo/greeting@3~0:5:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824]]");
```

Use `block.span.clone()` to cite a complete block with its original line endings. Empty, out-of-bounds and split-codepoint ranges return `CiteError::InvalidSpan`. Invalid addresses and overlong tokens return `InvalidAddress`. Passage ranges are half-open UTF-8 bytes in the target revision. In the citing source, `Reference::passage` exposes `span`, `start_span`, `end_span` and `sha256_span`. Only those source spans change units under `scan_utf16`. The target range `passage.bytes` always counts UTF-8 bytes. A passage takes the place of a fragment.

`Reference::akb_pin()` recognizes a complete `project:name/key@3`, `key@3` or `ref:id@<64 lowercase hex>` address. Counters are positive decimal integers up to 9007199254740991 without leading zeros. Only `ref:` accepts a 64-character digest, even one made entirely of digits. Only a complete AKB pin and a valid passage suffix create a checked passage. Every other address retains the ordinary wikilink grammar. A final name such as `@58e1a`, `@2x` or `@2024-01-01` is an LMD revision. Other at-signs stay in the target. No fallback strips the suffix or tries an unpinned address.

Implement `Resolver::resolve_citation` to check access and return a `CitationTarget` containing the canonical `address`, complete pinned text, revision actually served and `RevisionState`. The host owns the version history and identifies a newer version or a superseding address. The default method returns `None`. The engine never consults the ordinary link resolver as a fallback.

For a subject query, supply the authorized snapshot as `SubjectRecord` entries with an exact subject and scope, a revision-specific address and a borrowed `CitationTarget`. The host supplies the revision states. `lookup_subject` filters both keys and returns only the single `Current` record's address, revision and text. Changed and replaced versions cannot answer a subject query, even if their successors are absent. No current match returns `Missing`. Multiple matches return `Conflict` with sorted addresses and no bodies. An explicit checked citation can still quote a historical version.

For a whole-document `ref:` pin the default `resolve_digest` calls `resolve_citation` and verifies the SHA-256 of the original UTF-8 text. Hosts serving AKB sections override `resolve_digest` and return `DigestTarget::Section { address, id, text, title, state }`. Choose the type from the source record. A failed pin never triggers a retry in a different format.

Section pins cover the UTF-8 bytes of compact JSON in the exact order `{"id":"a","text":"Hello.","title":""}`. Omit an absent title, preserve an empty string, and reject JSON null at the host boundary. Use JSON string escaping with literal Unicode, preserving whitespace, line endings and normalization. Add no BOM, padding, prefix or trailing newline. The engine checks both the requested ID and the whole-section pin. For an unchanged full section, a host can supply `id@pin` as the canonical address. The delivered hash then covers the text field. A passage fingerprint independently checks the requested byte range within that text.

`check_citations` is an editor tool. It yields each fingerprinted occurrence and each whole digest pin in source order with one fresh lookup and one status each. Results contain original addresses and offsets. Keep them private. Its limit is 1,024 resolver calls including misses. Repeated ranges are charged separately. Each passage spends its own length even when the host supplies a larger document.

| Status | Meaning |
| --- | --- |
| `Missing` | Absent, forbidden, or a different revision was served |
| `ResolutionLimit` | The call would exceed its lookup limit |
| `ByteLimit` | The fetched content or the passage work exceeds its budget |
| `DigestMismatch` | The returned document or section fails its pin |
| `PassageNotFound` | The pinned bytes at this range are absent or have a different digest |
| `Current` | The pinned passage matches the current version |
| `Changed` | A newer version exists and the pinned passage still verifies |
| `Replaced { successor }` | The pinned passage verifies and the host reports its successor |

The last three outcomes include the verified passage in `text` when a range was specified. Prefix a citation with `!` to expand only that passage. The fingerprint covers the original range. If a boundary splits a nested reference, the reader projection widens to include that whole token and checks it in its original context. A refusal at a split boundary withholds the entire excerpt and its provenance. Their embeds are never expanded recursively. Only the full view is supported. Each occurrence verifies its own fingerprint. Checked embeds disable lazy loading. An unexpanded link can carry the suffix in `data-passage`. Before exposing a range or digest in navigation, the reader checks nested references covered by the digest and any preceding the passage, since the start offset measures that prefix. A failed check withholds the link, including its HTML attributes.

## Expansion and corpus access

```rust
pub trait Resolver {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution;
    fn immutable_source(&self, reference: &Reference<'_>) -> Option<&dyn ImmutableSource> { None }
    fn resolve_citation(&self, reference: &Reference<'_>) -> Option<CitationTarget> { None }
    fn resolve_digest(&self, reference: &Reference<'_>) -> Option<DigestTarget> {
        self.resolve_citation(reference).map(DigestTarget::Document)
    }
}

pub enum Resolution {
    Found { text: String, address: String, hash: String },
    Missing,
}
```

The host supplies the whole authorized revision, canonical address and content hash. Return `Missing` for both missing and forbidden documents. Refuse stale or ambiguous requests at the host boundary. Authorized navigation stays intact in expanded text. Each withheld reference becomes `…` in text and HTML, including on cycles and unknown views. A resource limit instead yields `⟨incomplete⟩` and the serialized `incomplete` field names the first limit (for example, `resolutionLimit`). Oversized HTML input has an empty body and `byteLimit`. The authored source never changes.

`expand`, resolver-backed `render_html`, `reader_map` and `reader_graph` check each occurrence at load and check everything they loaded again before delivery, including documents they did not show and targets that failed a passage, digest or size check. Two identical authorized references take four calls. Two refusals take two. A denial or changed binding after an earlier grant discards the whole result. The engine starts over and treats every alias of that canonical address as missing from the start, so neither the document nor the budget it used can show in the output. All other references are checked again, and the host is not asked again about requests it refused. After four tries without a stable answer, every reference becomes `⟨incomplete⟩`. One unavoidable gap: a refusal carries no address, so another form of the request (an alias, passage or digest pin) refused only once does not withdraw a document that every later check still grants. An earlier grant never authorizes another occurrence. Supply the same stable, reader-safe `address` on `Resolution::Found`, `CitationTarget` and `DigestTarget::Section` whenever they bind to the same source. For example, when `doc` and a passage in `doc@3` name the same record, both routes return the same address. The engine still checks the requested revision separately.

In both passes the engine checks all top-level references in source order before descending into embeds and pins. Corpus readers do this across documents in address order. Each admission reserves a delivery check. With two admitted roots, at most 510 successful nested checks and their delivery checks fit. An unchecked nested reference withholds the enclosing pin.

Hosts that separate authorization from loading can opt into `Resolver::immutable_source` for current immutable documents. Select the store by route. Use the combined methods for sections, mutable sources and revision history. The default keeps every combined lookup. A split store must call its live access policy in `ImmutableSource::authorize` for every occurrence at `Check::Admission` and again at `Check::Delivery`. Return `None` there for missing or refused requests. Never signal a refusal by changing the store selection.

Return a `SourceKey` containing the project, subject, binding, route, immutable version, non-secret grant identifier, exact passage range, canonical address and served revision. The key must uniquely identify the authorized bytes across all stores in the request. Use `None` for an absent range or revision. Delivery requires the same key. Only `load` can be skipped, and only after fresh authorization. The engine retains up to `max_bytes` of verified document bytes for one try. It charges byte limits and checks fingerprints on every use. Pending pin tokens have their own `max_bytes` cap.

`Expanded.sources` lists unique pairs of reader address and SHA-256 in first-use order. `Source.hash` covers exactly the UTF-8 text the embed contributes to `Expanded.text`, after redaction and nested expansion. This applies to full documents, outlines, summaries, blocks, sections, passages and the formatted card itself. Card sizes count projected bytes. Different views of one record can have different hashes. The fetched body digest and host-supplied hash stay internal to delivery verification. For a partial digest embed or a pin that could fingerprint nested references, the reader drops the digest suffix from the displayed address and omits the raw pin from headings, navigation, graph and map. The authorized child still renders inline.

The Rust `diagnostics` fields include reasons, source spans and enclosing addresses for authorized editors only. Both result types omit diagnostics from serialization.

`ExpandOptions::default()` uses `max_depth: 3`, `max_bytes: 5 MiB` and `default_view: View::Full`. Other views are `Outline`, `Summary` and `Card`. One try allows 256 embed attempts and 1,024 resolver calls across the document and its children, including misses and reserved delivery checks. An operation has one try, plus up to three more if access changes while it runs, so a host sees at most 4,096 calls. Separate byte limits cover selected views and projected Markdown size. Each pass has the configured byte limit for whole targets and another for passages, plus 5 MiB for resolver metadata. A card or fragment charges the entire fetched document.

Supply unique `(address, source)` pairs. Use `reader_graph` with authorized source documents and the reader’s resolver. It omits withheld edges, backlinks and dangling targets. Its offsets count the marker in place of the original token. Check `truncated` before treating the graph as complete. Use `reader_map` for the same access checks on map entries. Its `text` contains titles, IDs, lengths, hashes and counts derived from the reader projection. Raw `graph`, `map` and `read` operate on the unfiltered authoring corpus. `map` lists documents first, then sections, with title, byte size, the first eight SHA-256 hex digits and link counts. It estimates tokens as `ceil(UTF-8 bytes / 4)`. `read` returns the original slice at a document, section, heading or block address without expanding embeds.

## JavaScript

`llmtxt/lmd` loads its WASM on import and needs Node. `llmtxt/lmd/web` has the same functions for browsers and workers. It loads nothing on import, so server-side rendering can import it, and its functions throw until `init` completes.

```ts
import wasmUrl from 'llmtxt/lmd/web.wasm?url'; // Vite

const lmd = await import('llmtxt/lmd/web');
await lmd.init(wasmUrl);
const { references } = lmd.scan(source, 'utf16');
```

`init` accepts a URL to fetch, the bytes (`BufferSource`) or a compiled `WebAssembly.Module`, and has no default. Serve the file as `application/wasm` from your own origin. With a Content Security Policy, allow `'wasm-unsafe-eval'` in `script-src`. Each worker calls `init` itself. Repeated calls share the first successful load.

Names use camel case. Methods of `BlockIdMap` become `editTrackedSection`, `editTrackedBlock` and `rewriteTrackedReferences`. An `EditConflict` arrives as `{ ok: false, conflict }` and other errors are thrown.

`expand`, `renderHtml`, `checkCitations`, `readerMap` and `readerGraph` take a `Resolver` with **synchronous** methods, because the engine asks again before delivery. A method that answers from data fetched earlier limits the second check to the age of that data. Results are safe for the reader. Pass `onDiagnostics` to receive the editor-only reasons separately.

| Spans | Functions |
| --- | --- |
| In the unit you pass, `'utf8'` by default | `scan`, `lint`, `componentManifest`, `checkCitations`, `cite`, `graph`, all edits and rewrites, `fromAgentView` |
| Always UTF-8 bytes | `Passage.bytes`, `BlockIdMap` including `preserved`, diagnostics from `onDiagnostics`, `Rendered.frontmatter`, `readerGraph` |

`utf16Span(text, span)` converts a UTF-8 span when you hold the text that it indexes. Build a `BlockIdMap` from a `'utf8'` scan.

JavaScript turns the record value `1.0` into `1` and rounds integers above 2^53. `humanView` and `agentView` refuse a leaf changed that way. Pass `{ source, ids }` to `agentView` to avoid the round trip.

The npm package includes the fixtures below `llmtxt/fixtures/lmd/`, starting at `manifest.json`.

### Scanner size in WASM

The scanner uses `icu_properties` for Unicode letters and numbers. In a control build we removed that direct dependency and replaced `letter_or_number` with `char::is_alphanumeric`. The control also accepts some combining marks, so it is unsuitable for matching IDs. Both builds still use ICU indirectly through `url` and `idna`.

The table gives byte counts for `llmtxt_core_bg.wasm` alone, first raw and then compressed with Node's `gzipSync` at level 9. Both builds used Rust 1.101.0 and wasm-pack 0.15.2 on macOS arm64 with the same locked versions, release profile and wasm-opt settings.

| Target and features | With scanner ICU, raw / gzip | Without scanner ICU, raw / gzip | Change from using ICU |
| --- | ---: | ---: | ---: |
| Node (`nodejs`, `crdt,pack`) | 3,879,276 / 1,447,005 | 3,879,251 / 1,446,903 | +25 / +102 |
| Browser (`web`, `pack`) | 2,397,741 / 869,849 | 2,399,545 / 870,330 | −1,804 / −481 |

## Leaves and views

A **leaf** is the unit a caller addresses, reads and edits. Its opaque ID comes from the caller and stays outside the prose. Its SHA-256 covers the exact UTF-8 bytes of the leaf's Markdown projection. It carries one payload and the outgoing addresses found by the scanner, including pins and fragments. The stored document is an ordered `Vec<Leaf>`. The caller can derive the routing index (the Spine) and both views from that list.

`LeafContent` is a tagged value. The text variants are `Heading`, `Prose`, `Code`, `Table` and `List`. The `Record` variant contains typed JSON fields including numbers, booleans, arrays, objects and nulls. Construct one with `Leaf::record(id, fields)`. Its Markdown projection is a `:::record` block containing a compact JSON object, using LF and a final newline. Only a byte-identical canonical record is imported as typed fields. Other components retain their exact text.

```rust
pub fn leaves(source: &str, ids: &BlockIdMap) -> Result<Vec<Leaf>, EditConflict>
pub fn agent_view(source: &[Leaf], options: AgentViewOptions<'_>) -> Result<String, EditConflict>
pub fn from_agent_view(base_source: &str, id_map: &BlockIdMap, edited_view: &str)
    -> Result<TrackedEdit<Rewrite>, EditConflict>
pub fn human_view(source: &[Leaf]) -> String
```

**The ordered leaves cover every byte of imported UTF-8 Markdown.** Each top-level block becomes one leaf, including separators. The list preserves the BOM, frontmatter, HTML comments, reference definitions, whitespace, Markdown delimiters, mixed line endings and the presence or absence of a final newline. Import needs a caller ID for every block. After import, `human_view(&leaves)` restores the exact source from the ordered leaves alone. An empty document needs no leaves.

The agent view omits whitespace-only leaves and can select a subset. An edit therefore needs the base projection and its ID map. Generate HTML on demand with `render_html(&human_view(&document), options)`. Neither view needs a stored copy. Imported text leaves still contain their original Markdown delimiters for exact editing. The renderer reparses the generated Markdown and shows records as ordinary components. The existing storage adapters still take strings. This module adds no persistence or storage migration.

### Agent format

Fields are tab-separated. The handle table comes first, then the write guard, then the editable outline and content. This example abbreviates the guard and shows literal tabs.

```text
$0	https://example.org/reference/guide
!<64 hex digits>
h2	plan	Plan
prose	goal	Read $0
table	modes	Name	Default
	cache	true
```

Headings appear only in the outline, with the level in the kind. Remaining leaves follow document order. Single leaves begin with kind, caller ID and a payload. A table has one header row and tab-prefixed data rows. Markdown alignment and padding are retained in the base. A single record uses compact JSON. Line feeds, carriage returns, tabs and backslashes inside fields use `\n`, `\r`, `\t` and `\`. Literal dollars become `$$`. Long paths, URLs and digests use zero-based handles. Handle values are literal and never recursively expanded.

Consecutive selected records with the same nonempty field names share one header. The first column, `record.id`, holds the caller ID. Each row is a separate leaf. The run ends at a blank line or the end of the response.

```text
record.id	default	enabled
cache	local	=true
network	==literal	=false
```

Strings appear directly. An initial `=` introduces a JSON value. Double a leading literal equals sign, as in `==literal` for the string `=literal`. For example, `null` is a string and `=null` is JSON null. Repeated cells can use handles when sharing a declaration saves bytes. Keep the columns unchanged and edit individual cells. The budget can stop between record rows, while a Markdown table remains a single leaf.

Use `AgentViewOptions::default()` for the whole document. Combine `leaf_ids` and `section` to intersect the selection. Section IDs use the existing literal level-two split. The section at a leaf's start owns it. The tighter of `max_bytes` and `4 * max_tokens` applies, including handle declarations and guard. A truncated view ends with a line such as `!cut remaining=2 cursor=3`. Both counts are in selected leaves, in outline-first order. Pass the cursor as `AgentViewOptions.cursor` with the same revision and filters to resume. The default cursor is zero. The marker counts against the budget and the guard covers it. A view without the marker is complete for its selection. If no complete leaf and necessary marker fit, the call returns `BudgetTooSmall`. An empty selection is a no-op.

Edit payloads only. Keep the handle definitions, guard, kinds, IDs, ordering and table shape intact. One SHA-256 guard binds the dictionary to each selected leaf's position, kind, full expected hash and length-delimited ID. This checks the snapshot, without repeating each digest in the response. It does not authenticate the writer. The inverse validates the base and all anchors before returning a single tracked rewrite with changes in source order. Use its returned source and preserved map to import the new revision. An unknown ID, stale base, changed guard, malformed view or ambiguous split fails the batch. Handle expansion has a cumulative byte limit of the input lengths plus the original IDs and 5 MiB.

### Public npm benchmark

Run `cargo run --example npm_agent_view` from this crate. The example looks for a local npm installation on PATH and reads only `docs/content/using-npm/config.md`. Pass the npm docs directory as the first argument to select a specific installation. It never starts npm or downloads anything.

The fixed question set for a given printed source hash is every option with a Default item, including deprecated options, blank defaults and wrapped lines. Each query asks for that option's default and a citation. Each strategy counts a verified citation of the exact default item pinned to the source digest, plus LF. Whole counts the full source. Outline plus section counts every Markdown heading and the requested option's heading through the start of the next peer or parent. These are npm's level-four option sections. Leaf uses an exact option-key lookup in a prebuilt map, returning the list leaf with its original evidence, ID, guard and handles. The reader never downloads the whole map. Index construction, query text, transport framing and answer generation are excluded. The example checks the extracted value and citation mechanically. It does not test a model's accuracy.

Percentiles use nearest ranks. Each ratio divides the whole-document bytes at that percentile by the strategy's bytes. The separate format comparison stores the same sorted option/default pairs only, with continuation lines joined by spaces and values kept as strings. It compares Markdown bullets, a compact JSON object, quoted YAML, a TSV header plus rows and the editable agent view of one typed record per option. A fixed synthetic corpus checks the editable size against every baseline. The installed npm benchmark prints measurements without a size assertion because the corpus changes between releases. For tiny runs or unique cells the fixed write guard can outweigh compression. Bytes are primary. Token estimates use `ceil(UTF-8 bytes / 4)`. No tokenizer runs.
