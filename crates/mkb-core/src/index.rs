//! The search index contract (storage-agnostic) plus shared record/query/graph types.
//!
//! Concrete engines (the SQLite + FTS5 impl in `mkb-index`) implement [`Index`]; everything
//! else programs against the trait so the engine can be swapped (see `AGENTS.md`). Pure
//! ranking, graph, and reachability helpers live here so that logic is shared, not
//! reimplemented per engine. The unit everywhere is the **block** (one file).

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

use crate::block::Block;
use crate::id::BlockId;
use crate::vault::Vault;

/// An owned, index-friendly snapshot of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BlockRecord {
    /// Stable block id (its filename stem).
    pub id: BlockId,
    /// Optional human title.
    pub title: Option<String>,
    /// Tag names attached to the block.
    pub tags: Vec<String>,
    /// Fenced-code languages in the block.
    pub langs: Vec<String>,
    /// The Markdown body (verbatim).
    pub content: String,
    /// Title-prepended plain text used for embedding/search context. This is an **index-internal**
    /// artifact (a lossy, search-optimized rewrite of `content`), so it is never serialized to a
    /// client — no consumer wants it, and emitting it roughly doubled every payload. It is produced
    /// in-process (`Block::contextual_text`), persisted as an explicit SQLite column, and read back
    /// only to feed the embedder/FTS; `default` keeps deserialization working now that the field is
    /// absent from the wire.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing))]
    pub contextual_text: String,
    /// Number of resolved children (transclusions).
    pub child_count: usize,
    /// **Human-only** flag (frontmatter `locked: true`). Not persisted in the index (it lives in
    /// the file frontmatter, the source of truth); the service overlays the authoritative value
    /// from the parsed vault when serving a record. Defaults to `false` on the index read path.
    #[cfg_attr(feature = "serde", serde(default))]
    pub locked: bool,
    /// Arbitrary block **properties** — open-ended `key: value` metadata (e.g. `source`,
    /// `verified`, `confidence`). Like `locked`, not persisted as structured rows in the index
    /// (their text is folded into `contextual_text` for full-text search); the service overlays the
    /// authoritative pairs from the parsed vault when serving a record. Empty on the index read path.
    #[cfg_attr(feature = "serde", serde(default))]
    pub props: Vec<(String, String)>,
    /// **Creation time** (RFC 3339 UTC), decoded from the block's ULID id — never stored. The
    /// service fills this in when serving a record. `None` only if the id isn't a decodable ULID.
    #[cfg_attr(feature = "serde", serde(default))]
    pub created: Option<String>,
    /// **Last-modified time** (RFC 3339 UTC) from the block's `updated:` frontmatter, stamped on
    /// each write. Like `locked`/`props`, overlaid from the vault by the service. `None` for a
    /// block not written since timestamps were introduced (absence is normal, never an error).
    #[cfg_attr(feature = "serde", serde(default))]
    pub updated: Option<String>,
}

impl BlockRecord {
    /// Build a record from a parsed block and its resolved child count.
    pub fn from_block(block: &Block, child_count: usize) -> BlockRecord {
        BlockRecord {
            id: block.id.clone(),
            title: block.title.clone(),
            tags: block.tag_names().iter().map(|s| s.to_string()).collect(),
            langs: block.langs.clone(),
            content: block.body.clone(),
            contextual_text: block.contextual_text(),
            child_count,
            locked: block.locked,
            props: block.props.clone(),
            created: block.created(),
            updated: block.updated.clone(),
        }
    }

    /// A short display title for this record.
    pub fn display_title(&self) -> String {
        if let Some(t) = &self.title {
            if !t.trim().is_empty() {
                return t.trim().to_string();
            }
        }
        for line in self.content.lines() {
            let t = line.trim().trim_start_matches('#').trim();
            if !t.is_empty() {
                let t: String = t.chars().take(80).collect();
                return t;
            }
        }
        self.id.to_string()
    }

    /// The value of property `key`, if present (case-insensitive on the key).
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// The result of a link/embed write — what was actually written. Reports when a requested
/// transclusion was **downgraded** to a plain reference to avoid a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum LinkOutcome {
    /// A plain `[[reference]]` was written (as requested).
    Reference,
    /// A `![[transclusion]]` was written (as requested).
    Transclusion,
    /// A transclusion was requested but would have formed a cycle, so a plain `[[reference]]`
    /// was written instead.
    DowngradedToReference,
}

/// The relationship a link expresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LinkKind {
    /// `![[...]]` — an embed/transclusion (a child edge).
    Transcludes,
    /// `[[...]]` — a plain reference.
    References,
}

impl LinkKind {
    /// Short stable string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkKind::Transcludes => "transcludes",
            LinkKind::References => "references",
        }
    }
}

/// A directed edge from one block to another (resolved), or a dangling directive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinkRow {
    /// The block that contains the directive.
    pub source_id: BlockId,
    /// Resolved target block id, if the target resolved.
    pub target_id: Option<BlockId>,
    /// The raw target token (ULID or title) as written.
    pub target: String,
    /// Embed vs plain reference.
    pub kind: LinkKind,
}

/// A resolved neighbour of a block (one end of an edge), with a display title and the edge kind.
/// Used by [`PageView`] to describe a block's incoming (`backlinks`) and outgoing (`links_out`)
/// relationships without making the caller issue separate lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinkCrumb {
    /// The neighbour block's id.
    pub id: BlockId,
    /// The neighbour's display title (falls back to its id when untitled).
    pub title: String,
    /// Whether the edge is an embed (`![[…]]`) or a plain reference (`[[…]]`).
    pub kind: LinkKind,
}

/// A rich, self-contained read of a single block: its record (content + metadata), where it lives
/// (`lineage`), and its direct relationships in both directions (`backlinks` in, `links_out` out).
/// One `PageView` answers "show me this block and everything around it" so clients don't need
/// separate read/render/lineage/backlink calls.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PageView {
    /// The block record. `content` reflects the requested view (raw body, a rendered
    /// transclusion-resolved render, or a line range).
    pub block: BlockRecord,
    /// Where the block sits in the embed DAG: whether it is a root, its depth, direct embed
    /// parents, and the root page(s) it ultimately lives on.
    pub lineage: crate::vault::Lineage,
    /// Blocks that point **at** this one (incoming embeds + references), kind-tagged.
    pub backlinks: Vec<LinkCrumb>,
    /// Blocks this one points **to** (outgoing embeds + references that resolved), kind-tagged.
    pub links_out: Vec<LinkCrumb>,
}

/// A keyword/tag/lang search request.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct SearchQuery {
    /// Full-text query (FTS). `None` matches everything (subject to filters).
    pub text: Option<String>,
    /// Query embedding for semantic search; fused with keyword via RRF when both present.
    pub vector: Option<Vec<f32>>,
    /// The embedding model that produced `vector`; only same-model vectors are compared.
    pub vector_model: Option<String>,
    /// Tags required by **hierarchical** match (AND): a query matches a tag where it appears as a
    /// contiguous run of whole `/`-segments — as the exact tag, or at the start, middle, or end of
    /// a path. So `kusto` matches `kusto`, `kusto/workersystemstats`, `a/kusto`, and `a/kusto/b`;
    /// `df` matches `kusto/workersystemstats/df` — but neither matches `kustonomicon` (boundaries
    /// are anchored on `/` or the path ends).
    pub tags: Vec<String>,
    /// Tags required by **exact** match (AND) — the opt-out from hierarchical matching (`tag:NAME$`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub tags_exact: Vec<String>,
    /// Required fenced-code language.
    pub lang: Option<String>,
    /// Keep only blocks **created** on/after this RFC 3339 UTC instant (inclusive).
    pub created_after: Option<String>,
    /// Keep only blocks **created** strictly before this RFC 3339 UTC instant.
    pub created_before: Option<String>,
    /// Keep only blocks **updated** on/after this RFC 3339 UTC instant (inclusive).
    pub updated_after: Option<String>,
    /// Keep only blocks **updated** strictly before this RFC 3339 UTC instant (the staleness
    /// filter). A block with no `updated:` time does not match an updated bound.
    pub updated_before: Option<String>,
    /// Keep only blocks that **have** a property with each of these keys (case-insensitive, AND).
    /// Key presence only — no value comparison. The metadata-completeness filter.
    pub has_prop: Vec<String>,
    /// Keep only blocks that **lack** a property with each of these keys (case-insensitive). The
    /// metadata-gap filter — e.g. atoms missing a `source`. Unambiguous because mkb never stores
    /// an empty-valued property: a key is either present with a real value, or absent.
    pub lacks_prop: Vec<String>,
    /// Max results. `0` is treated as the default (10).
    pub limit: usize,
}

