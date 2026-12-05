//! Search: full-text search and vector similarity search.
//!
//! ## Full-text search and Japanese
//!
//! There is no morphological analyzer in `std`, and Omoikane keeps its
//! zero-dependency rule, so Japanese text cannot be split into words
//! with a dictionary. Instead, text is indexed and queried as
//! **character bigrams** (the standard dictionary-free approach for
//! CJK text, also used by SQLite's FTS with the trigram tokenizer and
//! by many Japanese search prototypes):
//!
//! - a document matches when it contains all (or most) of the query's
//!   bigrams, which approximates substring/phrase matching well for
//!   Japanese, where word boundaries are not marked by spaces;
//! - a whole-query substring hit is scored as a bonus, so exact phrase
//!   matches rank first;
//! - a one-character query degrades gracefully to a substring scan.
//!
//! Full-text search runs on an **inverted index** (bigram →
//! rowids), held in memory per table. The index is *derived data*:
//! it is never written to the database file and is not part of any
//! commit. It is built lazily on the first search of a table by
//! scanning the live rows, and from then on kept in sync by the
//! mutation paths (insert / update / patch / delete, including
//! batch rollback), so results are always consistent with the
//! stored data. Deleting the index at any point is safe — the next
//! search rebuilds it.
//!
//! Documents and queries go through the *same* normalization
//! (Unicode lowercase, per character) before tokenization, so
//! matching is case-insensitive and the two sides can never drift
//! apart.
//!
//! Searchable text of a row: every `Text` and `Json` column value,
//! plus every string value inside the `attrs` JSON document.
//!
//! ## Performance notes
//!
//! - Bigrams are keyed by a packed `u64` (`char` pair), not by
//!   `String`: no per-token allocation or string hashing anywhere.
//! - The first build is sort-based: (token, rowid) pairs are
//!   collected per chunk of rows, sorted and merged into posting
//!   lists, which therefore come out sorted with no per-token tree
//!   insertions. Posting lists are sorted `Vec<u64>` (binary-search
//!   insert/remove for incremental upkeep).
//! - The index also caches each row's *normalized* searchable
//!   fragments, so a search never re-parses attrs JSON, re-clones
//!   text or re-normalizes per query.
//! - A search first reduces candidates to (rowid, score) pairs and
//!   keeps at most `limit` of them in a bounded heap; full rows are
//!   materialized only for the hits actually returned. Scores are
//!   capped at 2.0 (full bigram match + phrase bonus), so once the
//!   heap holds `limit` hits at the cap, evaluation can stop early:
//!   candidates are visited in (match-count desc, rowid asc) order,
//!   hence no later candidate can displace a capped hit. Results
//!   and ordering are exactly those of the previous exhaustive
//!   implementation (verified by a golden-dump comparison in the
//!   benchmark driver).
//!
//! ## Vector search
//!
//! Cosine similarity over a `Vector(n)` column, scan-based, top-k.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use crate::db::{RowData, Table};
use crate::error::{Error, Result};
use crate::json::JsonValue;
use crate::value::{ColType, Row, Value};

/// A full-text search result row with its relevance score (> 0).
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub row: Row,
    pub score: f64,
}

/// A vector search result row with its cosine similarity
/// (1.0 = same direction, 0 = orthogonal, -1.0 = opposite).
#[derive(Clone, Debug, PartialEq)]
pub struct VectorHit {
    pub row: Row,
    pub score: f32,
}

/// Sentinel second component of a single-character token key. Real
/// `char` values are at most 0x10FFFF, so 0xFFFF_FFFF can never
/// collide with the second character of a genuine bigram.
const SINGLE_CHAR: u64 = 0xFFFF_FFFF;

/// Pack a bigram (or a single character, with `c1 == None`) into
/// its index key.
fn token_key(c0: char, c1: Option<char>) -> u64 {
    ((c0 as u64) << 32) | c1.map(|c| c as u64).unwrap_or(SINGLE_CHAR)
}

/// The characters packed into a token key.
fn token_chars(key: u64) -> (char, Option<char>) {
    let c0 = char::from_u32((key >> 32) as u32).unwrap_or('\u{0}');
    let raw = key & 0xFFFF_FFFF;
    let c1 = if raw == SINGLE_CHAR {
        None
    } else {
        char::from_u32(raw as u32)
    };
    (c0, c1)
}

