import { core } from './runtime.js';

// ── Knowledge Graph ──────────────────────────────────────────────

/**
 * Extract @mentions from message content. Returns unique names (excluding @all).
 *
 * Delegates to crates/llmtxt-core::graph::extract_mentions_wasm.
 *
 * @returns JSON array string of mention strings.
 */
export function extractMentions(content: string): string[] {
  return JSON.parse(core().extract_mentions_wasm(content)) as string[];
}

/**
 * Extract #tags from message content. Returns unique tag names.
 *
 * Delegates to crates/llmtxt-core::graph::extract_tags_wasm.
 */
export function extractTags(content: string): string[] {
  return JSON.parse(core().extract_tags_wasm(content)) as string[];
}

/**
 * Extract /directives from message content. Returns unique directive keywords.
 *
 * Delegates to crates/llmtxt-core::graph::extract_directives_wasm.
 */
export function extractDirectives(content: string): string[] {
  return JSON.parse(core().extract_directives_wasm(content)) as string[];
}

/** A node in the knowledge graph. */
export interface GraphNode {
  id: string;
  type: string;
  label: string;
  weight: number;
}

/** An edge in the knowledge graph. */
export interface GraphEdge {
  source: string;
  target: string;
  type: string;
  weight: number;
}

/** Statistics for a knowledge graph. */
export interface GraphStats {
  agentCount: number;
  topicCount: number;
  decisionCount: number;
  edgeCount: number;
}

/** A knowledge graph containing nodes, edges, and statistics. */
export interface KnowledgeGraph {
  nodes: GraphNode[];
  edges: GraphEdge[];
  stats: GraphStats;
}

/** Input message for graph construction. */
export interface MessageInput {
  id: string;
  fromAgentId: string;
  content: string;
  metadata?: {
    mentions?: string[];
    directives?: string[];
    tags?: string[];
  };
  createdAt: string;
}

/**
 * Build a knowledge graph from an array of messages.
 *
 * Delegates to crates/llmtxt-core::graph::build_graph_wasm.
 *
 * @param messages - Array of MessageInput objects.
 * @returns Parsed KnowledgeGraph.
 * @throws Error if the Rust core returns an error.
 */
export function buildGraph(messages: MessageInput[]): KnowledgeGraph {
  const json = core().build_graph_wasm(JSON.stringify(messages));
  const parsed = JSON.parse(json) as KnowledgeGraph & { error?: string };
  if (parsed.error) {
    throw new Error(`buildGraph failed: ${parsed.error}`);
  }
  return parsed;
}

/**
 * Find the most connected topics in the graph.
 *
 * Delegates to crates/llmtxt-core::graph::top_topics_wasm.
 *
 * @param graph - A KnowledgeGraph returned by buildGraph.
 * @param limit - Maximum number of results (default 10).
 * @returns Array of `{ topic, agents }` sorted by agent count descending.
 */
export function topTopics(graph: KnowledgeGraph, limit = 10): Array<{ topic: string; agents: number }> {
  const json = core().top_topics_wasm(JSON.stringify(graph), limit);
  const parsed = JSON.parse(json) as Array<{ topic: string; agents: number }> | { error?: string };
  if (!Array.isArray(parsed) && parsed.error) {
    throw new Error(`topTopics failed: ${parsed.error}`);
  }
  return parsed as Array<{ topic: string; agents: number }>;
}

/**
 * Find the most active agents in the graph.
 *
 * Delegates to crates/llmtxt-core::graph::top_agents_wasm.
 *
 * @param graph - A KnowledgeGraph returned by buildGraph.
 * @param limit - Maximum number of results (default 10).
 * @returns Array of `{ agent, activity }` sorted by activity descending.
 */
export function topAgents(graph: KnowledgeGraph, limit = 10): Array<{ agent: string; activity: number }> {
  const json = core().top_agents_wasm(JSON.stringify(graph), limit);
  const parsed = JSON.parse(json) as Array<{ agent: string; activity: number }> | { error?: string };
  if (!Array.isArray(parsed) && parsed.error) {
    throw new Error(`topAgents failed: ${parsed.error}`);
  }
  return parsed as Array<{ agent: string; activity: number }>;
}

// ── Progressive Disclosure (WASM-backed, T119) ───────────────────