impl SearchQuery {
    /// A query for plain text.
    pub fn text(q: impl Into<String>) -> SearchQuery {
        SearchQuery {
            text: Some(q.into()),
            ..Default::default()
        }
    }

    /// Parse a free-text query string with inline operators into a structured [`SearchQuery`].
    ///
    /// This is the **single source of truth** for mkb's search-operator syntax, so every
    /// surface (the desktop search box, the CLI, an MCP raw query) parses it identically rather
    /// than re-implementing it. Recognised operators (case-insensitive keys):
    ///
    /// - `tag:NAME` or `#NAME` — require the tag `NAME` (repeatable; all required, AND). Matching
    ///   is **hierarchical**: `tag:kusto` matches `kusto` and any path where `kusto` is a whole
    ///   `/`-segment (`kusto/a`, `a/kusto`, `a/kusto/b`), and a multi-segment `tag:doc/readme`
    ///   matches that contiguous run anywhere (`a/doc/readme/b`). Append `$` for an **exact** match:
    ///   `tag:kusto$` matches only the `kusto` tag itself (the `#` shorthand is always hierarchical).
    /// - `lang:NAME` or `code:NAME` — require a fenced code block in language `NAME`.
    /// - `created:after:DATE` / `created:before:DATE` — bound by creation time.
    /// - `updated:after:DATE` / `updated:before:DATE` — bound by last-modified time. `DATE` is a
    ///   `YYYY-MM-DD` date or a full RFC 3339 timestamp; an unparsable value is ignored.
    /// - `has:KEY` / `missing:KEY` — require a *property* named `KEY` to be present / absent.
    ///   Operates on open-ended properties only, not managed fields (`title`/`tags`/`locked`/
    ///   `created`/`updated`), which have their own filters; `has:tags` matches nothing and
    ///   `missing:tags` matches everything.
    ///
    /// Everything else becomes the free-text (FTS) part. A leading `#` is treated as a tag only
    /// when it looks like a tag token (`#word`), so Markdown headings pasted into the box still
    /// search as text. A **double-quoted** span in the free text is preserved verbatim and becomes
    /// an FTS5 *phrase* (its words must match in sequence); bare words keep their OR semantics.
    /// Returns a query whose `text` is `None` when no free text remains.
    pub fn parse(input: &str) -> SearchQuery {
        let mut tags: Vec<String> = Vec::new();
        let mut tags_exact: Vec<String> = Vec::new();
        let mut lang: Option<String> = None;
        let mut q = SearchQuery::default();
        let mut words: Vec<&str> = Vec::new();

        for token in input.split_whitespace() {
            if let Some(rest) = strip_ci_prefix(token, "tag:") {
                // A trailing `$` opts out of subtree matching (exact tag only).
                match rest.strip_suffix('$') {
                    Some(exact) => push_unique(&mut tags_exact, exact),
                    None => push_unique(&mut tags, rest),
                }
            } else if let Some(rest) = strip_ci_prefix(token, "lang:") {
                set_lang(&mut lang, rest);
            } else if let Some(rest) = strip_ci_prefix(token, "code:") {
                set_lang(&mut lang, rest);
            } else if let Some(rest) = strip_ci_prefix(token, "created:after:") {
                q.created_after = crate::clock::parse_query_date(rest);
            } else if let Some(rest) = strip_ci_prefix(token, "created:before:") {
                q.created_before = crate::clock::parse_query_date(rest);
            } else if let Some(rest) = strip_ci_prefix(token, "updated:after:") {
                q.updated_after = crate::clock::parse_query_date(rest);
            } else if let Some(rest) = strip_ci_prefix(token, "updated:before:") {
                q.updated_before = crate::clock::parse_query_date(rest);
            } else if let Some(rest) = strip_ci_prefix(token, "has:") {
                push_unique(&mut q.has_prop, rest);
            } else if let Some(rest) = strip_ci_prefix(token, "missing:") {
                push_unique(&mut q.lacks_prop, rest);
            } else if let Some(rest) = token.strip_prefix('#') {
                // `#tag` shorthand — only when it's a real tag token (not a bare `#`).
                if !rest.is_empty() && rest.chars().all(is_tag_char) {
                    push_unique(&mut tags, rest);
                } else {
                    words.push(token);
                }
            } else {
                words.push(token);
            }
        }

        q.text = if words.is_empty() {
            None
        } else {
            Some(words.join(" "))
        };
        q.tags = tags;
        q.tags_exact = tags_exact;
        q.lang = lang;
        q
    }

    /// The effective limit (defaulting `0` to 10). A deliberately small default: search results
    /// are the main context consumer for AI clients, and a caller that needs more asks for it
    /// explicitly via `limit`.
    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            10
        } else {
            self.limit
        }
    }

    /// Whether any created/updated date bound is set.
    pub fn has_date_filter(&self) -> bool {
        self.created_after.is_some()
            || self.created_before.is_some()
            || self.updated_after.is_some()
            || self.updated_before.is_some()
    }

    /// Whether `rec` satisfies the created/updated date bounds. Comparison is lexical on the shared
    /// fixed RFC 3339 format (so it is chronological). A `None` timestamp never satisfies a bound
    /// (an unknown time can't be proven in range), so e.g. a never-updated block is excluded by an
    /// `updated_*` filter rather than wrongly matched.
    pub fn matches_dates(&self, rec: &BlockRecord) -> bool {
        fn lower(bound: &Option<String>, val: &Option<String>) -> bool {
            match bound {
                None => true,
                Some(b) => matches!(val, Some(v) if v.as_str() >= b.as_str()),
            }
        }
        fn upper(bound: &Option<String>, val: &Option<String>) -> bool {
            match bound {
                None => true,
                Some(b) => matches!(val, Some(v) if v.as_str() < b.as_str()),
            }
        }
        lower(&self.created_after, &rec.created)
            && upper(&self.created_before, &rec.created)
            && lower(&self.updated_after, &rec.updated)
            && upper(&self.updated_before, &rec.updated)
    }

    /// Whether any property presence/absence (`has`/`missing`) filter is set.
    pub fn has_prop_filter(&self) -> bool {
        !self.has_prop.is_empty() || !self.lacks_prop.is_empty()
    }

    /// Whether `rec` satisfies the property presence/absence filters: it must carry every `has_prop`
    /// key and none of the `lacks_prop` keys (case-insensitive, AND). Key presence only — value is
    /// not considered. Operates on arbitrary properties, not the managed fields
    /// (`title`/`tags`/`locked`/`created`/`updated`).
    pub fn matches_props(&self, rec: &BlockRecord) -> bool {
        self.has_prop.iter().all(|k| rec.prop(k).is_some())
            && self.lacks_prop.iter().all(|k| rec.prop(k).is_none())
    }
}

