//! Trigram index for exact substring and regex search.
//!
//! The semantic / BM25 indexes answer "what is this about?". This one answers
//! "where does this identifier or pattern occur?": overlapping lowercased
//! 3-byte windows, posted per file, with the file's text stored next to them
//! so a match never re-reads the work tree (and so a branch that is not
//! checked out can still be searched).
//!
//! Incremental: the indexing pipeline replaces one file's rows when its
//! content hash changes, and deletes them when the file leaves the index.

use std::collections::BTreeSet;

use duckdb::params;

use crate::error::Result;
use crate::store::Store;

/// Files larger than this are left out of trigram matching. A marker row
/// (hash, empty content, no postings) is still written so the file is not
/// reported stale forever. Matching them would dominate a query, and the
/// semantic index already skips minified sources of this size.
pub const MAX_TRIGRAM_FILE_BYTES: usize = 1_048_576;

/// Rows per `INSERT` of postings. Bounds SQL size while collapsing the
/// hundreds of unique trigrams of a typical source file into a few statements.
const POSTING_BATCH: usize = 128;

/// One indexed file, as the matcher reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrigramFile {
    /// Repo-relative path.
    pub file: String,
    /// Store language (`rust`, `python`, `markdown`, …).
    pub language: String,
    /// `content_hash` of [`Self::content`].
    pub content_hash: String,
    /// The file's UTF-8 text.
    pub content: String,
}

/// Unique lowercased 3-byte trigrams of `text`, each as six hex digits.
///
/// Empty when `text` is shorter than three bytes: such a file is still stored
/// in `trigram_files` and found by the scan fallback, never by a posting
/// intersection.
pub fn trigrams_of(text: &str) -> Vec<String> {
    let bytes: Vec<u8> = text.bytes().map(|b| b.to_ascii_lowercase()).collect();
    if bytes.len() < 3 {
        return Vec::new();
    }
    let mut set = BTreeSet::new();
    for w in bytes.windows(3) {
        set.insert(hex_trigram(w));
    }
    set.into_iter().collect()
}

fn hex_trigram(w: &[u8]) -> String {
    format!("{:02x}{:02x}{:02x}", w[0], w[1], w[2])
}

impl Store {
    /// Replace one file's trigram rows with those of `content`.
    ///
    /// A file larger than [`MAX_TRIGRAM_FILE_BYTES`] is stored as a marker:
    /// the hash matches `file_state` so the row is not stale, the content is
    /// empty and there are no postings, so exact search does not scan it.
    pub fn replace_trigram_file(
        &self,
        repo: &str,
        branch: &str,
        file: &str,
        language: &str,
        content_hash: &str,
        content: &str,
    ) -> Result<()> {
        self.in_transaction(|| {
            self.delete_trigram_file(repo, branch, file)?;
            if content.len() > MAX_TRIGRAM_FILE_BYTES {
                self.w()?.execute(
                    "INSERT INTO trigram_files (repo, branch, file, language, content_hash, content)
                     VALUES (?, ?, ?, ?, ?, ?)",
                    params![repo, branch, file, language, content_hash, ""],
                )?;
                return Ok(());
            }
            self.w()?.execute(
                "INSERT INTO trigram_files (repo, branch, file, language, content_hash, content)
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![repo, branch, file, language, content_hash, content],
            )?;
            let trigrams = trigrams_of(content);
            for chunk in trigrams.chunks(POSTING_BATCH) {
                let mut sql = String::from(
                    "INSERT INTO trigram_postings (repo, branch, trigram, file) VALUES ",
                );
                let mut params: Vec<&str> = Vec::with_capacity(chunk.len() * 4);
                for (i, tri) in chunk.iter().enumerate() {
                    if i > 0 {
                        sql.push_str(", ");
                    }
                    sql.push_str("(?, ?, ?, ?)");
                    params.push(repo);
                    params.push(branch);
                    params.push(tri);
                    params.push(file);
                }
                self.w()?
                    .execute(&sql, duckdb::params_from_iter(params.iter().copied()))?;
            }
            Ok(())
        })
    }

    /// Forget one file's trigram rows. A no-op when it had none.
    pub fn delete_trigram_file(&self, repo: &str, branch: &str, file: &str) -> Result<()> {
        self.in_transaction(|| {
            self.w()?.execute(
                "DELETE FROM trigram_postings WHERE repo = ? AND branch = ? AND file = ?",
                params![repo, branch, file],
            )?;
            self.w()?.execute(
                "DELETE FROM trigram_files WHERE repo = ? AND branch = ? AND file = ?",
                params![repo, branch, file],
            )?;
            Ok(())
        })
    }

