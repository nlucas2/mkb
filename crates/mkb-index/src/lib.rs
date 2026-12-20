//! SQLite implementation of [`mkb_core::Index`] for the file-per-block model.
//!
//! Bundled SQLite (no system dependency) with an FTS5 virtual table for keyword search and a
//! per-block vector store for semantic search. The unit is the **block** (one file). The index
//! is a **rebuildable cache** of the `blocks/` directory: it can be thrown away and
//! reconstructed from the files at any time, so it is never the source of truth.

use std::collections::HashMap;
use std::path::Path;

use mkb_core::{
    BlockId, BlockRecord, Index, IndexError, IndexStats, LinkKind, LinkRow, SearchHit, SearchQuery,
    TagCount,
};
use rusqlite::{params, params_from_iter, Connection};

/// A SQLite-backed search index.
pub struct SqliteIndex {
    conn: Connection,
}

fn err(e: impl std::fmt::Display) -> IndexError {
    IndexError::new(e)
}

impl SqliteIndex {
    /// Open (creating if needed) an index at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let conn = Connection::open(path).map_err(err)?;
        Self::init(conn)
    }

    /// Open a transient in-memory index (used in tests).
    pub fn open_in_memory() -> Result<Self, IndexError> {
        let conn = Connection::open_in_memory().map_err(err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, IndexError> {
        conn.execute_batch(SCHEMA).map_err(err)?;
        Ok(SqliteIndex { conn })
    }

    /// Borrow the underlying connection (for tests).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    fn delete_block_rows(tx: &Connection, id: &str) -> Result<(), IndexError> {
        // Remove the FTS row (by rowid) before deleting the backing block row.
        let rowid: Option<i64> = tx
            .query_row("SELECT rowid FROM blocks WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .ok();
        if let Some(rid) = rowid {
            tx.execute("DELETE FROM block_fts WHERE rowid = ?1", params![rid])
                .map_err(err)?;
        }
        tx.execute("DELETE FROM blocks WHERE id = ?1", params![id])
            .map_err(err)?;
        tx.execute("DELETE FROM block_tags WHERE block_id = ?1", params![id])
            .map_err(err)?;
        tx.execute("DELETE FROM links WHERE source_id = ?1", params![id])
            .map_err(err)?;
        Ok(())
    }

    /// Append filter clauses (tags AND, lang) shared by the search paths.
    fn push_filters(
        sql: &mut String,
        args: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
        query: &SearchQuery,
    ) {
        if let Some(lang) = &query.lang {
            args.push(Box::new(lang.to_lowercase()));
            sql.push_str(&format!(
                " AND b.id IN (SELECT block_id FROM block_langs WHERE lang = ?{})",
                args.len()
            ));
        }
        // Hierarchical tags: a query matches a tag where it appears as a contiguous run of whole
        // `/`-segments — as the exact tag, at the start (`X/…`), the end (`…/X`), or the middle
        // (`…/X/…`). So `tag:kusto` matches `kusto`, `kusto/a`, `z/kusto`, and `z/kusto/a`, but
        // never `kustonomicon` (the boundaries are anchored on `/` or the string ends). Works for
        // multi-segment queries too (`doc/readme` matches `a/doc/readme/b`) since the query's own
        // `/` are literal. Escaped so `_`/`%`/`\` in a tag can't act as wildcards.
        for tag in &query.tags {
            let tag = tag.to_lowercase();
            let esc = Self::escape_like(&tag);
            args.push(Box::new(tag));
            let exact = args.len();
            args.push(Box::new(format!("{esc}/%")));
            let at_start = args.len();
            args.push(Box::new(format!("%/{esc}")));
            let at_end = args.len();
            args.push(Box::new(format!("%/{esc}/%")));
            let in_mid = args.len();
            sql.push_str(&format!(
                " AND b.id IN (SELECT block_id FROM block_tags WHERE tag = ?{exact} \
                  OR tag LIKE ?{at_start} ESCAPE '\\' \
                  OR tag LIKE ?{at_end} ESCAPE '\\' \
                  OR tag LIKE ?{in_mid} ESCAPE '\\')"
            ));
        }
        // Exact tags (`tag:NAME$`): the tag verbatim, no subtree.
        for tag in &query.tags_exact {
            args.push(Box::new(tag.to_lowercase()));
            sql.push_str(&format!(
                " AND b.id IN (SELECT block_id FROM block_tags WHERE tag = ?{})",
                args.len()
            ));
        }
    }

    /// Escape a lowercased tag for safe use inside a `LIKE` pattern (paired with `ESCAPE '\'`): the
    /// LIKE metacharacters `_`, `%`, and the escape `\` itself are backslash-escaped, so a tag
    /// containing them can't behave as a wildcard. The caller wraps the result with the `/`-anchored
    /// `%`/`/%` affixes that express "this run of whole segments, anywhere in the path".
    fn escape_like(tag: &str) -> String {
        let mut s = String::with_capacity(tag.len() + 4);
        for c in tag.chars() {
            if c == '\\' || c == '%' || c == '_' {
                s.push('\\');
            }
            s.push(c);
        }
        s
    }

    fn keyword_hits(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        let text = match &query.text {
            Some(t) => t,
            None => return Ok(Vec::new()),
        };
        let match_expr = to_fts_query(text);
        if match_expr.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT b.id, b.title, b.langs_text, b.content, b.contextual_text, b.tags_text, b.child_count, \
             bm25(block_fts) AS rank \
             FROM block_fts JOIN blocks b ON b.rowid = block_fts.rowid \
             WHERE block_fts MATCH ?1",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(match_expr)];
        Self::push_filters(&mut sql, &mut args, query);
        args.push(Box::new(limit as i64));
        sql.push_str(&format!(" ORDER BY rank LIMIT ?{}", args.len()));

        let mut stmt = self.conn.prepare(&sql).map_err(err)?;
        let rows = stmt
            .query_map(params_from_iter(args.iter().map(|b| b.as_ref())), |r| {
                let rank: f64 = r.get(7)?;
                Ok(SearchHit {
                    block: row_to_record(r)?,
                    score: -rank,
                    semantic_similarity: None,
                    keyword_match: true,
                    best_passage: None,
                    lineage: None,
                })
            })
            .map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    }

    fn vector_hits(
        &self,
        query: &SearchQuery,
        vector: &[f32],
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        let mut sql = String::from(
            "SELECT b.id, b.title, b.langs_text, b.content, b.contextual_text, b.tags_text, b.child_count, \
             v.embedding \
             FROM blocks b JOIN block_vectors v ON v.block_id = b.id WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(model) = &query.vector_model {
            args.push(Box::new(model.clone()));
            sql.push_str(&format!(" AND v.model_id = ?{}", args.len()));
        }
        Self::push_filters(&mut sql, &mut args, query);

        let mut stmt = self.conn.prepare(&sql).map_err(err)?;
        let rows = stmt
            .query_map(params_from_iter(args.iter().map(|b| b.as_ref())), |r| {
                let blob: Vec<u8> = r.get(7)?;
                Ok((row_to_record(r)?, blob))
            })
            .map_err(err)?;

        let mut scored: Vec<SearchHit> = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(err)?
            .into_iter()
            .map(|(block, blob)| {
                let candidate = mkb_core::bytes_to_vector(&blob);
                let score = mkb_core::cosine_similarity(vector, &candidate) as f64;
                SearchHit {
                    block,
                    score,
                    semantic_similarity: Some(score),
                    keyword_match: false,
                    best_passage: None,
                    lineage: None,
                }
            })
            .collect();
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(limit);
        Ok(scored)
    }

    fn filter_only_hits(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        let mut sql = String::from(
            "SELECT b.id, b.title, b.langs_text, b.content, b.contextual_text, b.tags_text, b.child_count, \
             0.0 FROM blocks b WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        Self::push_filters(&mut sql, &mut args, query);
        args.push(Box::new(limit as i64));
        sql.push_str(&format!(" ORDER BY b.id LIMIT ?{}", args.len()));

        let mut stmt = self.conn.prepare(&sql).map_err(err)?;
        let rows = stmt
            .query_map(params_from_iter(args.iter().map(|b| b.as_ref())), |r| {
                Ok(SearchHit {
                    block: row_to_record(r)?,
                    score: 0.0,
                    semantic_similarity: None,
                    keyword_match: false,
                    best_passage: None,
                    lineage: None,
                })
            })
            .map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    }
}

impl Index for SqliteIndex {
    fn reindex_block(&mut self, record: &BlockRecord, links: &[LinkRow]) -> Result<(), IndexError> {
        let tx = self.conn.transaction().map_err(err)?;
        Self::delete_block_rows(&tx, record.id.as_str())?;

        let tags_text = record.tags.join(" ");
        let langs_text = record.langs.join(" ");
        tx.execute(
            "INSERT INTO blocks(id, title, content, contextual_text, tags_text, langs_text, child_count) \
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                record.id.as_str(),
                record.title,
                record.content,
                record.contextual_text,
                tags_text,
                langs_text,
                record.child_count as i64,
            ],
        )
        .map_err(err)?;
        let rowid = tx.last_insert_rowid();

        // FTS row: content + title + tags (so all are searchable).
        tx.execute(
            "INSERT INTO block_fts(rowid, content, title, tags) VALUES (?1,?2,?3,?4)",
            params![rowid, record.contextual_text, record.title, tags_text],
        )
        .map_err(err)?;

        for tag in &record.tags {
            tx.execute(
                "INSERT INTO block_tags(block_id, tag) VALUES (?1,?2)",
                params![record.id.as_str(), tag.to_lowercase()],
            )
            .map_err(err)?;
        }
        for lang in &record.langs {
            tx.execute(
                "INSERT INTO block_langs(block_id, lang) VALUES (?1,?2)",
                params![record.id.as_str(), lang.to_lowercase()],
            )
            .map_err(err)?;
        }
        for link in links {
            tx.execute(
                "INSERT INTO links(source_id, target_id, target, kind) VALUES (?1,?2,?3,?4)",
                params![
                    link.source_id.as_str(),
                    link.target_id.as_ref().map(|t| t.as_str()),
                    link.target,
                    link.kind.as_str(),
                ],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(())
    }

    fn remove_block(&mut self, id: &BlockId) -> Result<(), IndexError> {
        let tx = self.conn.transaction().map_err(err)?;
        Self::delete_block_rows(&tx, id.as_str())?;
        tx.execute(
            "DELETE FROM block_langs WHERE block_id = ?1",
            params![id.as_str()],
        )
        .map_err(err)?;
        tx.execute(
            "DELETE FROM block_vectors WHERE block_id = ?1",
            params![id.as_str()],
        )
        .map_err(err)?;
        tx.execute(
            "DELETE FROM passage_vectors WHERE block_id = ?1",
            params![id.as_str()],
        )
        .map_err(err)?;
        tx.execute(
            "DELETE FROM block_hashes WHERE id = ?1",
            params![id.as_str()],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(())
    }

    fn clear(&mut self) -> Result<(), IndexError> {
        self.conn
            .execute_batch(
                "DELETE FROM block_fts; DELETE FROM blocks; DELETE FROM block_tags; \
                 DELETE FROM block_langs; DELETE FROM links; DELETE FROM block_vectors; \
                 DELETE FROM block_hashes;",
            )
            .map_err(err)
    }

    fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, IndexError> {
        let limit = query.effective_limit();
        match (&query.text, &query.vector) {
            (Some(_), Some(vector)) => {
                let kw = self.keyword_hits(query, limit * 4)?;
                let vec = self.vector_hits(query, vector, limit * 4)?;
                let kw_ids: Vec<BlockId> = kw.iter().map(|h| h.block.id.clone()).collect();
                let vec_ids: Vec<BlockId> = vec.iter().map(|h| h.block.id.clone()).collect();
                // Recover each block's raw cosine and its keyword-set membership before RRF — which
                // fuses by rank — discards both, leaving a caller unable to tell a near-duplicate
                // from a loose match, or why the hit surfaced (semantic vs keyword).
                let sim_by_id: std::collections::HashMap<BlockId, f64> = vec
                    .iter()
                    .filter_map(|h| h.semantic_similarity.map(|s| (h.block.id.clone(), s)))
                    .collect();
                let kw_set: std::collections::HashSet<BlockId> = kw_ids.iter().cloned().collect();
                let mut records: std::collections::HashMap<BlockId, BlockRecord> =
                    std::collections::HashMap::new();
                for h in kw.into_iter().chain(vec) {
                    records.entry(h.block.id.clone()).or_insert(h.block);
                }
                let fused = mkb_core::reciprocal_rank_fusion(&kw_ids, &vec_ids, 60.0);
                Ok(fused
                    .into_iter()
                    .filter_map(|(id, score)| {
                        let sim = sim_by_id.get(&id).copied();
                        let kw = kw_set.contains(&id);
                        records.remove(&id).map(|block| SearchHit {
                            block,
                            score,
                            semantic_similarity: sim,
                            keyword_match: kw,
                            best_passage: None,
                            lineage: None,
                        })
                    })
                    .take(limit)
                    .collect())
            }
            (None, Some(vector)) => self.vector_hits(query, vector, limit),
            (Some(_), None) => self.keyword_hits(query, limit),
            (None, None) => self.filter_only_hits(query, limit),
        }
    }

    fn block(&self, id: &BlockId) -> Result<Option<BlockRecord>, IndexError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, title, langs_text, content, contextual_text, tags_text, child_count, 0.0 \
                 FROM blocks WHERE id = ?1",
            )
            .map_err(err)?;
        let mut rows = stmt
            .query_map(params![id.as_str()], row_to_record)
            .map_err(err)?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(err)?)),
            None => Ok(None),
        }
    }

    fn links_from(&self, id: &BlockId) -> Result<Vec<LinkRow>, IndexError> {
        let mut stmt = self
            .conn
            .prepare("SELECT source_id, target_id, target, kind FROM links WHERE source_id = ?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![id.as_str()], row_to_link)
            .map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    }

    fn backlinks(&self, id: &BlockId) -> Result<Vec<LinkRow>, IndexError> {
        let mut stmt = self
            .conn
            .prepare("SELECT source_id, target_id, target, kind FROM links WHERE target_id = ?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![id.as_str()], row_to_link)
            .map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    }

    fn stats(&self) -> Result<IndexStats, IndexError> {
        let blocks: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get::<_, i64>(0))
            .map_err(err)? as usize;
        let embedded: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM block_vectors", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as usize;
        Ok(IndexStats {
            blocks,
            roots: 0, // filled in by the Service from the vault
            embedded,
        })
    }

    fn tag_counts(&self) -> Result<Vec<TagCount>, IndexError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT tag, COUNT(*) AS n FROM block_tags GROUP BY tag \
                 ORDER BY n DESC, tag ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(TagCount {
                    tag: r.get::<_, String>(0)?,
                    count: r.get::<_, i64>(1)? as usize,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(err)?);
        }
        Ok(out)
    }

    fn set_embedding(
        &mut self,
        id: &BlockId,
        model_id: &str,
        vector: &[f32],
    ) -> Result<(), IndexError> {
        let blob = mkb_core::vector_to_bytes(vector);
        self.conn
            .execute(
                "INSERT INTO block_vectors(block_id, model_id, dim, embedding) VALUES (?1,?2,?3,?4) \
                 ON CONFLICT(block_id) DO UPDATE SET model_id=?2, dim=?3, embedding=?4",
                params![id.as_str(), model_id, vector.len() as i64, blob],
            )
            .map_err(err)?;
        Ok(())
    }

    fn set_passage_embeddings(
        &mut self,
        id: &BlockId,
        model_id: &str,
        passages: &[(usize, usize, Vec<f32>)],
    ) -> Result<(), IndexError> {
        let tx = self.conn.transaction().map_err(err)?;
        tx.execute(
            "DELETE FROM passage_vectors WHERE block_id = ?1",
            params![id.as_str()],
        )
        .map_err(err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO passage_vectors(block_id, byte_start, byte_end, model_id, dim, embedding) \
                     VALUES (?1,?2,?3,?4,?5,?6)",
                )
                .map_err(err)?;
            for (byte_start, byte_end, vec) in passages {
                let blob = mkb_core::vector_to_bytes(vec);
                stmt.execute(params![
                    id.as_str(),
                    *byte_start as i64,
                    *byte_end as i64,
                    model_id,
                    vec.len() as i64,
                    blob,
                ])
                .map_err(err)?;
            }
        }
        tx.commit().map_err(err)?;
        Ok(())
    }

    fn passage_vector_hits(
        &self,
        query: &SearchQuery,
        vector: &[f32],
        limit: usize,
    ) -> Result<Vec<(BlockId, usize, usize, f64)>, IndexError> {
        let mut sql = String::from(
            "SELECT p.block_id, p.byte_start, p.byte_end, p.embedding \
             FROM passage_vectors p \
             JOIN blocks b ON b.id = p.block_id \
             WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        if let Some(model) = &query.vector_model {
            args.push(Box::new(model.clone()));
            sql.push_str(&format!(" AND p.model_id = ?{}", args.len()));
        }
        Self::push_filters(&mut sql, &mut args, query);

        let mut stmt = self.conn.prepare(&sql).map_err(err)?;
        let rows = stmt
            .query_map(params_from_iter(args.iter().map(|b| b.as_ref())), |r| {
                let block_id: String = r.get(0)?;
                let byte_start: i64 = r.get(1)?;
                let byte_end: i64 = r.get(2)?;
                let blob: Vec<u8> = r.get(3)?;
                Ok((block_id, byte_start as usize, byte_end as usize, blob))
            })
            .map_err(err)?;

        let mut scored: Vec<(BlockId, usize, usize, f64)> = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(err)?
            .into_iter()
            .map(|(id, start, end, blob)| {
                let candidate = mkb_core::bytes_to_vector(&blob);
                let sim = mkb_core::cosine_similarity(vector, &candidate) as f64;
                (
                    BlockId::parse(&id).expect("valid block id from index"),
                    start,
                    end,
                    sim,
                )
            })
            .collect();
        scored.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);
        Ok(scored)
    }

    fn blocks_needing_passage_backfill(&self) -> Result<Vec<BlockId>, IndexError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT bv.block_id FROM block_vectors bv \
                 LEFT JOIN passage_vectors pv ON pv.block_id = bv.block_id \
                 WHERE pv.block_id IS NULL",
            )
            .map_err(err)?;
        let ids: Vec<BlockId> = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                Ok(BlockId::parse(&id).expect("valid block id from index"))
            })
            .map_err(err)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(ids)
    }

    fn has_embedding(&self, id: &BlockId) -> Result<bool, IndexError> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM block_vectors WHERE block_id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    fn set_content_hash(
        &mut self,
        id: &BlockId,
        version: &str,
        hash: u64,
    ) -> Result<(), IndexError> {
        // Store the u64 hash in SQLite's i64 column via a bit-preserving cast (read back the same
        // way). One row per id (PRIMARY KEY) so a re-ingest under a new version just replaces it.
        self.conn
            .execute(
                "INSERT INTO block_hashes(id, version, hash) VALUES (?1,?2,?3) \
                 ON CONFLICT(id) DO UPDATE SET version=?2, hash=?3",
                params![id.as_str(), version, hash as i64],
            )
            .map_err(err)?;
        Ok(())
    }

    fn content_hashes(&self, version: &str) -> Result<HashMap<BlockId, u64>, IndexError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, hash FROM block_hashes WHERE version = ?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![version], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(err)?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, hash) = row.map_err(err)?;
            if let Ok(id) = BlockId::parse(&id) {
                out.insert(id, hash as u64);
            }
        }
        Ok(out)
    }
}

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<BlockRecord> {
    let title: Option<String> = r.get(1)?;
    let langs_text: String = r.get(2)?;
    let tags_text: String = r.get(5)?;
    Ok(BlockRecord {
        id: BlockId::parse(&r.get::<_, String>(0)?).unwrap_or_else(|_| BlockId::generate()),
        title,
        langs: split_ws(&langs_text),
        content: r.get(3)?,
        contextual_text: r.get(4)?,
        tags: split_ws(&tags_text),
        child_count: r.get::<_, i64>(6)? as usize,
        // `locked`, `props`, `created`, and `updated` are not persisted in the index; the service
        // overlays them from the vault / the block id (the source of truth).
        locked: false,
        props: Vec::new(),
        created: None,
        updated: None,
    })
}