/// Strip a case-insensitive ASCII prefix, returning the remainder when it matched and is non-empty.
///
/// Compares on **bytes**, never slicing the `str` at a possibly-mid-character boundary: a query
/// token containing a multi-byte UTF-8 char whose bytes happen to land on `prefix.len()` (e.g.
/// `missing:` is 8 bytes) must not panic. The remainder slice is safe because a successful match
/// means the first `prefix.len()` bytes equal the ASCII prefix and are therefore all single-byte
/// (so `prefix.len()` is a valid char boundary).
fn strip_ci_prefix<'a>(token: &'a str, prefix: &str) -> Option<&'a str> {
    let pb = prefix.as_bytes();
    let tb = token.as_bytes();
    if tb.len() >= pb.len() && tb[..pb.len()].eq_ignore_ascii_case(pb) {
        let rest = &token[pb.len()..];
        if rest.is_empty() {
            None
        } else {
            Some(rest)
        }
    } else {
        None
    }
}

fn push_unique(tags: &mut Vec<String>, value: &str) {
    let v = value.to_lowercase();
    if !v.is_empty() && !tags.contains(&v) {
        tags.push(v);
    }
}

fn set_lang(lang: &mut Option<String>, value: &str) {
    if !value.is_empty() {
        *lang = Some(value.to_lowercase());
    }
}

/// Characters allowed in a `#tag` shorthand token.
fn is_tag_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_' || c == '/'
}

/// A single search result.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SearchHit {
    /// The matching block.
    pub block: BlockRecord,
    /// Combined relevance score (higher is better). This is the fused **Reciprocal Rank Fusion**
    /// rank (keyword + semantic ordering), so it is *query-relative* — it orders **this** result
    /// set, and is not an absolute confidence. For an absolute "how close in meaning" read use
    /// `semantic_similarity`.
    pub score: f64,
    /// Absolute semantic closeness — the raw cosine (roughly `0..1`) between the query and this
    /// block, recovered before RRF (which fuses by rank) discards it. Present **only when a vector
    /// match contributed** to this hit; absent (the key is omitted) for keyword-only or filter-only
    /// hits, where its absence is itself the signal "no semantic component here." Unlike `score`
    /// this is comparable across queries, so it — not the number alone — is what a caller reads to
    /// judge "is this the same fact?" (still confirm by reading the block; there is no match floor).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub semantic_similarity: Option<f64>,
    /// Whether this hit matched the **keyword** engine (FTS5/bm25) — i.e. the query terms are
    /// present in its text (after the engine's stemming/tokenization, so not a literal substring).
    /// The one honest bit from the keyword axis: presence is a real yes, so it is emitted **only
    /// when true** and omitted otherwise. Trivially true in a keyword-only search; only informative
    /// when both rankers ran (a hybrid query).
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub keyword_match: bool,
    /// The best-matching passage within the block, if passage-level vectors contributed to the hit.
    /// `(byte_start, byte_end)` into the block body; extract via `body[byte_start..byte_end]`.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub best_passage: Option<(usize, usize)>,
    /// Upward context (which page(s) this block lives on). `None` from the index read path; the
    /// service overlays it from the vault DAG so a hit on a nested block isn't a context-free
    /// fragment. See [`crate::Lineage`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub lineage: Option<crate::Lineage>,
}

/// Lightweight index statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct IndexStats {
    /// Number of indexed blocks.
    pub blocks: usize,
    /// Number of root blocks (not transcluded by anything).
    pub roots: usize,
    /// Number of blocks with a stored embedding.
    pub embedded: usize,
}

/// A tag and how many blocks carry it. Used by the tag browser / discovery surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TagCount {
    /// The tag name.
    pub tag: String,
    /// Number of blocks carrying it.
    pub count: usize,
}

/// An error from an index operation.
#[derive(Debug)]
pub struct IndexError(pub String);

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Error for IndexError {}

impl IndexError {
    /// Wrap any displayable error.
    pub fn new(e: impl fmt::Display) -> IndexError {
        IndexError(e.to_string())
    }
}

/// Convenient result alias.
pub type Result<T> = std::result::Result<T, IndexError>;

/// The storage-agnostic search index. The unit is the block (one file).
pub trait Index {
    /// Upsert a single block plus its resolved outgoing `links`.
    fn reindex_block(&mut self, record: &BlockRecord, links: &[LinkRow]) -> Result<()>;

    /// Remove a block (and its links) from the index.
    fn remove_block(&mut self, id: &BlockId) -> Result<()>;

    /// Remove everything from the index.
    fn clear(&mut self) -> Result<()>;

    /// Keyword/tag/lang search.
    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>>;

    /// Fetch a single block record by id.
    fn block(&self, id: &BlockId) -> Result<Option<BlockRecord>>;

    /// Outgoing links from a block.
    fn links_from(&self, id: &BlockId) -> Result<Vec<LinkRow>>;

    /// Incoming references/transclusions of a block.
    fn backlinks(&self, id: &BlockId) -> Result<Vec<LinkRow>>;

    /// Index statistics.
    fn stats(&self) -> Result<IndexStats>;

    /// All tags present in the index with the number of blocks carrying each, for tag
    /// discovery. Order is unspecified; callers sort as they wish.
    fn tag_counts(&self) -> Result<Vec<TagCount>>;

    /// Store (or replace) the embedding for a block, tagged with the producing `model_id`.
    fn set_embedding(&mut self, _id: &BlockId, _model_id: &str, _vector: &[f32]) -> Result<()> {
        Ok(())
    }

    /// Store passage-level embeddings for a block, replacing any previous passages.
    /// Each entry is `(byte_start, byte_end, vector)`.
    fn set_passage_embeddings(
        &mut self,
        _id: &BlockId,
        _model_id: &str,
        _passages: &[(usize, usize, Vec<f32>)],
    ) -> Result<()> {
        Ok(())
    }

    /// Find the best-matching passage across all blocks for a query vector. Returns
    /// `(block_id, byte_start, byte_end, cosine_similarity)` tuples, best first.
    fn passage_vector_hits(
        &self,
        _query: &SearchQuery,
        _vector: &[f32],
        _limit: usize,
    ) -> Result<Vec<(BlockId, usize, usize, f64)>> {
        Ok(Vec::new())
    }

    /// Whether a block already has a stored embedding.
    fn has_embedding(&self, _id: &BlockId) -> Result<bool> {
        Ok(false)
    }

    /// Block ids that have a whole-block embedding but no passage vectors — need re-ingest to
    /// backfill passage embeddings after an upgrade. Returns an empty vec when fully caught up.
    fn blocks_needing_passage_backfill(&self) -> Result<Vec<BlockId>> {
        Ok(Vec::new())
    }

    /// Persist a block's source-content hash, keyed by a `version` string (the embedder/model id),
    /// so a restarted daemon can skip re-ingesting unchanged blocks. Default: no-op — a
    /// non-persistent index simply forces a full reconcile each start. Must be written *after* the
    /// block's content + embedding so the only crash-failure mode is a missing hash (→ safe
    /// re-ingest), never a hash without its content.
    fn set_content_hash(&mut self, _id: &BlockId, _version: &str, _hash: u64) -> Result<()> {
        Ok(())
    }

    /// Load all persisted content hashes for `version` (`id → hash`). A different `version`
    /// (e.g. a new embedding model) returns no matches, so those blocks are re-ingested — this is
    /// how an embedder change auto-invalidates stale vectors. Default: empty (full reconcile).
    fn content_hashes(&self, _version: &str) -> Result<HashMap<BlockId, u64>> {
        Ok(HashMap::new())
    }