    /// Copy one file's trigram rows from `from_branch` to `to_branch`.
    ///
    /// Returns `false` when the source branch has no row for the file, so the
    /// caller can rebuild from the content it already holds.
    pub fn copy_trigram_file(
        &self,
        repo: &str,
        from_branch: &str,
        to_branch: &str,
        file: &str,
    ) -> Result<bool> {
        let Some(src) = self.get_trigram_file(repo, from_branch, file)? else {
            return Ok(false);
        };
        self.replace_trigram_file(
            repo,
            to_branch,
            file,
            &src.language,
            &src.content_hash,
            &src.content,
        )?;
        Ok(true)
    }

    /// Drop every trigram row of a branch.
    pub fn drop_branch_trigrams(&self, repo: &str, branch: &str) -> Result<()> {
        self.in_transaction(|| {
            self.w()?.execute(
                "DELETE FROM trigram_postings WHERE repo = ? AND branch = ?",
                params![repo, branch],
            )?;
            self.w()?.execute(
                "DELETE FROM trigram_files WHERE repo = ? AND branch = ?",
                params![repo, branch],
            )?;
            Ok(())
        })
    }

    /// The stored hash of one file's trigram row, if any.
    pub fn trigram_file_hash(
        &self,
        repo: &str,
        branch: &str,
        file: &str,
    ) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_hash FROM trigram_files
             WHERE repo = ? AND branch = ? AND file = ?",
        )?;
        match stmt.query_row(params![repo, branch, file], |r| r.get::<_, String>(0)) {
            Ok(h) => Ok(Some(h)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// One indexed file, if the trigram index holds it.
    pub fn get_trigram_file(
        &self,
        repo: &str,
        branch: &str,
        file: &str,
    ) -> Result<Option<TrigramFile>> {
        let mut stmt = self.conn.prepare(
            "SELECT file, language, content_hash, content FROM trigram_files
             WHERE repo = ? AND branch = ? AND file = ?",
        )?;
        match stmt.query_row(params![repo, branch, file], row_to_trigram_file) {
            Ok(f) => Ok(Some(f)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The indexed files named in `files`, in the same order. Missing names
    /// are skipped: a candidate whose row vanished between the posting lookup
    /// and this read is not a match.
    pub fn get_trigram_files(
        &self,
        repo: &str,
        branch: &str,
        files: &[String],
    ) -> Result<Vec<TrigramFile>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        // Bound-parameter cap: a fallback scan can name every file of a large
        // branch, and one statement per file was the cost this batch avoids.
        const CHUNK: usize = 256;
        let mut by_name = std::collections::HashMap::new();
        for chunk in files.chunks(CHUNK) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let sql = format!(
                "SELECT file, language, content_hash, content FROM trigram_files
                 WHERE repo = ? AND branch = ? AND file IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut values: Vec<duckdb::types::Value> = Vec::with_capacity(chunk.len() + 2);
            values.push(repo.to_string().into());
            values.push(branch.to_string().into());
            for f in chunk {
                values.push(f.clone().into());
            }
            let rows = stmt.query_map(duckdb::params_from_iter(values), row_to_trigram_file)?;
            for row in rows {
                let file = row?;
                by_name.insert(file.file.clone(), file);
            }
        }
        Ok(files.iter().filter_map(|f| by_name.remove(f)).collect())
    }

    /// Every file of the branch the trigram index holds, ordered by path.
    pub fn list_trigram_files(&self, repo: &str, branch: &str) -> Result<Vec<TrigramFile>> {
        let mut stmt = self.conn.prepare(
            "SELECT file, language, content_hash, content FROM trigram_files
             WHERE repo = ? AND branch = ?
             ORDER BY file",
        )?;
        let rows = stmt.query_map(params![repo, branch], row_to_trigram_file)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// How many files the trigram index holds for the branch.
    pub fn trigram_file_count(&self, repo: &str, branch: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM trigram_files WHERE repo = ? AND branch = ?",
            params![repo, branch],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Files that contain every trigram in `trigrams`.
    ///
    /// An empty `trigrams` list means "no filter": every file of the branch.
    /// The matcher still has to confirm each candidate; this only drops files
    /// that cannot match.
    pub fn trigram_candidates(
        &self,
        repo: &str,
        branch: &str,
        trigrams: &[String],
    ) -> Result<Vec<String>> {
        if trigrams.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT file FROM trigram_files WHERE repo = ? AND branch = ? ORDER BY file",
            )?;
            let rows = stmt.query_map(params![repo, branch], |r| r.get::<_, String>(0))?;
            return rows
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into);
        }
        // One scan of the branch postings, then intersect in Rust. A GROUP BY
        // over the same rows was the slow half of a rare-identifier lookup
        // on a few thousand files.
        let placeholders = trigrams.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "SELECT file, trigram FROM trigram_postings
             WHERE repo = ? AND branch = ? AND trigram IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut values: Vec<duckdb::types::Value> = Vec::with_capacity(trigrams.len() + 2);
        values.push(repo.to_string().into());
        values.push(branch.to_string().into());
        for t in trigrams {
            values.push(t.clone().into());
        }
        let rows = stmt.query_map(duckdb::params_from_iter(values), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let need = trigrams.len();
        let mut seen: std::collections::HashMap<String, BTreeSet<String>> =
            std::collections::HashMap::new();
        for row in rows {
            let (file, trigram) = row?;
            seen.entry(file).or_default().insert(trigram);
        }
        let mut files: Vec<String> = seen
            .into_iter()
            .filter(|(_, got)| got.len() == need)
            .map(|(file, _)| file)
            .collect();
        files.sort();
        Ok(files)
    }

    /// Files of `file_state` whose trigram row is missing or carries another
    /// hash: what a backfill after an upgrade (or an interrupted write) owes.
    pub fn trigram_stale_files(
        &self,
        repo: &str,
        repo_path: &str,
        branch: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.file_path, f.content_hash, coalesce(f.language, '')
             FROM file_state f
             LEFT JOIN trigram_files t
               ON t.repo = ? AND t.branch = f.branch AND t.file = f.file_path
             WHERE f.repo_path = ? AND f.branch = ?
               AND (t.file IS NULL OR t.content_hash <> f.content_hash)
             ORDER BY f.file_path",
        )?;
        let rows = stmt.query_map(params![repo, repo_path, branch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

fn row_to_trigram_file(r: &duckdb::Row<'_>) -> duckdb::Result<TrigramFile> {
    Ok(TrigramFile {
        file: r.get(0)?,
        language: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        content_hash: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        content: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigrams_are_lowercased_unique_and_hex() {
        let t = trigrams_of("AbCabc");
        assert!(t.contains(&hex_of(b"abc")));
        assert_eq!(t.iter().filter(|s| *s == &hex_of(b"abc")).count(), 1);
        assert!(trigrams_of("ab").is_empty());
    }

    fn hex_of(w: &[u8]) -> String {
        format!("{:02x}{:02x}{:02x}", w[0], w[1], w[2])
    }

    #[test]
    fn replace_lookup_and_delete_round_trip() {
        let store = Store::open_in_memory(3).unwrap();
        store
            .replace_trigram_file(
                "demo",
                "main",
                "src/a.rs",
                "rust",
                "h1",
                "fn verify_token() {}\n",
            )
            .unwrap();
        store
            .replace_trigram_file("demo", "main", "src/b.rs", "rust", "h2", "fn other() {}\n")
            .unwrap();
        let needle = trigrams_of("verify_token");
        let hits = store.trigram_candidates("demo", "main", &needle).unwrap();
        assert_eq!(hits, vec!["src/a.rs".to_string()]);
        store
            .delete_trigram_file("demo", "main", "src/a.rs")
            .unwrap();
        let hits = store.trigram_candidates("demo", "main", &needle).unwrap();
        assert!(hits.is_empty());
        assert_eq!(store.trigram_file_count("demo", "main").unwrap(), 1);
    }

    #[test]
    fn copy_between_branches_and_drop() {
        let store = Store::open_in_memory(3).unwrap();
        store
            .replace_trigram_file("demo", "main", "a.rs", "rust", "h", "let unique_id = 1;\n")
            .unwrap();
        assert!(store
            .copy_trigram_file("demo", "main", "feat", "a.rs")
            .unwrap());
        let needle = trigrams_of("unique_id");
        assert_eq!(
            store.trigram_candidates("demo", "feat", &needle).unwrap(),
            vec!["a.rs".to_string()]
        );
        store.drop_branch_trigrams("demo", "feat").unwrap();
        assert_eq!(store.trigram_file_count("demo", "feat").unwrap(), 0);
        assert_eq!(store.trigram_file_count("demo", "main").unwrap(), 1);
    }

    #[test]
    fn oversized_file_is_a_marker_and_not_stale() {
        let store = Store::open_in_memory(3).unwrap();
        let body = format!(
            "fn oversized_trigram_token() {{}}\n{}",
            "x".repeat(MAX_TRIGRAM_FILE_BYTES)
        );
        store
            .save_file_state(&crate::state::FileState {
                repo_path: "/tmp/demo".into(),
                branch: "main".into(),
                file_path: "big.rs".into(),
                content_hash: "hbig".into(),
                language: "rust".into(),
                symbol_count: 0,
                chunk_count: 0,
            })
            .unwrap();
        store
            .replace_trigram_file("demo", "main", "big.rs", "rust", "hbig", &body)
            .unwrap();
        let row = store
            .get_trigram_file("demo", "main", "big.rs")
            .unwrap()
            .expect("marker row");
        assert_eq!(row.content_hash, "hbig");
        assert!(row.content.is_empty());
        let hits = store
            .trigram_candidates("demo", "main", &trigrams_of("oversized_trigram_token"))
            .unwrap();
        assert!(hits.is_empty(), "{hits:?}");
        let stale = store
            .trigram_stale_files("demo", "/tmp/demo", "main")
            .unwrap();
        assert!(stale.is_empty(), "{stale:?}");
    }
}
