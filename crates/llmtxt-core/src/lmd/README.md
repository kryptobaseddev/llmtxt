# Linked Markdown v1

Import `llmtxt_core::lmd`. The scanner borrows the original UTF-8 text. A `Span` is a half-open `Range<usize>` in **bytes**. Lines start at 1. Slice with `&source[node.span.clone()]`. If you apply several edits, apply them in descending order of their start offsets.

## Public functions

```rust
pub fn scan(source: &str) -> LmdDoc<'_>
pub fn lint(source: &str) -> Vec<Diagnostic>
pub fn expand(source: &str, resolver: &dyn Resolver, options: ExpandOptions) -> Expanded
pub fn render_html(source: &str, options: RenderOptions<'_>) -> Rendered
pub fn graph<'a>(docs: &[(&'a str, &'a str)]) -> LinkGraph<'a>
pub fn map(docs: &[(&str, &str)], token_budget: usize) -> String
pub fn read<'a>(docs: &[(&str, &'a str)], address: &str) -> Option<&'a str>
```

`scan` returns `frontmatter`, `sections`, `headings`, `references`, `block_ids`, `components` and `first_paragraph`. Only the section spans partition the entire source. CLEO splits at every literal `## ` line, even inside code. A preamble has ID `s0`. Headings such as `## Plan` yield `h-plan`, then `h-plan~2` on repetition. Each section keeps its trailing newline.

`lint` reports hidden controls and noninitial BOMs. Each `Diagnostic` carries `code`, `span`, `line` and an optional enclosing document `address`.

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

`Rendered` contains the HTML fragment, diagnostics, the original frontmatter span, title and summary. The title falls back to the first heading and the summary to the description field. **The host must escape `title`, `summary` and every `toc[].title` before placing them in HTML.** They are plain text. With `include_toc`, the separate `toc` vector lists the host document's heading levels, titles and HTML IDs in document order.

The renderer reserves the `lmd-` ID prefix. The scanned section ID `h-notes` becomes `lmd-h-notes` in HTML. A block marker `^intro` becomes `lmd-b-intro` and the footnote `[^app]` becomes `lmd-fn-app`. The renderer rewrites corresponding local links, including `#^intro`. Each embedded document has its own ID prefix such as `lmd-e1-` and its own Markdown definitions and fences.

Fenced component attributes live under `data-attr-*`. For example, `:::note {title="Read me"}` produces `data-block="note"` and `data-attr-title="Read me"`. The standalone `CleoQuery` syntax uses `data-q`. Treat these values as untrusted text when upgrading components.

Pass `resolver: Some(&resolver)` to inline authorized embeds with the default expansion limits and mark unavailable references with `lmd-missing`. Frontmatter stays out of the HTML, including in expanded documents. Without a resolver, references and embeds remain available for host handling. For an unexpanded embed, the optional host template substitutes a percent-encoded address for `{ref}` and enables HTMX loading on reveal.

The renderer escapes document HTML, including `cleo-html` bodies. It accepts HTTP, HTTPS, mailto, relative paths and fragments. An HTTP(S) `base_url` resolves relative links and images. Unsafe URLs produce an `UnsafeUrl` diagnostic and leave the label or alt text visible. The renderer omits `hx-get` for dot segments `.` and `..`.

`RenderOptions::max_source_bytes` defaults to 5 MiB. Larger sources return empty HTML and a `ByteLimit` diagnostic before scanning. The limit counts UTF-8 source bytes. HTML can be larger, so choose an input limit appropriate to the host. The renderer caches resolutions by address, including the revision, only for the current render.

## Expansion and corpus access

```rust
pub trait Resolver {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution;
}

pub enum Resolution {
    Found { text: String, address: String, hash: String },
    Missing,
}
```

The host supplies the whole authorized revision, canonical address and content hash. Return `Missing` for both missing and forbidden documents. `expand` replaces only embeds. `ExpandOptions::default()` uses `max_depth: 3`, `max_bytes: 5 MiB` and `default_view: View::Full`. Other views are `Outline`, `Summary` and `Card`. `Expanded` contains `text`, `diagnostics` and unique `sources` with hashes. Cycles, unknown views, unavailable targets and exhausted budgets leave the original embed visible.

Expansion and rendering allow 256 embed attempts across the document and its children. Later attempts produce `EmbedLimit`. Separate byte budgets cover the complete targets scanned, the selected views and the projected Markdown size. A card or fragment charges the entire fetched document against the scan budget. HTML rendering also limits cached resolver content to its source byte budget.

Supply `docs` as unique `(address, source)` pairs. `graph` returns `edges`, `backlinks` and sorted `dangling` targets. `map` lists documents first, then sections, with title, byte size, the first eight SHA-256 hex digits and link counts. It estimates tokens as `ceil(UTF-8 bytes / 4)`. `read` returns the original slice at a document, section, heading or block address without expanding embeds.

## JavaScript

`llmtxt/lmd` loads its WASM on import and needs Node. `llmtxt/lmd/web` has the same functions for browsers and workers. It loads nothing on import, so server-side rendering can import it, and its functions throw until `init` completes.

```ts
import wasmUrl from 'llmtxt/lmd/web.wasm?url'; // Vite

const lmd = await import('llmtxt/lmd/web');
await lmd.init(wasmUrl);
const { references } = lmd.scan(source, 'utf16');
```

`init` accepts a URL to fetch, the bytes (`BufferSource`) or a compiled `WebAssembly.Module`, and has no default. Serve the file as `application/wasm` from your own origin. With a Content Security Policy, allow `'wasm-unsafe-eval'` in `script-src`. Each worker calls `init` itself. Repeated calls share the first successful load.

Pass `'utf16'` to `scan` or `lint` to index JavaScript strings. Spans in all other results are UTF-8 bytes. `llmtxt/fixtures/lmd/v1/manifest.json` lists source files with their SHA-256 digests and the expected `scan` output in both units. Decode the sources without dropping the byte order mark, for example with `new TextDecoder('utf-8', { ignoreBOM: true })`.

T857 will measure the WASM size cost of `icu_properties` after exporting the scanner, with `unicode-general-category` as the fallback.