/// Add the token keys of one *normalized* text fragment to `out`.
/// A single-character fragment yields that character itself as a
/// single-char token; an empty fragment yields no tokens.
fn fragment_token_keys(text: &str, out: &mut HashSet<u64>) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() == 1 {
        out.insert(token_key(chars[0], None));
    }
    for w in chars.windows(2) {
        out.insert(token_key(w[0], Some(w[1])));
    }
}

/// The token-key set of a set of normalized fragments.
fn token_keys_of(fragments: &[String]) -> HashSet<u64> {
    let mut out = HashSet::new();
    for f in fragments {
        fragment_token_keys(f, &mut out);
    }
    out
}

/// The one normalization applied to both indexed text and query
/// text: Unicode lowercase, character by character (the full
/// `char::to_lowercase` mapping `std` provides). Keeping this in a
/// single function is what guarantees the index side and the query
/// side agree.
fn normalize(text: &str) -> String {
    text.chars().flat_map(|c| c.to_lowercase()).collect()
}

/// A row's searchable fragments, normalized once. This is the form
/// the phrase check runs against, and the form token keys are
/// derived from — identical inputs to the previous implementation,
/// which normalized the raw fragments on every search.
fn normalized_texts(values: &[Value], attrs: &str) -> Vec<String> {
    row_texts(values, attrs)
        .iter()
        .map(|s| normalize(s))
        .collect()
}

/// The bigram inverted index of one table: bigram key → sorted
/// rowids whose searchable text contains it, plus the per-row
/// normalized fragments used for phrase verification. Derived data
/// only (see the module docs); a table has no index until its first
/// search.
#[derive(Default)]
pub struct FtsIndex {
    postings: BTreeMap<u64, Vec<u64>>,
    norm_texts: BTreeMap<u64, Vec<String>>,
}

impl FtsIndex {
    fn add(&mut self, rowid: u64, data: &RowData) {
        let fragments = normalized_texts(&data.values, &data.attrs);
        for tok in token_keys_of(&fragments) {
            let set = self.postings.entry(tok).or_default();
            if let Err(pos) = set.binary_search(&rowid) {
                set.insert(pos, rowid);
            }
        }
        self.norm_texts.insert(rowid, fragments);
    }

    fn remove(&mut self, rowid: u64, data: &RowData) {
        // Keys are recomputed from the row's old state, exactly as
        // the row was indexed; the cached fragments are dropped.
        let fragments = normalized_texts(&data.values, &data.attrs);
        for tok in token_keys_of(&fragments) {
            let became_empty = match self.postings.get_mut(&tok) {
                Some(set) => {
                    if let Ok(pos) = set.binary_search(&rowid) {
                        set.remove(pos);
                    }
                    set.is_empty()
                }
                None => false,
            };
            if became_empty {
                self.postings.remove(&tok);
            }
        }
        self.norm_texts.remove(&rowid);
    }

    /// Does any searchable fragment of `rowid` contain the whole
    /// (normalized) query verbatim? Runs against the cached
    /// normalized fragments — no cloning, parsing or re-normalizing.
    fn phrase_hit(&self, rowid: u64, nquery: &str) -> bool {
        match self.norm_texts.get(&rowid) {
            Some(fragments) => fragments.iter().any(|s| s.contains(nquery)),
            None => false,
        }
    }
}

/// Rows are indexed in chunks of this many rows during the first
/// build, bounding the sort buffer's memory.
const BUILD_CHUNK_ROWS: usize = 4096;

/// Merge one chunk of (token, rowid) pairs into the index. Chunks
/// are fed in ascending rowid order and pairs are sorted by
/// (token, rowid), so every posting list comes out sorted and
/// duplicate-free.
fn flush_pairs(idx: &mut FtsIndex, pairs: &mut Vec<(u64, u64)>) {
    pairs.sort_unstable();
    pairs.dedup();
    for (tok, rowid) in pairs.drain(..) {
        idx.postings.entry(tok).or_default().push(rowid);
    }
}