    /// Rebuild the entire index from a vault (clear + reindex every block).
    fn rebuild(&mut self, vault: &Vault) -> Result<()> {
        self.clear()?;
        for block in vault.blocks() {
            let record = BlockRecord::from_block(block, vault.children(&block.id).len());
            let links = block_links(vault, block);
            self.reindex_block(&record, &links)?;
        }
        Ok(())
    }
}

/// Compute the resolved link rows for a block, given a vault for target resolution.
///
/// Shared so every engine extracts edges identically. Each directive becomes one row;
/// unresolved targets keep `target_id = None` (dangling) but are still recorded so the health
/// view can surface them.
pub fn block_links(vault: &Vault, block: &Block) -> Vec<LinkRow> {
    block
        .references()
        .into_iter()
        .map(|r| LinkRow {
            source_id: block.id.clone(),
            target_id: vault.resolve(&r.target),
            target: r.target,
            kind: if r.embed {
                LinkKind::Transcludes
            } else {
                LinkKind::References
            },
        })
        .collect()
}

// ---------- knowledge graph ----------

/// A node in the knowledge graph (one per block).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GraphNode {
    /// Block id.
    pub id: BlockId,
    /// Display title.
    pub title: String,
    /// Incoming edge weight (how often this block is linked to/transcluded).
    pub in_degree: usize,
    /// Outgoing edge weight.
    pub out_degree: usize,
    /// Whether this block is a root (nothing transcludes it).
    pub root: bool,
    /// All tags on the block (frontmatter `tags:` + inline `#tag`), so a client can optionally
    /// surface tags as graph nodes without a second per-block query.
    pub tags: Vec<String>,
}

/// A directed edge between two blocks in the knowledge graph.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GraphEdge {
    /// Source block id.
    pub source: BlockId,
    /// Target block id.
    pub target: BlockId,
    /// Reference vs transclusion.
    pub kind: LinkKind,
}

/// The whole vault rendered as a block-level link graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GraphData {
    /// One node per block.
    pub nodes: Vec<GraphNode>,
    /// Directed edges between blocks (resolved only).
    pub edges: Vec<GraphEdge>,
}

/// Build the block-level knowledge graph from the vault.
pub fn link_graph(vault: &Vault) -> GraphData {
    use std::collections::BTreeMap;

    let mut nodes: BTreeMap<String, GraphNode> = BTreeMap::new();
    for block in vault.blocks() {
        nodes.insert(
            block.id.as_str().to_string(),
            GraphNode {
                id: block.id.clone(),
                title: block.display_title(),
                in_degree: 0,
                out_degree: 0,
                root: false,
                tags: block.tags.clone(),
            },
        );
    }

    let mut edges = Vec::new();
    for block in vault.blocks() {
        for row in block_links(vault, block) {
            let Some(target) = row.target_id else {
                continue;
            };
            if target == block.id {
                continue;
            }
            if let Some(n) = nodes.get_mut(block.id.as_str()) {
                n.out_degree += 1;
            }
            if let Some(n) = nodes.get_mut(target.as_str()) {
                n.in_degree += 1;
            }
            edges.push(GraphEdge {
                source: block.id.clone(),
                target,
                kind: row.kind,
            });
        }
    }
    for id in vault.roots() {
        if let Some(n) = nodes.get_mut(id.as_str()) {
            n.root = true;
        }
    }

    GraphData {
        nodes: nodes.into_values().collect(),
        edges,
    }
}

/// Does `start` reach `goal` by following **transclusion** edges (transitively)?
///
/// This is the reachability test behind cycle *prevention*: creating an embed
/// `source ![[target]]` would close a cycle iff `target` already transcludes its way back to
/// `source`. References (`[[...]]`) are intentionally ignored — only embeds expand at render
/// time, so only embeds can loop. A block trivially reaches itself.
pub fn transclusion_reaches(vault: &Vault, start: &BlockId, goal: &BlockId) -> bool {
    let mut stack = vec![start.clone()];
    let mut seen = HashSet::new();
    while let Some(id) = stack.pop() {
        if &id == goal {
            return true;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        stack.extend(vault.children(&id));
    }
    false
}

// ---------- group-by (sidebar tree views) ----------

/// Which axis to group blocks by when building a [`GroupTree`].
///
/// The two axes differ only in how many values a block contributes:
/// - [`GroupAxis::Property`] reads a single scalar `props` value (0 or 1 per block — a block
///   lands at exactly one node, giving a "single home" filing tree).
/// - [`GroupAxis::Tags`] reads the block's tags (0..N per block — a block lands at every tag,
///   giving a naturally multi-home browse tree).
///
/// Everything else (the `/`-nesting, parent-holds-own-blocks, ordering) is shared, so one
/// engine produces both the property "folder" tree and the tag tree.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GroupAxis {
    /// Group by the block's tags (frontmatter + inline), multi-valued.
    Tags,
    /// Group by a single arbitrary frontmatter property key (scalar, at most one per block).
    Property(String),
}

/// A block reference at a node of a [`GroupTree`] (enough to render a clickable row).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GroupBlockRef {
    /// Block id.
    pub id: BlockId,
    /// Display title.
    pub title: String,
    /// Whether the block is a root (nothing transcludes it) — for the page/non-page marker.
    pub root: bool,
}

/// One node in a [`GroupTree`]: a single `/`-separated path segment, the blocks filed exactly
/// here, and any child segments below it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GroupNode {
    /// This level's segment (e.g. `Apps` under `Desktop/Apps`).
    pub segment: String,
    /// The full value path to this node (e.g. `Desktop/Apps`).
    pub full_value: String,
    /// Blocks whose value is exactly `full_value` (i.e. filed at this node, not a descendant).
    pub blocks: Vec<GroupBlockRef>,
    /// Child segments, ordered.
    pub children: Vec<GroupNode>,
}

/// Blocks grouped by an axis and arranged into a `/`-nested tree.
///
/// A pure projection over the vault — no new stored state. Values are normalized at read time
/// only (trimmed, split on `/`, empty segments dropped); the underlying property/tag strings are
/// never rewritten. Blocks with no value on the axis are collected in `unfiled` (so they stay
/// browsable — you can find and file them — not just counted).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GroupTree {
    /// Top-level nodes, ordered.
    pub roots: Vec<GroupNode>,
    /// Blocks carrying no value on this axis (would render under an "Unfiled" bucket), ordered.
    pub unfiled: Vec<GroupBlockRef>,
}