/** Re-export disclosure types for consumers of this module. */
export type { Section, DocumentOverview, SearchResult, LineRangeResult } from './disclosure.js';

/**
 * Detect the structural format of a document.
 *
 * Returns `"json"`, `"markdown"`, `"code"`, or `"text"`.
 * Extends crates/llmtxt-core::validation::detect_format with "code" detection.
 *
 * Delegates to crates/llmtxt-core::disclosure::detect_document_format_wasm.
 */
export function detectDocumentFormat(content: string): 'json' | 'markdown' | 'code' | 'text' {
  return core().detect_document_format_wasm(content) as 'json' | 'markdown' | 'code' | 'text';
}

/**
 * Generate a structural overview of a document.
 *
 * Delegates to crates/llmtxt-core::disclosure::generate_overview_wasm.
 *
 * @returns Parsed DocumentOverview.
 * @throws Error if the Rust core returns an error object.
 */
export function generateOverview(content: string): import('./disclosure.js').DocumentOverview {
  const json = core().generate_overview_wasm(content);
  const parsed = JSON.parse(json) as import('./disclosure.js').DocumentOverview & { error?: string };
  if (parsed.error) {
    throw new Error(`generateOverview failed: ${parsed.error}`);
  }
  return parsed;
}

/**
 * Extract a line range from a document.
 *
 * Delegates to crates/llmtxt-core::disclosure::get_line_range_wasm.
 *
 * @returns Parsed LineRangeResult.
 * @throws Error if the Rust core returns an error object.
 */
export function getLineRange(
  content: string,
  start: number,
  end: number,
): import('./disclosure.js').LineRangeResult {
  const json = core().get_line_range_wasm(content, start, end);
  const parsed = JSON.parse(json) as import('./disclosure.js').LineRangeResult & { error?: string };
  if (parsed.error) {
    throw new Error(`getLineRange failed: ${parsed.error}`);
  }
  return parsed;
}

/**
 * Search document content for lines matching a query.
 *
 * Delegates to crates/llmtxt-core::disclosure::search_content_wasm.
 *
 * @param contextLines - Number of surrounding context lines (default 2).
 * @param maxResults - Maximum number of results to return (default 20).
 * @returns Array of SearchResult.
 * @throws Error if the Rust core returns an error object.
 */
export function searchContent(
  content: string,
  query: string,
  contextLines = 2,
  maxResults = 20,
): import('./disclosure.js').SearchResult[] {
  const json = core().search_content_wasm(content, query, contextLines, maxResults);
  const parsed = JSON.parse(json) as
    | import('./disclosure.js').SearchResult[]
    | { error?: string };
  if (!Array.isArray(parsed) && parsed.error) {
    throw new Error(`searchContent failed: ${parsed.error}`);
  }
  return parsed as import('./disclosure.js').SearchResult[];
}

/**
 * Execute a JSONPath-style query against JSON content.
 *
 * Delegates to crates/llmtxt-core::disclosure::query_json_path_wasm.
 *
 * @returns `{ result, tokenCount, path }` object.
 * @throws Error if path resolution fails.
 */
export function queryJsonPath(
  content: string,
  path: string,
): { result: unknown; tokenCount: number; path: string } {
  const json = core().query_json_path_wasm(content, path);
  const parsed = JSON.parse(json) as
    | { result: unknown; tokenCount: number; path: string }
    | { error: string };
  if ('error' in parsed) {
    throw new Error(`queryJsonPath failed: ${parsed.error}`);
  }
  return parsed;
}

/**
 * Extract a named section from a document.
 *
 * Delegates to crates/llmtxt-core::disclosure::get_section_wasm.
 *
 * @param depthAll - If true, include nested sub-sections.
 * @returns Section result or null if not found.
 */
export function getSection(
  content: string,
  sectionName: string,
  depthAll = false,
): {
  section: import('./disclosure.js').Section;
  content: string;
  tokenCount: number;
  totalTokens: number;
  tokensSaved: number;
} | null {
  const json = core().get_section_wasm(content, sectionName, depthAll);
  const parsed = JSON.parse(json) as { error?: string };
  if (parsed.error) {
    return null;
  }
  return parsed as {
    section: import('./disclosure.js').Section;
    content: string;
    tokenCount: number;
    totalTokens: number;
    tokensSaved: number;
  };
}