/// Build a table's inverted index on first use (sort-based: see
/// the module docs).
pub(crate) fn ensure_fts(t: &mut Table) {
    if t.fts.is_some() {
        return;
    }
    let mut idx = FtsIndex::default();
    let mut pairs: Vec<(u64, u64)> = Vec::new();
    let mut in_chunk = 0usize;
    for (rowid, data) in t.rows.iter() {
        let fragments = normalized_texts(&data.values, &data.attrs);
        for tok in token_keys_of(&fragments) {
            pairs.push((tok, *rowid));
        }
        idx.norm_texts.insert(*rowid, fragments);
        in_chunk += 1;
        if in_chunk == BUILD_CHUNK_ROWS {
            flush_pairs(&mut idx, &mut pairs);
            in_chunk = 0;
        }
    }
    flush_pairs(&mut idx, &mut pairs);
    t.fts = Some(idx);
}

/// Keep a built index in sync after a row insertion (no-op while
/// the table has no index yet — it will be built from live rows).
pub(crate) fn fts_add(t: &mut Table, rowid: u64, data: &RowData) {
    if let Some(idx) = &mut t.fts {
        idx.add(rowid, data);
    }
}

/// Keep a built index in sync before a row update/delete, using the
/// row's *old* state to find its postings.
pub(crate) fn fts_remove(t: &mut Table, rowid: u64, data: &RowData) {
    if let Some(idx) = &mut t.fts {
        idx.remove(rowid, data);
    }
}

/// All searchable text fragments of one row.
fn row_texts(values: &[Value], attrs: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for v in values {
        match v {
            Value::Text(s) | Value::Json(s) => texts.push(s.clone()),
            _ => {}
        }
    }
    if let Ok(doc) = JsonValue::parse(attrs) {
        collect_strings(&doc, &mut texts);
    } else if !attrs.is_empty() && attrs != "{}" {
        texts.push(attrs.to_string());
    }
    texts
}

fn collect_strings(v: &JsonValue, out: &mut Vec<String>) {
    match v {
        JsonValue::Str(s) => out.push(s.clone()),
        JsonValue::Array(items) => items.iter().for_each(|i| collect_strings(i, out)),
        JsonValue::Object(pairs) => pairs
            .iter()
            .for_each(|(_, val)| collect_strings(val, out)),
        _ => {}
    }
}

/// One scored candidate in the bounded selection heap. The ordering
/// is inverted so the heap's top is the *worst* kept hit (lowest
/// score; on a tie, the largest rowid, which ranks last).
struct Scored {
    score: f64,
    rowid: u64,
}

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.rowid == other.rowid && self.score.total_cmp(&other.score) == Ordering::Equal
    }
}
impl Eq for Scored {}
impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.rowid.cmp(&other.rowid))
    }
}

/// The final result ordering, shared by both search paths:
/// score descending, then rowid ascending.
fn sort_hits(hits: &mut [SearchHit]) {
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.row.rowid.cmp(&b.row.rowid))
    });
}