/// Split a raw axis value into clean path segments: trim the whole string and each segment,
/// drop empties so `"/a"`, `"a/"`, `"a//b"`, and `"  a / b "` all normalize sensibly. Returns an
/// empty vec when nothing usable remains (the block is then treated as unfiled for that value).
fn group_segments(value: &str) -> Vec<String> {
    value
        .split('/')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Insert a block at the node addressed by `segments`, creating intermediate nodes as needed.
fn attach_or_create(roots: &mut Vec<GroupNode>, segments: &[String], block: &GroupBlockRef) {
    let mut level = roots;
    let mut prefix = String::new();
    for (i, seg) in segments.iter().enumerate() {
        if prefix.is_empty() {
            prefix = seg.clone();
        } else {
            prefix.push('/');
            prefix.push_str(seg);
        }
        // Find-or-create the child for this segment (case-insensitive grouping is a future
        // refinement; v1 groups on the exact segment string).
        let idx = match level.iter().position(|n| n.segment == *seg) {
            Some(i) => i,
            None => {
                level.push(GroupNode {
                    segment: seg.clone(),
                    full_value: prefix.clone(),
                    blocks: Vec::new(),
                    children: Vec::new(),
                });
                level.len() - 1
            }
        };
        if i + 1 == segments.len() {
            level[idx].blocks.push(block.clone());
        } else {
            level = &mut level[idx].children;
        }
    }
}
/// then id) so the tree is deterministic regardless of vault iteration order.
fn group_sort(nodes: &mut [GroupNode]) {
    nodes.sort_by(|a, b| {
        a.segment
            .to_lowercase()
            .cmp(&b.segment.to_lowercase())
            .then_with(|| a.segment.cmp(&b.segment))
    });
    for n in nodes.iter_mut() {
        n.blocks.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        group_sort(&mut n.children);
    }
}

/// Build a [`GroupTree`] from the vault for the given axis.
///
/// Pure read projection: no writes, no validation. A block contributes 0..1 values for
/// [`GroupAxis::Property`] (scalar) or 0..N for [`GroupAxis::Tags`]; each value is `/`-split into
/// nested nodes and the block is filed at its leaf. Blocks with no usable value are counted in
/// `unfiled`. Output is fully ordered.
pub fn group_blocks_by(vault: &Vault, axis: &GroupAxis) -> GroupTree {
    let roots: HashSet<BlockId> = vault.roots().into_iter().collect();
    let mut tree = GroupTree::default();

    for block in vault.blocks() {
        let bref = GroupBlockRef {
            id: block.id.clone(),
            title: block.display_title(),
            root: roots.contains(&block.id),
        };
        let values: Vec<String> = match axis {
            GroupAxis::Tags => block.tags.clone(),
            GroupAxis::Property(key) => block
                .props
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| vec![v.clone()])
                .unwrap_or_default(),
        };
        // Each value yields segments; a block with no value (or only empty segments) is unfiled.
        let placements: Vec<Vec<String>> = values
            .iter()
            .map(|v| group_segments(v))
            .filter(|segs| !segs.is_empty())
            .collect();
        if placements.is_empty() {
            tree.unfiled.push(bref);
            continue;
        }
        for segments in placements {
            attach_or_create(&mut tree.roots, &segments, &bref);
        }
    }

    group_sort(&mut tree.roots);
    tree.unfiled.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    tree
}

// ---------- hierarchy (composition tree: roots → embeds/links) ----------

/// How a child block hangs off its parent in a [`HierTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HierEdge {
    /// `![[ ]]` — the child is transcluded (composed) into the parent.
    Embed,
    /// `[[ ]]` — the child is referenced ("see also") by the parent.
    Reference,
}

/// A node in the composition hierarchy: a block, the edge by which it hangs off its parent
/// (`None` at the top level), and its own children.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HierNode {
    /// Block id.
    pub id: BlockId,
    /// Display title.
    pub title: String,
    /// Whether the block is a root (nothing transcludes it).
    pub root: bool,
    /// The edge from the parent (`None` for top-level roots).
    pub edge: Option<HierEdge>,
    /// Child blocks (embeds then references), each via its edge.
    pub children: Vec<HierNode>,
    /// True when this block already appears among its own ancestors on this path: it is shown but
    /// NOT expanded, so reference cycles (`A → B → A`) can't loop forever.
    pub truncated: bool,
}

/// The vault as a composition tree: roots at the top, each block expandable into the blocks it
/// **embeds** (`![[ ]]`) and **links** (`[[ ]]`), distinguished by [`HierEdge`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HierTree {
    /// Top-level nodes (the roots), ordered by title.
    pub roots: Vec<HierNode>,
}

/// Build a [`HierNode`] for `id`, recursing into its embeds+links while guarding against cycles.
///
/// `ancestors` holds the ids on the current path: if `id` is already among them the node is
/// emitted with `truncated = true` and not expanded (so a reference loop terminates). Multi-parent
/// blocks (reached by several distinct paths) are intentionally shown under each parent.
fn hier_node(
    vault: &Vault,
    id: &BlockId,
    edge: Option<HierEdge>,
    ancestors: &mut Vec<BlockId>,
    roots: &HashSet<BlockId>,
) -> HierNode {
    let title = vault
        .block(id)
        .map(|b| b.display_title())
        .unwrap_or_else(|| id.to_string());
    let mut node = HierNode {
        id: id.clone(),
        title,
        root: roots.contains(id),
        edge,
        children: Vec::new(),
        truncated: false,
    };
    if ancestors.contains(id) {
        node.truncated = true;
        return node;
    }
    let Some(block) = vault.block(id) else {
        return node;
    };
    // Collect resolved children, deduped by target (an embed wins over a plain reference to the
    // same block), then ordered embeds-first and alphabetically.
    let mut kinds: Vec<(BlockId, HierEdge)> = Vec::new();
    for row in block_links(vault, block) {
        let Some(target) = row.target_id else {
            continue;
        };
        if &target == id {
            continue;
        }
        let edge = match row.kind {
            LinkKind::Transcludes => HierEdge::Embed,
            LinkKind::References => HierEdge::Reference,
        };
        match kinds.iter_mut().find(|(t, _)| *t == target) {
            Some(existing) => {
                if edge == HierEdge::Embed {
                    existing.1 = HierEdge::Embed;
                }
            }
            None => kinds.push((target, edge)),
        }
    }

    ancestors.push(id.clone());
    let children: Vec<HierNode> = kinds
        .into_iter()
        .map(|(target, edge)| hier_node(vault, &target, Some(edge), ancestors, roots))
        .collect();
    ancestors.pop();

    // Children stay in DOCUMENT ORDER (the order the embeds/links appear in the body), not
    // alphabetical — an index/collection block's authored ordering is meaningful and should be
    // preserved. The embed-vs-reference distinction is carried by `edge`, not by sorting.
    node.children = children;
    node
}

/// Build the composition [`HierTree`] for the whole vault: roots at the top, each expandable into
/// the blocks it embeds and links. A pure read projection (no stored state). Reference cycles are
/// broken by an ancestor-path guard (see [`hier_node`]).
pub fn hierarchy_tree(vault: &Vault) -> HierTree {
    let roots: HashSet<BlockId> = vault.roots().into_iter().collect();
    let mut nodes: Vec<HierNode> = vault
        .roots()
        .iter()
        .map(|id| hier_node(vault, id, None, &mut Vec::new(), &roots))
        .collect();
    nodes.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    HierTree { roots: nodes }
}

/// Fuse keyword and vector rankings into one ordering via Reciprocal Rank Fusion (RRF).
///
/// `keyword` and `vector` are each `(BlockId, _)` lists already sorted best-first. RRF is
/// robust to incomparable score scales (FTS rank vs cosine distance). Returns ids sorted by
/// fused score desc.
pub fn reciprocal_rank_fusion(
    keyword: &[BlockId],
    vector: &[BlockId],
    k: f64,
) -> Vec<(BlockId, f64)> {
    let mut scores: HashMap<BlockId, f64> = HashMap::new();
    for (rank, id) in keyword.iter().enumerate() {
        *scores.entry(id.clone()).or_insert(0.0) += 1.0 / (k + (rank as f64) + 1.0);
    }
    for (rank, id) in vector.iter().enumerate() {
        *scores.entry(id.clone()).or_insert(0.0) += 1.0 / (k + (rank as f64) + 1.0);
    }
    let mut fused: Vec<(BlockId, f64)> = scores.into_iter().collect();
    fused.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    fused
}

/// In-memory [`Index`] for tests across the workspace.
#[doc(hidden)]
pub mod testing {
    use super::*;
    use std::collections::HashMap;

    /// A simple in-memory index: enough for unit tests, no FTS/vectors.
    #[derive(Default)]
    pub struct MemIndex {
        blocks: HashMap<BlockId, BlockRecord>,
        links: HashMap<BlockId, Vec<LinkRow>>,
        embeddings: HashMap<BlockId, (String, Vec<f32>)>,
    }

    impl Index for MemIndex {
        fn reindex_block(&mut self, record: &BlockRecord, links: &[LinkRow]) -> Result<()> {
            self.blocks.insert(record.id.clone(), record.clone());
            self.links.insert(record.id.clone(), links.to_vec());
            Ok(())
        }