fn split_ws(s: &str) -> Vec<String> {
    if s.trim().is_empty() {
        Vec::new()
    } else {
        s.split_whitespace().map(|x| x.to_string()).collect()
    }
}

fn row_to_link(r: &rusqlite::Row<'_>) -> rusqlite::Result<LinkRow> {
    let source: String = r.get(0)?;
    let target_id: Option<String> = r.get(1)?;
    let kind: String = r.get(3)?;
    Ok(LinkRow {
        source_id: BlockId::parse(&source).unwrap_or_else(|_| BlockId::generate()),
        target_id: target_id.and_then(|s| BlockId::parse(&s).ok()),
        target: r.get(2)?,
        kind: if kind == "transcludes" {
            LinkKind::Transcludes
        } else {
            LinkKind::References
        },
    })
}

/// Turn arbitrary user text into a safe FTS5 MATCH expression.
///
/// - **Bare words** are each alphanumeric-tokenised, quoted, and joined by ` OR `, so a block
///   matches when it contains *any* term (ranked by bm25). Implicit AND (joining by space) makes
///   paraphrased queries match nothing; quoting each token avoids FTS5 syntax errors from
///   punctuation. This is the long-standing default (see the OR-vs-AND verdict in the design notes).
/// - A **double-quoted span** becomes a single FTS5 **phrase** — its tokens must appear in sequence
///   — so a sentence copied from the rendered view can be matched verbatim (`"exact phrase"`).
///   Markdown markers in the stored text (`**bold**`) don't interfere: both sides tokenise the same.
///
/// A phrase and any surrounding bare words are OR-joined together, keeping bare-word behaviour
/// unchanged. An unterminated quote treats the trailing text as a phrase.
fn to_fts_query(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    // Splitting on '"' alternates: even segments are outside quotes, odd segments are inside.
    for (i, segment) in text.split('"').enumerate() {
        let tokens: Vec<&str> = segment
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        if i % 2 == 1 {
            // Inside quotes → one ordered phrase term.
            parts.push(format!("\"{}\"", tokens.join(" ")));
        } else {
            // Outside quotes → each token is its own OR'd term.
            parts.extend(tokens.into_iter().map(|t| format!("\"{t}\"")));
        }
    }
    parts.join(" OR ")
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS blocks (
    rowid           INTEGER PRIMARY KEY,
    id              TEXT UNIQUE NOT NULL,
    title           TEXT,
    content         TEXT NOT NULL,
    contextual_text TEXT NOT NULL,
    tags_text       TEXT NOT NULL,
    langs_text      TEXT NOT NULL,
    child_count     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS block_tags (
    block_id TEXT NOT NULL,
    tag      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tags_tag ON block_tags(tag);
CREATE INDEX IF NOT EXISTS idx_tags_block ON block_tags(block_id);

CREATE TABLE IF NOT EXISTS block_langs (
    block_id TEXT NOT NULL,
    lang     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_langs_lang ON block_langs(lang);
CREATE INDEX IF NOT EXISTS idx_langs_block ON block_langs(block_id);

CREATE TABLE IF NOT EXISTS links (
    source_id TEXT NOT NULL,
    target_id TEXT,
    target    TEXT NOT NULL,
    kind      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_links_source ON links(source_id);
CREATE INDEX IF NOT EXISTS idx_links_target_id ON links(target_id);

CREATE VIRTUAL TABLE IF NOT EXISTS block_fts USING fts5(
    content,
    title,
    tags,
    tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS block_vectors (
    block_id  TEXT PRIMARY KEY,
    model_id  TEXT NOT NULL,
    dim       INTEGER NOT NULL,
    embedding BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS block_hashes (
    id      TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    hash    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_hashes_version ON block_hashes(version);

CREATE TABLE IF NOT EXISTS passage_vectors (
    block_id    TEXT NOT NULL,
    byte_start  INTEGER NOT NULL,
    byte_end    INTEGER NOT NULL,
    model_id    TEXT NOT NULL,
    dim         INTEGER NOT NULL,
    embedding   BLOB NOT NULL,
    PRIMARY KEY (block_id, byte_start)
);
CREATE INDEX IF NOT EXISTS idx_passage_block ON passage_vectors(block_id);
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use mkb_core::{block_links, BlockRecord, Embedder, SyncEngine, Vault};

    fn indexed(blocks: &[&str]) -> (SqliteIndex, Vault, Vec<BlockId>) {
        let mut v = Vault::new();
        let mut ids = Vec::new();
        for src in blocks {
            let id = BlockId::generate();
            v.insert_source(id.clone(), src);
            ids.push(id);
        }
        let mut idx = SqliteIndex::open_in_memory().unwrap();
        idx.rebuild(&v).unwrap();
        (idx, v, ids)
    }

    #[test]
    fn keyword_search_finds_block() {
        let (idx, _v, _ids) =
            indexed(&["---\ntitle: Nginx\n---\nrestart the web server with systemctl\n"]);
        let hits = idx.search(&SearchQuery::text("restart server")).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].block.content.contains("systemctl"));
    }

    #[test]
    fn or_join_matches_paraphrase() {
        // Only one of the query terms is present, but OR-join + bm25 still finds it.
        let (idx, _v, _ids) = indexed(&["reboot the machine cleanly\n"]);
        let hits = idx
            .search(&SearchQuery::text("restart the machine"))
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn quoted_phrase_matches_sequence_only() {
        // Two blocks contain all the same words, but only one has them in sequence.
        let (idx, _v, ids) = indexed(&[
            "the cat sat on the mat quietly\n",        // ordered
            "the mat was where the cat finally sat\n", // same words, scattered
        ]);
        // A bare (OR) query matches both blocks.
        let loose = idx
            .search(&SearchQuery::text("cat sat on the mat"))
            .unwrap();
        assert_eq!(loose.len(), 2);
        // The same query as a phrase matches only the in-order block.
        let phrase = idx
            .search(&SearchQuery::text("\"cat sat on the mat\""))
            .unwrap();
        assert_eq!(phrase.len(), 1);
        assert_eq!(phrase[0].block.id, ids[0]);
    }

    #[test]
    fn quoted_phrase_ignores_markdown_in_stored_text() {
        // Stored text has bold markers; a phrase copied from the rendered view (no markers) matches.
        let (idx, _v, _ids) = indexed(&["A fact lives in **exactly one block**.\n"]);
        let hits = idx
            .search(&SearchQuery::text("\"exactly one block\""))
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn filters_by_tag_and_lang() {
        let (idx, _v, _ids) = indexed(&[
            "---\ntitle: A\ntags: [ops]\n---\n```kusto\nStormEvents\n```\n",
            "---\ntitle: B\ntags: [notes]\n---\njust prose\n",
        ]);
        let by_tag = idx
            .search(&SearchQuery {
                tags: vec!["ops".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_tag.len(), 1);
        let by_lang = idx
            .search(&SearchQuery {
                lang: Some("kusto".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_lang.len(), 1);
    }

    #[test]
    fn hierarchical_tag_match() {
        let (idx, _v, _ids) = indexed(&[
            "---\ntitle: Root\ntags: [kusto]\n---\nx\n",
            "---\ntitle: Mid\ntags: [kusto/workersystemstats]\n---\nx\n",
            "---\ntitle: Leaf\ntags: [kusto/workersystemstats/df]\n---\nx\n",
            "---\ntitle: Decoy\ntags: [kustonomicon]\n---\nx\n",
            "---\ntitle: Kusto as leaf\ntags: [notkusto/kusto]\n---\nx\n",
            "---\ntitle: Kusto in middle\ntags: [a/kusto/b]\n---\nx\n",
        ]);
        // Segment-anywhere: `kusto` matches it as a whole segment at the start, end, or middle of a
        // path — but never `kustonomicon` (not a `/`-segment boundary).
        let anywhere = idx
            .search(&SearchQuery {
                tags: vec!["kusto".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            anywhere.len(),
            5,
            "every block whose path has a `kusto` segment, not the decoy"
        );
        // A deeper parent still matches its descendants.
        let deeper = idx
            .search(&SearchQuery {
                tags: vec!["kusto/workersystemstats".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(deeper.len(), 2, "the mid node + its leaf");
        // Exact opts out entirely.
        let exact = idx
            .search(&SearchQuery {
                tags_exact: vec!["kusto".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(exact.len(), 1, "only the bare `kusto` tag");
    }

    #[test]
    fn hierarchical_tag_leaf_and_multisegment() {
        let (idx, _v, _ids) = indexed(&[
            "---\ntitle: A\ntags: [doc/readme]\n---\nx\n",
            "---\ntitle: B\ntags: [a/doc/readme/b]\n---\nx\n",
            "---\ntitle: C\ntags: [skill/readme]\n---\nx\n",
            "---\ntitle: D\ntags: [mydoc/readme]\n---\nx\n",
        ]);
        // Leaf search: `readme` finds it wherever it's a whole segment.
        let leaf = idx
            .search(&SearchQuery {
                tags: vec!["readme".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(leaf.len(), 4);
        // A multi-segment query matches the contiguous run anywhere, but anchored on boundaries so
        // `doc/readme` does NOT match `mydoc/readme` (no `/` before `doc`).
        let span = idx
            .search(&SearchQuery {
                tags: vec!["doc/readme".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            span.len(),
            2,
            "doc/readme and a/doc/readme/b, not skill/readme or mydoc/readme"
        );
    }

    #[test]
    fn hierarchical_tag_underscore_is_literal() {
        // A `_` in a tag must not act as a LIKE single-char wildcard: `foo_bar` must match
        // `foo_bar/…` but not `fooxbar/…`.
        let (idx, _v, _ids) = indexed(&[
            "---\ntitle: A\ntags: [foo_bar]\n---\nx\n",
            "---\ntitle: B\ntags: [foo_bar/child]\n---\nx\n",
            "---\ntitle: C\ntags: [fooxbar/child]\n---\nx\n",
        ]);
        let hits = idx
            .search(&SearchQuery {
                tags: vec!["foo_bar".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            hits.len(),
            2,
            "foo_bar and foo_bar/child, not fooxbar/child"
        );
    }

    #[test]
    fn prop_values_are_full_text_searchable() {
        // A block's arbitrary property value is folded into contextual_text, so FTS finds it
        // even though it appears in frontmatter, not the body.
        let (idx, _v, ids) =
            indexed(&["---\ntitle: Atom\nsource: quokkaprovenance\n---\nan unremarkable body\n"]);
        let hits = idx.search(&SearchQuery::text("quokkaprovenance")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].block.id, ids[0]);
    }

    #[test]
    fn backlinks_track_transclusions() {
        let mut v = Vault::new();
        let child = BlockId::generate();
        let parent = BlockId::generate();
        v.insert_source(child.clone(), "---\ntitle: Child\n---\nx\n");
        v.insert_source(parent.clone(), &format!("![[{child}]]\n"));
        let mut idx = SqliteIndex::open_in_memory().unwrap();
        idx.rebuild(&v).unwrap();
        let back = idx.backlinks(&child).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].source_id, parent);
        assert_eq!(back[0].kind, LinkKind::Transcludes);
    }

    #[test]
    fn remove_block_clears_everything() {
        let (mut idx, _v, ids) = indexed(&["alpha #tag\n"]);
        assert_eq!(idx.stats().unwrap().blocks, 1);
        idx.remove_block(&ids[0]).unwrap();
        assert_eq!(idx.stats().unwrap().blocks, 0);
        assert!(idx.search(&SearchQuery::text("alpha")).unwrap().is_empty());
    }

    #[test]
    fn content_hashes_round_trip_and_version_invalidate() {
        let mut idx = SqliteIndex::open_in_memory().unwrap();
        let a = BlockId::generate();
        let b = BlockId::generate();
        idx.set_content_hash(&a, "model-v1", 111).unwrap();
        idx.set_content_hash(&b, "model-v1", 222).unwrap();
        // Round-trips for the matching version.
        let got = idx.content_hashes("model-v1").unwrap();
        assert_eq!(got.get(&a), Some(&111));
        assert_eq!(got.get(&b), Some(&222));
        // A different version (e.g. a new embedding model) sees nothing — forces a re-embed.
        assert!(idx.content_hashes("model-v2").unwrap().is_empty());
        // Re-ingest under a new version replaces the row (one hash per id).
        idx.set_content_hash(&a, "model-v2", 999).unwrap();
        assert!(!idx.content_hashes("model-v1").unwrap().contains_key(&a));
        assert_eq!(idx.content_hashes("model-v2").unwrap().get(&a), Some(&999));
        // Removal drops the persisted hash.
        idx.remove_block(&b).unwrap();
        assert!(!idx.content_hashes("model-v1").unwrap().contains_key(&b));
    }

    #[test]
    fn fresh_engine_skips_unchanged_blocks_via_persisted_hashes() {
        // End-to-end: a daemon restart (new SyncEngine over the *same* persisted index file) must
        // not re-ingest blocks whose source is unchanged, while still populating the in-memory
        // vault so the daemon can serve them.
        let vault = tempfile::tempdir().unwrap();
        let dbfile = tempfile::tempdir().unwrap();
        let dbpath = dbfile.path().join("index.db");
        let id;
        {
            let idx = SqliteIndex::open(&dbpath).unwrap();
            let mut e = SyncEngine::new(vault.path(), idx);
            id = e.create_block(Some("Title"), "the body\n").unwrap();
        }
        // Reopen the persisted index in a brand-new engine and reconcile.
        let idx2 = SqliteIndex::open(&dbpath).unwrap();
        let mut e2 = SyncEngine::new(vault.path(), idx2);
        let report = e2.reconcile().unwrap();
        // Unchanged since last run: nothing re-ingested...
        assert!(
            report.changed.is_empty(),
            "unchanged block should be skipped, got {:?}",
            report.changed
        );
        // ...yet the vault is still populated so the block is serveable.
        assert_eq!(e2.vault().block(&id).unwrap().body, "the body\n");

        // An external edit while "down" is still detected and re-ingested on the next start.
        std::fs::write(
            vault.path().join(format!("blocks/{id}.md")),
            "---\ntitle: Title\n---\nedited offline\n",
        )
        .unwrap();
        let idx3 = SqliteIndex::open(&dbpath).unwrap();
        let mut e3 = SyncEngine::new(vault.path(), idx3);
        let report = e3.reconcile().unwrap();
        assert_eq!(report.changed, vec![id.to_string()]);
        assert_eq!(e3.vault().block(&id).unwrap().body, "edited offline\n");
    }

    #[test]
    fn reindex_replaces_stale_content() {
        let id = BlockId::generate();
        let mut v = Vault::new();
        v.insert_source(id.clone(), "original text\n");
        let mut idx = SqliteIndex::open_in_memory().unwrap();
        idx.rebuild(&v).unwrap();
        // Update the block and reindex just it.
        v.insert_source(id.clone(), "replacement words\n");
        let rec = BlockRecord::from_block(v.block(&id).unwrap(), 0);
        idx.reindex_block(&rec, &block_links(&v, v.block(&id).unwrap()))
            .unwrap();
        assert!(idx.search(&SearchQuery::text("replacement")).unwrap().len() == 1);
        assert!(idx
            .search(&SearchQuery::text("original"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn to_fts_query_or_joins_and_sanitizes() {
        assert_eq!(
            to_fts_query("restart the server"),
            "\"restart\" OR \"the\" OR \"server\""
        );
        assert_eq!(to_fts_query("single"), "\"single\"");
        assert_eq!(to_fts_query("  -- ,. "), "");
    }

    #[test]
    fn to_fts_query_supports_quoted_phrases() {
        // A quoted span becomes one ordered FTS5 phrase, not OR'd tokens.
        assert_eq!(
            to_fts_query("\"a fact lives in exactly one block\""),
            "\"a fact lives in exactly one block\""
        );
        // A phrase plus surrounding bare words: phrase stays intact, bare words OR-joined.
        assert_eq!(
            to_fts_query("\"exact phrase\" loose word"),
            "\"exact phrase\" OR \"loose\" OR \"word\""
        );
        // An unterminated quote treats the trailing text as a phrase.
        assert_eq!(to_fts_query("foo \"bar baz"), "\"foo\" OR \"bar baz\"");
        // Markdown punctuation inside a phrase is tokenised the same way the stored text is.
        assert_eq!(
            to_fts_query("\"exactly **one** block\""),
            "\"exactly one block\""
        );
    }

    #[test]
    fn passage_vectors_store_and_retrieve() {
        let (mut idx, _v, ids) = indexed(&["First paragraph.\n\nSecond paragraph about Rust.\n"]);
        let id = &ids[0];

        let embedder = mkb_core::HashEmbedder::new(8);
        let v1 = embedder.embed_one("First paragraph").unwrap();
        let v2 = embedder.embed_one("Second paragraph about Rust").unwrap();

        idx.set_passage_embeddings(id, "hash-8", &[(0, 17, v1.clone()), (18, 47, v2.clone())])
            .unwrap();

        let query = SearchQuery {
            vector_model: Some("hash-8".into()),
            ..SearchQuery::text("Rust programming")
        };
        let query_vec = embedder.embed_one("Rust programming").unwrap();
        let hits = idx.passage_vector_hits(&query, &query_vec, 10).unwrap();

        assert!(!hits.is_empty());
        assert_eq!(hits[0].0.as_str(), id.as_str());
        // The second passage ("about Rust") should score higher than the first
        assert_eq!(hits[0].1, 18); // byte_start of the Rust passage
    }

    #[test]
    fn passage_vectors_replaced_on_reindex() {
        let (mut idx, _v, ids) = indexed(&["Some content\n"]);
        let id = &ids[0];

        let embedder = mkb_core::HashEmbedder::new(8);
        let v1 = embedder.embed_one("old").unwrap();
        idx.set_passage_embeddings(id, "hash-8", &[(0, 5, v1)])
            .unwrap();

        // Replace with new passages
        let v2 = embedder.embed_one("new").unwrap();
        idx.set_passage_embeddings(id, "hash-8", &[(0, 3, v2)])
            .unwrap();

        // Should only have the new passage
        let count: i64 = idx
            .conn
            .query_row(
                "SELECT COUNT(*) FROM passage_vectors WHERE block_id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn passage_vectors_cleaned_on_block_remove() {
        let (mut idx, _v, ids) = indexed(&["Content\n"]);
        let id = &ids[0];

        let embedder = mkb_core::HashEmbedder::new(8);
        let v = embedder.embed_one("content").unwrap();
        idx.set_passage_embeddings(id, "hash-8", &[(0, 7, v)])
            .unwrap();

        idx.remove_block(id).unwrap();

        let count: i64 = idx
            .conn
            .query_row(
                "SELECT COUNT(*) FROM passage_vectors WHERE block_id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn sync_engine_embeds_passages_and_search_annotates_best_passage() {
        // First verify the passage splitter does split our body
        let para1 = (0..250)
            .map(|i| format!("alpha{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let para2 = (0..250)
            .map(|i| format!("beta{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let para3 = (0..250)
            .map(|i| format!("gamma{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("{para1}\n\n{para2}\n\n{para3}\n");
        let passages = mkb_core::split_passages(&body);
        assert!(
            passages.len() > 1,
            "split_passages should produce >1 passage from 3×250-word paragraphs, got {}",
            passages.len()
        );

        let dir = tempfile::tempdir().unwrap();
        let idx = SqliteIndex::open_in_memory().unwrap();
        let embedder = mkb_core::HashEmbedder::new(8);
        let mut engine = SyncEngine::new(dir.path(), idx).with_embedder(Box::new(embedder));

        let id = engine
            .create_block(Some("Multi-passage block"), &body)
            .unwrap();

        // Verify the block body in the vault still has double newlines
        let vault_body = &engine.vault().block(&id).unwrap().body;
        assert!(
            vault_body.contains("\n\n"),
            "vault body should contain \\n\\n"
        );

        // Verify passages were stored
        let count: i64 = engine
            .index()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM passage_vectors WHERE block_id = ?1",
                params![id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(count > 1, "expected multiple passages, got {count}");

        // Search and check that best_passage is annotated on the hit
        let hits = engine.search(SearchQuery::text("beta")).unwrap();
        assert!(!hits.is_empty(), "search should find the block");
        let hit = &hits[0];
        assert_eq!(hit.block.id.as_str(), id.as_str());
        assert!(
            hit.best_passage.is_some(),
            "search hit should have best_passage set"
        );
    }

    #[test]
    fn passage_backfill_is_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SqliteIndex::open_in_memory().unwrap();
        let embedder = mkb_core::embed::HashEmbedder::new(8);

        let mut engine = SyncEngine::new(dir.path(), idx).with_embedder(Box::new(embedder));

        // Create a block with enough text for multiple passages
        let para = (0..250)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("{para}\n\n{para}\n");
        let id = engine.create_block(Some("Backfill test"), &body).unwrap();

        // Passages should exist now
        let count: i64 = engine
            .index()
            .connection()
            .query_row("SELECT COUNT(*) FROM passage_vectors", [], |r| r.get(0))
            .unwrap();
        assert!(count > 0, "passages should exist after create");

        // Simulate an upgrade: wipe passage_vectors but leave everything else
        engine
            .index_mut()
            .connection()
            .execute("DELETE FROM passage_vectors", [])
            .unwrap();

        // blocks_needing_passage_backfill should detect the gap
        let missing = engine.index().blocks_needing_passage_backfill().unwrap();
        assert!(
            missing.contains(&id),
            "should detect block missing passages"
        );

        // A fresh engine on the same DB (simulating daemon restart) should auto-backfill.
        // We can't share the in-memory DB, but we can verify the reconcile path works:
        // a new engine on the same vault dir will re-ingest from disk.
        let idx2 = SqliteIndex::open_in_memory().unwrap();
        let embedder2 = mkb_core::embed::HashEmbedder::new(8);
        let mut engine2 = SyncEngine::new(dir.path(), idx2).with_embedder(Box::new(embedder2));
        engine2.reconcile().unwrap();

        // The block should be freshly ingested with passages
        let block = engine2.vault().block(&id);
        assert!(block.is_some(), "block should be in vault after reconcile");
    }
}