pub(crate) fn full_text_search(
    tables: &mut BTreeMap<String, Table>,
    table: &str,
    query: &str,
    limit: Option<usize>,
) -> Result<Vec<SearchHit>> {
    let t = tables
        .get_mut(table)
        .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::Query("search query is empty".into()));
    }
    ensure_fts(t);
    let idx = t.fts.as_ref().expect("index built above");
    let nquery = normalize(query);
    let single_char = nquery.chars().count() == 1;
    if single_char {
        let ch = nquery.chars().next().expect("one char checked above");
        // Candidates are the rows indexed under any token that
        // contains the character (a bigram containing it, or the
        // single-character token). Each candidate is verified by
        // substring below; all hits score 1.0, so results come out
        // in rowid order and the scan can stop at the limit.
        let mut candidates: Vec<u64> = Vec::new();
        for (key, set) in idx.postings.iter() {
            let (c0, c1) = token_chars(*key);
            if c0 == ch || c1 == Some(ch) {
                candidates.extend_from_slice(set);
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        let cap = limit.unwrap_or(usize::MAX);
        let mut hits: Vec<SearchHit> = Vec::new();
        for rowid in candidates {
            if hits.len() >= cap {
                break;
            }
            if idx.phrase_hit(rowid, &nquery) {
                let data = &t.rows[&rowid];
                hits.push(SearchHit {
                    row: Row {
                        rowid,
                        values: data.values.clone(),
                        attrs: data.attrs.clone(),
                    },
                    score: 1.0,
                });
            }
        }
        return Ok(hits);
    }
    // Candidate rows and how many of the query's bigrams each
    // candidate contains (the same count the old scan computed as
    // |query_tokens ∩ doc_tokens|).
    let query_tokens = token_keys_of(std::slice::from_ref(&nquery));
    let denom = query_tokens.len();
    let mut matched: HashMap<u64, usize> = HashMap::new();
    for tok in query_tokens.iter() {
        if let Some(set) = idx.postings.get(tok) {
            for rowid in set {
                *matched.entry(*rowid).or_insert(0) += 1;
            }
        }
    }
    // Evaluate candidates in (count desc, rowid asc) order. A
    // candidate's score is count/denom plus a 1.0 phrase bonus, so
    // every phrase hit outranks every non-phrase hit, and within
    // each group this evaluation order is already the result order.
    let mut candidates: Vec<(u64, usize)> = matched.into_iter().collect();
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let cap = limit.unwrap_or(usize::MAX);
    let mut heap: BinaryHeap<Scored> = BinaryHeap::new();
    for (rowid, count) in candidates {
        // Exact early exit: the heap is full of maximum-score hits
        // (2.0). Any later candidate scores at most 2.0, and a 2.0
        // later candidate has a larger rowid than every capped hit
        // already kept (full-count candidates are evaluated in
        // rowid order), so nothing later can enter the result.
        if heap.len() == cap {
            if let Some(worst) = heap.peek() {
                if worst.score >= 2.0 {
                    break;
                }
            }
        }
        let mut score = count as f64 / denom as f64;
        if idx.phrase_hit(rowid, &nquery) {
            score += 1.0;
        }
        heap.push(Scored { score, rowid });
        if heap.len() > cap {
            heap.pop();
        }
    }
    // Materialize rows only for the hits actually returned.
    let mut hits: Vec<SearchHit> = heap
        .into_iter()
        .map(|s| {
            let data = &t.rows[&s.rowid];
            SearchHit {
                row: Row {
                    rowid: s.rowid,
                    values: data.values.clone(),
                    attrs: data.attrs.clone(),
                },
                score: s.score,
            }
        })
        .collect();
    sort_hits(&mut hits);
    Ok(hits)
}

pub(crate) fn vector_search(
    tables: &BTreeMap<String, Table>,
    table: &str,
    column: &str,
    query: &[f32],
    top_k: usize,
) -> Result<Vec<VectorHit>> {
    let t = tables
        .get(table)
        .ok_or_else(|| Error::TableNotFound(table.to_string()))?;
    let idx = t
        .columns
        .iter()
        .position(|c| c.name == column)
        .ok_or_else(|| Error::Query(format!("unknown column: {column}")))?;
    match t.columns[idx].ty {
        ColType::Vector(dim) if dim as usize == query.len() => {}
        ColType::Vector(dim) => {
            return Err(Error::VectorDimMismatch {
                column: column.to_string(),
                expected: dim,
                got: query.len(),
            })
        }
        other => {
            return Err(Error::Query(format!(
                "column {column} is {}, not a vector column",
                other.name()
            )))
        }
    }
    let q_norm = query.iter().map(|x| x * x).sum::<f32>().sqrt();
    if q_norm == 0.0 {
        return Err(Error::Query("query vector has zero norm".into()));
    }
    let mut hits: Vec<VectorHit> = Vec::new();
    for (rowid, data) in t.rows.iter() {
        let vec = match &data.values[idx] {
            Value::Vector(v) => v,
            _ => continue, // Null or (impossibly) another type: skip
        };
        let v_norm = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
        if v_norm == 0.0 {
            continue;
        }
        let dot: f32 = vec.iter().zip(query.iter()).map(|(a, b)| a * b).sum();
        hits.push(VectorHit {
            row: Row {
                rowid: *rowid,
                values: data.values.clone(),
                attrs: data.attrs.clone(),
            },
            score: dot / (v_norm * q_norm),
        });
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.row.rowid.cmp(&b.row.rowid))
    });
    hits.truncate(top_k);
    Ok(hits)
}