        fn remove_block(&mut self, id: &BlockId) -> Result<()> {
            self.blocks.remove(id);
            self.links.remove(id);
            self.embeddings.remove(id);
            Ok(())
        }

        fn clear(&mut self) -> Result<()> {
            self.blocks.clear();
            self.links.clear();
            self.embeddings.clear();
            Ok(())
        }

        fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>> {
            let needle = query.text.as_deref().unwrap_or("").to_lowercase();
            let mut hits: Vec<SearchHit> = self
                .blocks
                .values()
                .filter(|b| {
                    (needle.is_empty() || b.content.to_lowercase().contains(&needle))
                        && query
                            .tags
                            .iter()
                            .all(|t| b.tags.iter().any(|x| x.eq_ignore_ascii_case(t)))
                        && query
                            .lang
                            .as_ref()
                            .map(|l| b.langs.iter().any(|x| x.eq_ignore_ascii_case(l)))
                            .unwrap_or(true)
                })
                .map(|b| SearchHit {
                    block: b.clone(),
                    score: 1.0,
                    semantic_similarity: None,
                    keyword_match: !needle.is_empty(),
                    best_passage: None,
                    lineage: None,
                })
                .collect();
            hits.sort_by(|a, b| a.block.id.as_str().cmp(b.block.id.as_str()));
            hits.truncate(query.effective_limit());
            Ok(hits)
        }

        fn block(&self, id: &BlockId) -> Result<Option<BlockRecord>> {
            Ok(self.blocks.get(id).cloned())
        }

        fn links_from(&self, id: &BlockId) -> Result<Vec<LinkRow>> {
            Ok(self.links.get(id).cloned().unwrap_or_default())
        }

        fn backlinks(&self, id: &BlockId) -> Result<Vec<LinkRow>> {
            let mut out = Vec::new();
            for rows in self.links.values() {
                for r in rows {
                    if r.target_id.as_ref() == Some(id) {
                        out.push(r.clone());
                    }
                }
            }
            Ok(out)
        }

        fn stats(&self) -> Result<IndexStats> {
            Ok(IndexStats {
                blocks: self.blocks.len(),
                roots: 0,
                embedded: self.embeddings.len(),
            })
        }

        fn tag_counts(&self) -> Result<Vec<TagCount>> {
            let mut counts: HashMap<String, usize> = HashMap::new();
            for b in self.blocks.values() {
                for t in &b.tags {
                    *counts.entry(t.clone()).or_insert(0) += 1;
                }
            }
            let mut out: Vec<TagCount> = counts
                .into_iter()
                .map(|(tag, count)| TagCount { tag, count })
                .collect();
            out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
            Ok(out)
        }

        fn set_embedding(&mut self, id: &BlockId, model_id: &str, vector: &[f32]) -> Result<()> {
            self.embeddings
                .insert(id.clone(), (model_id.to_string(), vector.to_vec()));
            Ok(())
        }

        fn has_embedding(&self, id: &BlockId) -> Result<bool> {
            Ok(self.embeddings.contains_key(id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault_with(blocks: &[(&str, &str)]) -> (Vault, Vec<BlockId>) {
        let mut v = Vault::new();
        let mut ids = Vec::new();
        for (_, src) in blocks {
            let id = BlockId::generate();
            v.insert_source(id.clone(), src);
            ids.push(id);
        }
        (v, ids)
    }

    #[test]
    fn effective_limit_defaults_to_ten_and_honors_explicit_values() {
        // `0` means "caller expressed no preference" → the small context-safe default.
        let q = SearchQuery::default();
        assert_eq!(q.effective_limit(), 10);
        // An explicit limit always wins, including values below the default.
        let q = SearchQuery {
            limit: 25,
            ..Default::default()
        };
        assert_eq!(q.effective_limit(), 25);
        let q = SearchQuery {
            limit: 1,
            ..Default::default()
        };
        assert_eq!(q.effective_limit(), 1);
    }

    #[test]
    fn block_links_resolve_and_classify() {
        let mut v = Vault::new();
        let target = BlockId::generate();
        let src = BlockId::generate();
        v.insert_source(target.clone(), "---\ntitle: T\n---\nx\n");
        v.insert_source(
            src.clone(),
            &format!("ref [[{target}]] embed ![[{target}]]\n"),
        );
        let rows = block_links(&v, v.block(&src).unwrap());
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .any(|r| r.kind == LinkKind::References && r.target_id == Some(target.clone())));
        assert!(rows
            .iter()
            .any(|r| r.kind == LinkKind::Transcludes && r.target_id == Some(target.clone())));
    }

    #[test]
    fn dangling_target_is_recorded() {
        let (v, ids) = vault_with(&[("a", "see [[ghost-block]]\n")]);
        let rows = block_links(&v, v.block(&ids[0]).unwrap());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target_id, None);
        assert_eq!(rows[0].target, "ghost-block");
    }

    #[test]
    fn graph_counts_degrees_and_roots() {
        let mut v = Vault::new();
        let child = BlockId::generate();
        let parent = BlockId::generate();
        v.insert_source(child.clone(), "---\ntitle: Child\n---\nx\n");
        v.insert_source(parent.clone(), &format!("![[{child}]]\n"));
        let g = link_graph(&v);
        assert_eq!(g.nodes.len(), 2);
        let cn = g.nodes.iter().find(|n| n.id == child).unwrap();
        assert_eq!(cn.in_degree, 1);
        assert!(!cn.root);
        let pn = g.nodes.iter().find(|n| n.id == parent).unwrap();
        assert!(pn.root);
        assert_eq!(pn.out_degree, 1);
    }

    #[test]
    fn graph_nodes_carry_tags() {
        let mut v = Vault::new();
        let id = BlockId::generate();
        v.insert_source(
            id.clone(),
            "---\ntitle: Tagged\ntags: [alpha, beta]\n---\nbody #gamma\n",
        );
        let g = link_graph(&v);
        let n = g.nodes.iter().find(|n| n.id == id).unwrap();
        // Both frontmatter tags and the inline #tag are surfaced so a client can build tag nodes.
        assert!(n.tags.contains(&"alpha".to_string()));
        assert!(n.tags.contains(&"beta".to_string()));
        assert!(n.tags.contains(&"gamma".to_string()));
    }

    // ---------- group-by ----------

    /// Find a node by its `/`-joined full value in a (sub)tree.
    fn find_node<'a>(nodes: &'a [GroupNode], full: &str) -> Option<&'a GroupNode> {
        for n in nodes {
            if n.full_value == full {
                return Some(n);
            }
            if full.starts_with(&format!("{}/", n.full_value)) {
                if let Some(found) = find_node(&n.children, full) {
                    return Some(found);
                }
            }
        }
        None
    }

    #[test]
    fn group_by_property_nests_on_slash_single_home() {
        let mut v = Vault::new();
        let a = BlockId::generate();
        let b = BlockId::generate();
        v.insert_source(
            a.clone(),
            "---\ntitle: Raycast\npath: Desktop/Apps\n---\nx\n",
        );
        v.insert_source(
            b.clone(),
            "---\ntitle: Launchd\npath: Desktop/Services\n---\nx\n",
        );
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        // One top-level "Desktop" with two children, each holding its one block.
        assert_eq!(t.roots.len(), 1);
        assert_eq!(t.roots[0].segment, "Desktop");
        let apps = find_node(&t.roots, "Desktop/Apps").unwrap();
        assert_eq!(apps.blocks.len(), 1);
        assert_eq!(apps.blocks[0].id, a);
        let svc = find_node(&t.roots, "Desktop/Services").unwrap();
        assert_eq!(svc.blocks.len(), 1);
        assert_eq!(svc.blocks[0].id, b);
        assert_eq!(t.unfiled.len(), 0);
    }

    #[test]
    fn group_by_tags_is_multi_home() {
        let mut v = Vault::new();
        let id = BlockId::generate();
        // A block with two tags lands under BOTH (many-to-many), unlike a scalar property.
        v.insert_source(
            id.clone(),
            "---\ntitle: Both\ntags: [Area/Office, fun]\n---\nx\n",
        );
        let t = group_blocks_by(&v, &GroupAxis::Tags);
        let office = find_node(&t.roots, "Area/Office").unwrap();
        assert_eq!(office.blocks.len(), 1);
        let fun = find_node(&t.roots, "fun").unwrap();
        assert_eq!(fun.blocks.len(), 1);
        assert_eq!(office.blocks[0].id, fun.blocks[0].id);
    }

    #[test]
    fn group_parent_holds_its_own_blocks() {
        let mut v = Vault::new();
        let parent = BlockId::generate();
        let child = BlockId::generate();
        // A block filed exactly at "Desktop" sits at the parent node; another nests below it.
        v.insert_source(parent.clone(), "---\ntitle: P\npath: Desktop\n---\nx\n");
        v.insert_source(child.clone(), "---\ntitle: C\npath: Desktop/Apps\n---\nx\n");
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        let desktop = find_node(&t.roots, "Desktop").unwrap();
        assert_eq!(desktop.blocks.len(), 1, "parent holds its own block");
        assert_eq!(desktop.blocks[0].id, parent);
        let apps = find_node(&t.roots, "Desktop/Apps").unwrap();
        assert_eq!(apps.blocks[0].id, child);
    }

    #[test]
    fn group_drops_empty_and_dirty_segments() {
        let mut v = Vault::new();
        let id = BlockId::generate();
        // Leading/trailing/doubled slashes + whitespace normalize to clean segments.
        v.insert_source(
            id.clone(),
            "---\ntitle: Messy\npath: \" /Desktop// Apps/ \"\n---\nx\n",
        );
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        assert_eq!(t.roots.len(), 1);
        let apps = find_node(&t.roots, "Desktop/Apps").unwrap();
        assert_eq!(apps.blocks.len(), 1);
    }

    #[test]
    fn group_counts_unfiled_when_value_absent_or_empty() {
        let mut v = Vault::new();
        let has = BlockId::generate();
        let missing = BlockId::generate();
        let blank = BlockId::generate();
        v.insert_source(has.clone(), "---\ntitle: A\npath: Home\n---\nx\n");
        v.insert_source(missing.clone(), "---\ntitle: B\n---\nx\n");
        v.insert_source(blank.clone(), "---\ntitle: C\npath: \"/// \"\n---\nx\n");
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        assert_eq!(t.roots.len(), 1);
        assert_eq!(t.roots[0].blocks.len(), 1);
        assert_eq!(
            t.unfiled.len(),
            2,
            "missing key + all-empty-segments are unfiled"
        );
    }

    #[test]
    fn group_flat_axis_has_no_nesting() {
        let mut v = Vault::new();
        let a = BlockId::generate();
        let b = BlockId::generate();
        // A property whose values never contain "/" yields a single flat level.
        v.insert_source(a.clone(), "---\ntitle: A\nstatus: draft\n---\nx\n");
        v.insert_source(b.clone(), "---\ntitle: B\nstatus: done\n---\nx\n");
        let t = group_blocks_by(&v, &GroupAxis::Property("status".into()));
        assert_eq!(t.roots.len(), 2);
        assert!(t.roots.iter().all(|n| n.children.is_empty()));
        // Sorted case-insensitively: "done" before "draft".
        assert_eq!(t.roots[0].segment, "done");
        assert_eq!(t.roots[1].segment, "draft");
    }

    #[test]
    fn group_ordering_is_deterministic() {
        let mut v = Vault::new();
        // Insert out of order; output must be sorted by segment then block title.
        let zeb = BlockId::generate();
        let app = BlockId::generate();
        let mid = BlockId::generate();
        v.insert_source(zeb.clone(), "---\ntitle: Zebra\npath: Animals\n---\nx\n");
        v.insert_source(app.clone(), "---\ntitle: Apple\npath: Animals\n---\nx\n");
        v.insert_source(mid.clone(), "---\ntitle: M\npath: Bots\n---\nx\n");
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        assert_eq!(t.roots[0].segment, "Animals");
        assert_eq!(t.roots[1].segment, "Bots");
        // Blocks within "Animals" sorted by title: Apple before Zebra.
        assert_eq!(t.roots[0].blocks[0].title, "Apple");
        assert_eq!(t.roots[0].blocks[1].title, "Zebra");
    }

    #[test]
    fn group_marks_root_blocks() {
        let mut v = Vault::new();
        let parent = BlockId::generate();
        let child = BlockId::generate();
        // child is transcluded by parent → not a root; both filed under the same path.
        v.insert_source(
            parent.clone(),
            &format!("---\ntitle: P\npath: Docs\n---\n![[{child}]]\n"),
        );
        v.insert_source(child.clone(), "---\ntitle: C\npath: Docs\n---\nleaf\n");
        let t = group_blocks_by(&v, &GroupAxis::Property("path".into()));
        let docs = find_node(&t.roots, "Docs").unwrap();
        let p = docs.blocks.iter().find(|b| b.id == parent).unwrap();
        let c = docs.blocks.iter().find(|b| b.id == child).unwrap();
        assert!(p.root);
        assert!(!c.root);
    }

    // ---------- hierarchy ----------

    #[test]
    fn hierarchy_roots_expand_into_embeds_and_links() {
        let mut v = Vault::new();
        let root = BlockId::generate();
        let emb = BlockId::generate();
        let lnk = BlockId::generate();
        v.insert_source(emb.clone(), "---\ntitle: Embedded\n---\nx\n");
        v.insert_source(lnk.clone(), "---\ntitle: Linked\n---\nx\n");
        v.insert_source(
            root.clone(),
            &format!("---\ntitle: Root\n---\n![[{emb}]] and [[{lnk}]]\n"),
        );
        let t = hierarchy_tree(&v);
        // `lnk` is referenced (not transcluded) so it's still a root → appears at top level too.
        // Top level = roots = Root + Linked (Embedded is transcluded, so not a root).
        let top: Vec<&str> = t.roots.iter().map(|n| n.title.as_str()).collect();
        assert!(top.contains(&"Root"));
        assert!(top.contains(&"Linked"));
        assert!(!top.contains(&"Embedded"));
        let rn = t.roots.iter().find(|n| n.title == "Root").unwrap();
        assert!(rn.edge.is_none(), "top-level node has no parent edge");
        // Children stay in document order: the body is "![[emb]] and [[lnk]]", so embed then ref.
        assert_eq!(rn.children.len(), 2);
        assert_eq!(rn.children[0].title, "Embedded");
        assert_eq!(rn.children[0].edge, Some(HierEdge::Embed));
        assert_eq!(rn.children[1].title, "Linked");
        assert_eq!(rn.children[1].edge, Some(HierEdge::Reference));
    }

    #[test]
    fn hierarchy_breaks_reference_cycles() {
        let mut v = Vault::new();
        let a = BlockId::generate();
        let b = BlockId::generate();
        // A links B, B links A — a reference cycle. Neither is transcluded, so both are roots.
        v.insert_source(a.clone(), &format!("---\ntitle: A\n---\nsee [[{b}]]\n"));
        v.insert_source(b.clone(), &format!("---\ntitle: B\n---\nsee [[{a}]]\n"));
        let t = hierarchy_tree(&v);
        let an = t.roots.iter().find(|n| n.title == "A").unwrap();
        // A → B → A: the second A is truncated (shown, not expanded) so the walk terminates.
        let bn = &an.children[0];
        assert_eq!(bn.title, "B");
        let a_again = &bn.children[0];
        assert_eq!(a_again.title, "A");
        assert!(a_again.truncated);
        assert!(a_again.children.is_empty());
    }

    #[test]
    fn hierarchy_embed_wins_over_duplicate_reference() {
        let mut v = Vault::new();
        let parent = BlockId::generate();
        let child = BlockId::generate();
        v.insert_source(child.clone(), "---\ntitle: Child\n---\nx\n");
        // Same target both embedded and referenced → one child, edge = Embed.
        v.insert_source(
            parent.clone(),
            &format!("---\ntitle: P\n---\n![[{child}]] and [[{child}]]\n"),
        );
        let t = hierarchy_tree(&v);
        let pn = t.roots.iter().find(|n| n.title == "P").unwrap();
        assert_eq!(pn.children.len(), 1);
        assert_eq!(pn.children[0].edge, Some(HierEdge::Embed));
    }

    #[test]
    fn hierarchy_children_keep_document_order() {
        let mut v = Vault::new();
        let parent = BlockId::generate();
        let zoo = BlockId::generate();
        let apple = BlockId::generate();
        v.insert_source(zoo.clone(), "---\ntitle: Zoo\n---\nx\n");
        v.insert_source(apple.clone(), "---\ntitle: Apple\n---\nx\n");
        // Body embeds Zoo before Apple; the tree must preserve that order, not sort to Apple/Zoo.
        v.insert_source(
            parent.clone(),
            &format!("---\ntitle: P\n---\n![[{zoo}]] then ![[{apple}]]\n"),
        );
        let t = hierarchy_tree(&v);
        let pn = t.roots.iter().find(|n| n.title == "P").unwrap();
        assert_eq!(pn.children[0].title, "Zoo");
        assert_eq!(pn.children[1].title, "Apple");
    }

    #[test]
    fn transclusion_reaches_follows_only_embeds() {
        let mut v = Vault::new();
        let a = BlockId::generate();
        let b = BlockId::generate();
        v.insert_source(a.clone(), &format!("![[{b}]]\n"));
        v.insert_source(b.clone(), "leaf\n");
        assert!(transclusion_reaches(&v, &a, &b));
        assert!(!transclusion_reaches(&v, &b, &a));
        // A reference does NOT count as reachability.
        v.insert_source(b.clone(), &format!("see [[{a}]]\n"));
        assert!(!transclusion_reaches(&v, &b, &a));
    }

    #[test]
    fn rrf_rewards_agreement() {
        let a = BlockId::generate();
        let b = BlockId::generate();
        let c = BlockId::generate();
        let keyword = vec![a.clone(), b.clone()];
        let vector = vec![a.clone(), c.clone()];
        let fused = reciprocal_rank_fusion(&keyword, &vector, 60.0);
        assert_eq!(fused[0].0, a);
        assert!(fused[0].1 > fused[1].1);
    }

    #[test]
    fn parse_plain_text_only() {
        let q = SearchQuery::parse("ingress timeout");
        assert_eq!(q.text.as_deref(), Some("ingress timeout"));
        assert!(q.tags.is_empty());
        assert_eq!(q.lang, None);
    }

    #[test]
    fn parse_extracts_tag_lang_and_text() {
        let q = SearchQuery::parse("tag:k8s lang:Kusto cluster query");
        assert_eq!(q.text.as_deref(), Some("cluster query"));
        assert_eq!(q.tags, vec!["k8s"]);
        // lang is normalised to lowercase.
        assert_eq!(q.lang.as_deref(), Some("kusto"));
    }

    #[test]
    fn parse_hash_shorthand_and_code_alias() {
        let q = SearchQuery::parse("#networking code:rust retry");
        assert_eq!(q.tags, vec!["networking"]);
        assert_eq!(q.lang.as_deref(), Some("rust"));
        assert_eq!(q.text.as_deref(), Some("retry"));
    }

    #[test]
    fn parse_dedupes_tags_and_handles_no_free_text() {
        let q = SearchQuery::parse("tag:k8s #K8S tag:net");
        assert_eq!(q.tags, vec!["k8s", "net"]);
        assert_eq!(q.text, None);
    }

    #[test]
    fn parse_exact_tag_suffix() {
        // `tag:NAME` is a subtree tag; a trailing `$` routes it to the exact list instead.
        let q = SearchQuery::parse("tag:kusto tag:ops$ #net");
        assert_eq!(q.tags, vec!["kusto", "net"], "subtree tags");
        assert_eq!(q.tags_exact, vec!["ops"], "exact tag, `$` stripped");
        assert_eq!(q.text, None);
    }

    #[test]
    fn parse_bare_hash_and_empty_operator_stay_text() {
        // A lone `#` or `tag:` with no value is not an operator — keep it as text.
        let q = SearchQuery::parse("# tag: heading");
        assert_eq!(q.tags, Vec::<String>::new());
        assert_eq!(q.lang, None);
        assert_eq!(q.text.as_deref(), Some("# tag: heading"));
    }

    #[test]
    fn parse_has_and_missing_operators() {
        let q = SearchQuery::parse("provenance has:Source missing:verified");
        assert_eq!(q.text.as_deref(), Some("provenance"));
        assert_eq!(q.has_prop, vec!["source"]); // lowercased
        assert_eq!(q.lacks_prop, vec!["verified"]);
        assert!(q.has_prop_filter());
        // A pure presence/absence query has no free text.
        let q = SearchQuery::parse("missing:source");
        assert_eq!(q.text, None);
        assert_eq!(q.lacks_prop, vec!["source"]);
    }

    #[test]
    fn parse_multibyte_tokens_do_not_panic() {
        // Regression: an operator prefix length landing mid-UTF-8-character must not panic the
        // parser (it would crash the MCP server). These tokens just stay as free text.
        for t in [
            "abcdex€",
            "ha€llo",
            "missing€",
            "updated:before€",
            "naïve café query",
        ] {
            let q = SearchQuery::parse(t);
            // No operator matched; the token survives as text (the point is: it didn't panic).
            assert!(
                q.text.is_some() || q.has_prop_filter() || !q.tags.is_empty() || q.lang.is_some()
            );
        }
        // A genuine operator with a trailing multibyte value still parses without panicking.
        let q = SearchQuery::parse("has:café");
        assert_eq!(q.has_prop, vec!["café"]);
    }

    fn rec_with_props(props: &[(&str, &str)]) -> BlockRecord {
        let mut rec = BlockRecord::from_block(
            &crate::blockfile::parse_block(BlockId::generate(), "body\n"),
            0,
        );
        rec.props = props
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        rec
    }

    #[test]
    fn matches_props_presence_absence_and_anding() {
        let rec = rec_with_props(&[("source", "git"), ("confidence", "0.9")]);
        let has = |k: &str| {
            SearchQuery {
                has_prop: vec![k.to_string()],
                ..Default::default()
            }
            .matches_props(&rec)
        };
        let missing = |k: &str| {
            SearchQuery {
                lacks_prop: vec![k.to_string()],
                ..Default::default()
            }
            .matches_props(&rec)
        };
        assert!(has("source"));
        assert!(has("SOURCE")); // case-insensitive
        assert!(!has("verified"));
        assert!(missing("verified"));
        assert!(!missing("source"));
        // AND across has + missing.
        let mut q = SearchQuery {
            has_prop: vec!["source".into()],
            lacks_prop: vec!["verified".into()],
            ..Default::default()
        };
        assert!(q.matches_props(&rec));
        q.has_prop.push("missing-one".into());
        assert!(!q.matches_props(&rec));
    }
}
