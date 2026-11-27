//! Indexing engine: Parallel Blake3 Merkle scanner, SQLite WAL setup, and FTS5 synchronization.

use anyhow::{Context, Result};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::constants::IGNORED_VAULT_DIRS;
use crate::storage::{
    body_after_frontmatter, extract_fenced_blocks, extract_section_from_body, parse_frontmatter,
    read_note_utf8, strip_fenced_code, strip_inline_code,
};

/// Renders a YAML scalar as text for relation/invariant rows. Returns `None` for
/// nested objects/arrays without an explicit string `target`.
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Null => String::new(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn relation_target_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Object(map) => map
            .get("target")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string()),
        _ => None,
    }
}

fn scalar_join(items: &[Value]) -> String {
    items
        .iter()
        .map(scalar_text)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Extracts the bare note stem from a wikilink target or declared relation target.
/// Strips surrounding `[[` and `]]`, anchors (`#...`), `.md` suffix, and directory paths (`dir/stem`).
pub fn extract_target_stem(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(inner) = s.strip_prefix("[[").and_then(|v| v.strip_suffix("]]")) {
        s = inner.trim();
    }
    let target = s.split('|').next().unwrap_or(s).trim();
    let without_anchor = target.split('#').next().unwrap_or(target).trim();
    let without_md = without_anchor.strip_suffix(".md").unwrap_or(without_anchor);
    let stem = without_md
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(without_md)
        .trim();
    stem.to_string()
}

/// Parses wikilinks from note body, extracting target note stems.
/// Escaped wikilinks (`\[[x]]`) and wikilinks inside code fences/inline code are ignored.
pub fn parse_wikilinks(body: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let wikilink_re = RE.get_or_init(|| {
        Regex::new(r"\[\[([^\]\|\[\r\n]+)(?:\|[^\]\r\n]+)?\]\]").expect("valid wikilink regex")
    });

    let without_fences = strip_fenced_code(body);
    let clean = strip_inline_code(&without_fences);

    let mut targets = Vec::new();
    for caps in wikilink_re.captures_iter(&clean) {
        let whole = match caps.get(0) {
            Some(w) => w,
            None => continue,
        };
        let backslashes = clean[..whole.start()]
            .bytes()
            .rev()
            .take_while(|b| *b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            continue;
        }
        let clean_stem = extract_target_stem(&caps[1]);
        if !clean_stem.is_empty() {
            targets.push(clean_stem);
        }
    }
    targets
}

#[derive(Debug, Default, serde::Serialize)]
pub struct SyncReport {
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub total: usize,
    pub parse_errors: Vec<String>,
    #[serde(skip)]
    pub parse_error_rels: HashSet<String>,
    pub vectors: Option<String>,
    pub duration_ms: f64,
}
pub fn open_cache_db(vault: &Path) -> Result<Connection> {
    if !vault.is_dir() {
        anyhow::bail!("Vault directory not found: {}", vault.display());
    }
    let ak_dir = vault.join(".akatsuki");
    fs::create_dir_all(&ak_dir)?;
    let db_path = ak_dir.join("cache.db");

    let con = Connection::open(&db_path)
        .with_context(|| format!("Failed to open database at {}", db_path.display()))?;

    // Performance pragmas & concurrency lock timeout
    con.busy_timeout(std::time::Duration::from_secs(5))?;
    con.pragma_update(None, "journal_mode", "WAL")?;
    con.pragma_update(None, "synchronous", "NORMAL")?;
    con.pragma_update(None, "foreign_keys", "ON")?;
    con.pragma_update(None, "temp_store", "MEMORY")?;
    con.pragma_update(None, "cache_size", "-32000")?; // 32MB cache

    init_tables(&con)?;

    Ok(con)
}

/// Opens the projection and brings it up to date with the vault in one call.
///
/// Read paths MUST use this: every queryable table is derived from markdown, so a
/// projection that was never reconciled answers "nothing found" for notes that exist.
pub fn open_synced_db(vault: &Path) -> Result<Connection> {
    let mut con = open_cache_db(vault)?;
    sync_vault_index(vault, &mut con)?;
    Ok(con)
}

/// Bumped whenever the projection's shape changes; a mismatch rebuilds the cache.
const SCHEMA_VERSION: &str = "0.2.5";

fn stored_schema_version(con: &Connection) -> Result<Option<String>> {
    Ok(con
        .query_row(
            "SELECT val FROM schema_meta WHERE key = 'version'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

/// Brings the projection schema to `SCHEMA_VERSION`. The cache is a pure
/// projection of the markdown vault, so a version bump rebuilds it wholesale
/// instead of migrating columns in place; the DROP + version stamp + CREATE run
/// in one IMMEDIATE transaction so a concurrent process never observes (or is
/// left with) a half-built schema. A warm, current cache takes no write lock.
fn init_tables(con: &Connection) -> Result<()> {
    let has_meta: bool = con.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_meta')",
        [],
        |r| r.get(0),
    )?;
    if has_meta && stored_schema_version(con)?.as_deref() == Some(SCHEMA_VERSION) {
        return Ok(());
    }

    con.execute_batch("BEGIN IMMEDIATE")?;
    let rebuilt = rebuild_schema(con);
    match rebuilt {
        Ok(()) => con.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = con.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(())
}

/// Runs inside the IMMEDIATE transaction opened by `init_tables`; re-checks the
/// version because another process may have rebuilt while this one waited.
fn rebuild_schema(con: &Connection) -> Result<()> {
    con.execute_batch("CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, val TEXT);")?;
    if stored_schema_version(con)?.as_deref() != Some(SCHEMA_VERSION) {
        con.execute_batch(
            r#"
            DROP TABLE IF EXISTS notes_fts;
            DROP TABLE IF EXISTS file_meta;
            DROP TABLE IF EXISTS entities;
            DROP TABLE IF EXISTS services;
            DROP TABLE IF EXISTS relations;
            DROP TABLE IF EXISTS invariants;
            DROP TABLE IF EXISTS verifications;
            DROP TABLE IF EXISTS note_vectors;
            "#,
        )?;
        con.execute(
            "INSERT OR REPLACE INTO schema_meta (key, val) VALUES ('version', ?1)",
            params![SCHEMA_VERSION],
        )?;
    }
    create_tables(con)
}

fn create_tables(con: &Connection) -> Result<()> {
    con.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS file_meta (
            rel_path TEXT PRIMARY KEY,
            blake3_hash TEXT NOT NULL,
            size INTEGER NOT NULL,
            indexed_at TEXT NOT NULL,
            fts_rowid INTEGER
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(
            rel_path UNINDEXED,
            stem UNINDEXED,
            domain,
            title,
            tags,
            summary,
            body,
            tokenize='unicode61 remove_diacritics 2'
        );

        CREATE TABLE IF NOT EXISTS entities (
            rel_path TEXT PRIMARY KEY,
            stem TEXT NOT NULL COLLATE NOCASE,
            domain TEXT NOT NULL,
            title TEXT NOT NULL COLLATE NOCASE,
            type TEXT NOT NULL,
            summary TEXT,
            status TEXT,
            repo TEXT,
            host TEXT,
            network TEXT,
            tags TEXT,
            updated TEXT,
            updated_by TEXT,
            metadata_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS services (
            name TEXT COLLATE NOCASE,
            container_prefix TEXT COLLATE NOCASE,
            ports TEXT,
            host TEXT,
            network TEXT,
            replicas TEXT,
            role TEXT,
            rel_path TEXT
        );

        CREATE TABLE IF NOT EXISTS relations (
            source_rel TEXT,
            target_stem TEXT COLLATE NOCASE,
            relation_type TEXT
        );

        CREATE TABLE IF NOT EXISTS invariants (
            source_rel TEXT,
            invariant_text TEXT
        );

        CREATE TABLE IF NOT EXISTS verifications (
            source_rel TEXT,
            command TEXT
        );

        CREATE TABLE IF NOT EXISTS note_vectors (
            chunk_id TEXT PRIMARY KEY,
            rel_path TEXT NOT NULL,
            stem TEXT NOT NULL,
            domain TEXT NOT NULL,
            display_title TEXT NOT NULL,
            display_summary TEXT NOT NULL,
            tags TEXT,
            breadcrumb TEXT,
            chunk_index INTEGER NOT NULL,
            total_chunks INTEGER NOT NULL,
            preview TEXT NOT NULL,
            vector_blob BLOB NOT NULL,
            dim INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_entities_stem ON entities(stem COLLATE NOCASE);
        CREATE INDEX IF NOT EXISTS idx_entities_title ON entities(title);
        CREATE INDEX IF NOT EXISTS idx_entities_type ON entities(type);
        CREATE INDEX IF NOT EXISTS idx_invariants_source ON invariants(source_rel);
        CREATE INDEX IF NOT EXISTS idx_verifications_source ON verifications(source_rel);
        CREATE INDEX IF NOT EXISTS idx_services_name ON services(name);
        CREATE INDEX IF NOT EXISTS idx_services_rel ON services(rel_path);
        CREATE INDEX IF NOT EXISTS idx_note_vectors_rel ON note_vectors(rel_path);
        CREATE INDEX IF NOT EXISTS idx_note_vectors_domain ON note_vectors(domain);
        CREATE INDEX IF NOT EXISTS idx_note_vectors_stem ON note_vectors(stem);
        CREATE INDEX IF NOT EXISTS idx_relations_source ON relations(source_rel);
        CREATE INDEX IF NOT EXISTS idx_relations_target ON relations(target_stem COLLATE NOCASE);
        "#,
    )?;

    Ok(())
}

#[derive(Clone)]
struct ScannedFile {
    rel_path: String,
    hash: String,
    size: usize,
    content: Option<String>,
}

pub fn sync_vault_index(vault: &Path, con: &mut Connection) -> Result<SyncReport> {
    sync_vault_index_with(vault, con, true)
}

/// Reports what a reconcile would change without touching the projection.
pub fn sync_vault_index_dry_run(vault: &Path, con: &mut Connection) -> Result<SyncReport> {
    sync_vault_index_with(vault, con, false)
}

/// Inserts one relation edge unless this note already declared the same
/// `(target, type)` pair; empty targets are ignored.
fn insert_relation(
    tx: &Connection,
    seen: &mut HashSet<(String, String)>,
    source_rel: &str,
    target: &str,
    relation_type: &str,
) -> Result<()> {
    if target.is_empty() || !seen.insert((target.to_string(), relation_type.to_string())) {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO relations (source_rel, target_stem, relation_type) VALUES (?1, ?2, ?3)",
        params![source_rel, target, relation_type],
    )?;
    Ok(())
}

fn load_indexed_meta(con: &Connection) -> Result<HashMap<String, (String, Option<i64>)>> {
    let mut stmt = con.prepare("SELECT rel_path, blake3_hash, fts_rowid FROM file_meta")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get::<_, String>(1)?, row.get::<_, Option<i64>>(2)?),
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn indexed_vector_paths(con: &Connection) -> Result<HashSet<String>> {
    let mut stmt = con.prepare("SELECT DISTINCT rel_path FROM note_vectors")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn delete_note_projections(
    tx: &Connection,
    rel: &str,
    prior_fts_rowid: Option<i64>,
    clear_fts_fallback: bool,
) -> Result<()> {
    if let Some(rowid) = prior_fts_rowid {
        tx.execute("DELETE FROM notes_fts WHERE rowid = ?1", params![rowid])?;
    } else if clear_fts_fallback {
        tx.execute("DELETE FROM notes_fts WHERE rel_path = ?1", params![rel])?;
    }
    tx.execute("DELETE FROM note_vectors WHERE rel_path = ?1", params![rel])?;
    tx.execute("DELETE FROM entities WHERE rel_path = ?1", params![rel])?;
    tx.execute("DELETE FROM services WHERE rel_path = ?1", params![rel])?;
    tx.execute("DELETE FROM relations WHERE source_rel = ?1", params![rel])?;
    tx.execute("DELETE FROM invariants WHERE source_rel = ?1", params![rel])?;
    tx.execute(
        "DELETE FROM verifications WHERE source_rel = ?1",
        params![rel],
    )?;
    Ok(())
}

struct VaultScan {
    current_map: HashMap<String, ScannedFile>,
    read_errors: HashMap<String, String>,
    protected: Vec<String>,
    walk_errors: Vec<String>,
    walk_error_rels: HashSet<String>,
}

fn scan_vault_files(vault: &Path) -> VaultScan {
    let walker = walkdir::WalkDir::new(vault).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        !name.starts_with('.') && !IGNORED_VAULT_DIRS.iter().any(|ig| *ig == name)
    });

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut protected: Vec<String> = Vec::new();
    let mut walk_errors: Vec<String> = Vec::new();
    let mut walk_error_rels: HashSet<String> = HashSet::new();
    for entry in walker {
        match entry {
            Ok(e) if e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "md") => {
                paths.push(e.into_path());
            }
            Ok(e) if e.path_is_symlink() && e.path().extension().is_some_and(|x| x == "md") => {
                if let Ok(rel) = e.path().strip_prefix(vault) {
                    protected.push(rel.to_string_lossy().to_string());
                }
            }
            Ok(_) => {}
            Err(err) => {
                if let Some(rel) = err.path().and_then(|p| p.strip_prefix(vault).ok()) {
                    let rel = rel.to_string_lossy().to_string();
                    walk_errors.push(format!("'{}': unreadable: {}", rel, err));
                    if !rel.is_empty() {
                        walk_error_rels.insert(rel.clone());
                    }
                    protected.push(rel);
                }
            }
        }
    }

    enum ScanOutcome {
        Ok(ScannedFile),
        Err(String, String),
    }

    let scan_results: Vec<ScanOutcome> = paths
        .par_iter()
        .filter_map(|abs| {
            let rel = abs.strip_prefix(vault).ok()?.to_string_lossy().to_string();
            match read_note_utf8(abs) {
                Ok(content) => {
                    let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
                    let size = content.len();
                    Some(ScanOutcome::Ok(ScannedFile {
                        rel_path: rel,
                        hash,
                        size,
                        content: Some(content),
                    }))
                }
                Err(e) => Some(ScanOutcome::Err(rel, format!("{e:#}"))),
            }
        })
        .collect();

    let mut current_map: HashMap<String, ScannedFile> = HashMap::new();
    let mut read_errors: HashMap<String, String> = HashMap::new();
    for res in scan_results {
        match res {
            ScanOutcome::Ok(f) => {
                current_map.insert(f.rel_path.clone(), f);
            }
            ScanOutcome::Err(rel, err) => {
                read_errors.insert(rel, err);
            }
        }
    }

    VaultScan {
        current_map,
        read_errors,
        protected,
        walk_errors,
        walk_error_rels,
    }
}

fn is_protected_path(rel: &str, protected: &[String]) -> bool {
    protected.iter().any(|p| {
        p.is_empty()
            || rel == p
            || rel
                .strip_prefix(p.as_str())
                .is_some_and(|r| r.starts_with('/'))
    })
}

fn parse_pipe_row(trimmed: &str) -> Vec<String> {
    let mut cols = Vec::new();
    let mut col = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some(&'|') => {
                    col.push('|');
                    chars.next();
                }
                Some(&'\\') => {
                    col.push('\\');
                    chars.next();
                }
                _ => col.push(c),
            }
        } else if c == '|' {
            cols.push(col.trim().to_string());
            col.clear();
        } else {
            col.push(c);
        }
    }
    cols.push(col.trim().to_string());
    if trimmed.starts_with('|') && cols.first().is_some_and(|c| c.is_empty()) {
        cols.remove(0);
    }
    if trimmed.ends_with('|') && cols.last().is_some_and(|c| c.is_empty()) {
        cols.pop();
    }
    cols
}

fn is_gfm_separator_row(trimmed: &str) -> bool {
    if !trimmed.starts_with('|') {
        return false;
    }
    let cols = parse_pipe_row(trimmed);
    !cols.is_empty()
        && cols.iter().all(|cell| {
            let c = cell.trim();
            !c.is_empty()
                && c.contains('-')
                && c.chars()
                    .all(|ch| ch == '-' || ch == ':' || ch.is_whitespace())
        })
}

fn insert_catalog_services(
    tx: &Connection,
    rel: &str,
    body: &str,
    default_host: &str,
) -> Result<()> {
    let unfenced = strip_fenced_code(body);
    let lines: Vec<&str> = unfenced.lines().map(str::trim).collect();
    for (idx, trimmed) in lines.iter().enumerate() {
        if !trimmed.starts_with('|')
            || is_gfm_separator_row(trimmed)
            || lines
                .get(idx + 1)
                .is_some_and(|next| is_gfm_separator_row(next))
            || trimmed.contains("Service / Stack")
        {
            continue;
        }
        let cols = parse_pipe_row(trimmed);
        if cols.len() < 5 {
            continue;
        }
        let svc_name = cols[0].replace(['*', '`'], "").trim().to_string();
        if svc_name.is_empty() {
            continue;
        }
        let container = cols[1].replace('`', "").trim().to_string();
        let ports = cols[2].trim().to_string();
        let replicas = cols[3].trim().to_string();
        let (host, role) = if cols.len() >= 6 {
            let parsed_host = cols[4].replace(['*', '`'], "").trim().to_string();
            let host = if parsed_host.is_empty() {
                default_host.to_string()
            } else {
                parsed_host
            };
            (host, cols[5].trim().to_string())
        } else {
            (default_host.to_string(), cols[4].trim().to_string())
        };
        tx.execute(
            "INSERT INTO services (name, container_prefix, ports, host, network, replicas, role, rel_path) VALUES (?1, ?2, ?3, ?4, 'default', ?5, ?6, ?7)",
            params![svc_name, container, ports, host, replicas, role, rel],
        )?;
    }
    Ok(())
}

fn format_ports_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => scalar_join(items),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => scalar_text(other),
    }
}

struct NoteServiceCtx<'a> {
    rel: &'a str,
    stem: &'a str,
    note_type: &'a str,
    fm: &'a Value,
    host: Option<&'a str>,
    network: Option<&'a str>,
    summary: &'a str,
    default_host: &'a str,
}

fn insert_frontmatter_services(tx: &Connection, ctx: &NoteServiceCtx<'_>) -> Result<()> {
    let ports_val = format_ports_value(ctx.fm.get("ports").or_else(|| ctx.fm.get("port")));
    if !ports_val.is_empty() || ctx.note_type == "service" {
        let container = ctx
            .fm
            .get("container")
            .or_else(|| ctx.fm.get("container_prefix"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{}_*", ctx.stem));
        let svc_host = ctx.host.unwrap_or(ctx.default_host);
        let svc_net = ctx.network.unwrap_or("default");
        let replicas = ctx
            .fm
            .get("replicas")
            .map(|v| match v {
                Value::String(st) => st.clone(),
                other => scalar_text(other),
            })
            .filter(|st| !st.is_empty())
            .unwrap_or_else(|| "1".to_string());
        tx.execute(
            "INSERT INTO services (name, container_prefix, ports, host, network, replicas, role, rel_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![ctx.stem, container, ports_val, svc_host, svc_net, replicas, ctx.summary, ctx.rel],
        )?;
    }

    match ctx.fm.get("services") {
        Some(Value::Array(svcs)) => {
            for s in svcs {
                let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
                insert_service_entry(tx, ctx, name, s)?;
            }
        }
        Some(Value::Object(svcs)) => {
            for (name, s) in svcs {
                insert_service_entry(tx, ctx, name, s)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn insert_service_entry(
    tx: &Connection,
    ctx: &NoteServiceCtx<'_>,
    name: &str,
    s: &Value,
) -> Result<()> {
    if name.is_empty() || !s.is_object() {
        return Ok(());
    }
    let container = s
        .get("container")
        .or_else(|| s.get("container_prefix"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let ports = format_ports_value(s.get("ports").or_else(|| s.get("port")));
    let s_host = s
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or(ctx.host.unwrap_or(ctx.default_host));
    let s_net = s
        .get("network")
        .and_then(|v| v.as_str())
        .unwrap_or(ctx.network.unwrap_or("default"));
    let replicas = s
        .get("replicas")
        .map(|v| match v {
            Value::String(st) => st.clone(),
            other => scalar_text(other),
        })
        .filter(|st| !st.is_empty())
        .unwrap_or_else(|| "1".to_string());
    let role = s.get("role").and_then(|v| v.as_str()).unwrap_or("");

    tx.execute(
        "INSERT INTO services (name, container_prefix, ports, host, network, replicas, role, rel_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![name, container, ports, s_host, s_net, replicas, role, ctx.rel],
    )?;
    Ok(())
}

fn index_single_note(
    tx: &Connection,
    file: &ScannedFile,
    prior_fts_rowid: Option<i64>,
    had_prior_meta: bool,
    default_host: &str,
    parse_errors: &mut Vec<String>,
    parse_error_rels: &mut HashSet<String>,
) -> Result<i64> {
    let rel = &file.rel_path;
    let content = file
        .content
        .as_deref()
        .with_context(|| format!("Missing content for note '{}' during indexing", rel))?;
    let stem = Path::new(rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel);
    let domain = rel.split_once('/').map_or("", |(d, _)| d);

    let (fm, body) = match parse_frontmatter(content) {
        Ok(parts) => parts,
        Err(e) => {
            parse_errors.push(format!("'{}': {}", rel, e));
            parse_error_rels.insert(rel.clone());
            (
                serde_json::json!({}),
                body_after_frontmatter(content)
                    .trim_start_matches(['\r', '\n'])
                    .to_string(),
            )
        }
    };

    let title = fm.get("title").and_then(|v| v.as_str()).unwrap_or(stem);
    let summary = fm.get("summary").and_then(|v| v.as_str()).unwrap_or("");
    let status = fm.get("status").and_then(|v| v.as_str());
    let repo = fm.get("repo").and_then(|v| v.as_str());
    let host = fm.get("host").and_then(|v| v.as_str());
    let network = fm.get("network").and_then(|v| v.as_str());
    let tags_str = match fm.get("tags") {
        Some(Value::Array(arr)) => arr
            .iter()
            .map(scalar_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let note_type = fm.get("type").and_then(|v| v.as_str()).unwrap_or("note");
    let updated = fm.get("updated").and_then(|v| v.as_str());
    let updated_by = fm.get("updated_by").and_then(|v| v.as_str());
    let metadata_json = serde_json::to_string(&fm).unwrap_or_else(|_| "{}".to_string());

    delete_note_projections(tx, rel, prior_fts_rowid, had_prior_meta)?;

    tx.execute(
        "INSERT INTO notes_fts (rel_path, stem, domain, title, tags, summary, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![rel, stem, domain, title, tags_str, summary, body],
    )?;
    let fts_rowid = tx.last_insert_rowid();
    tx.execute(
        "INSERT OR REPLACE INTO entities (rel_path, stem, domain, title, type, summary, status, repo, host, network, tags, updated, updated_by, metadata_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            rel, stem, domain, title, note_type, summary, status, repo, host, network, tags_str,
            updated, updated_by, metadata_json
        ],
    )?;

    let mut seen_relations: HashSet<(String, String)> = HashSet::new();
    if let Some(Value::Object(declared)) = fm.get("relations") {
        for (relation_type, targets) in declared {
            match targets {
                Value::Array(items) => {
                    for item in items {
                        if let Some(raw_target) = relation_target_text(item) {
                            let target = extract_target_stem(&raw_target);
                            insert_relation(tx, &mut seen_relations, rel, &target, relation_type)?;
                        }
                    }
                }
                other => {
                    if let Some(raw_target) = relation_target_text(other) {
                        let target = extract_target_stem(&raw_target);
                        insert_relation(tx, &mut seen_relations, rel, &target, relation_type)?;
                    }
                }
            }
        }
    }

    for clean_stem in parse_wikilinks(&body) {
        insert_relation(tx, &mut seen_relations, rel, &clean_stem, "references")?;
    }

    if let Some(Value::Array(rules)) = fm.get("invariants") {
        for rule in rules {
            let rule = scalar_text(rule);
            if !rule.is_empty() {
                tx.execute(
                    "INSERT INTO invariants (source_rel, invariant_text) VALUES (?1, ?2)",
                    params![rel, rule],
                )?;
            }
        }
    }
    let unfenced_body = strip_fenced_code(&body);
    let invariants_section = extract_section_from_body(&unfenced_body, "Invariants")
        .or_else(|| extract_section_from_body(&unfenced_body, "Non-Negotiable Invariants"));
    if let Some(section) = invariants_section {
        for line in section.lines() {
            if let Some(rule) = line.trim().strip_prefix("- ") {
                let rule = rule.trim();
                if !rule.is_empty() {
                    tx.execute(
                        "INSERT INTO invariants (source_rel, invariant_text) VALUES (?1, ?2)",
                        params![rel, rule],
                    )?;
                }
            }
        }
    }

    for cmd in extract_fenced_blocks(&body, "bash:verify") {
        let trimmed = cmd.trim();
        if !trimmed.is_empty() {
            tx.execute(
                "INSERT INTO verifications (source_rel, command) VALUES (?1, ?2)",
                params![rel, trimmed],
            )?;
        }
    }

    if rel.ends_with("Services-Catalog.md") {
        insert_catalog_services(tx, rel, &body, default_host)?;
    }
    let svc_ctx = NoteServiceCtx {
        rel,
        stem,
        note_type,
        fm: &fm,
        host,
        network,
        summary,
        default_host,
    };
    insert_frontmatter_services(tx, &svc_ctx)?;

    Ok(fts_rowid)
}

fn sync_vault_index_with(vault: &Path, con: &mut Connection, apply: bool) -> Result<SyncReport> {
    let t0 = std::time::Instant::now();
    let indexed_meta = load_indexed_meta(con)?;
    let mut scan = scan_vault_files(vault);

    let mut parse_error_rels: HashSet<String> = scan.read_errors.keys().cloned().collect();
    parse_error_rels.extend(scan.walk_error_rels);
    let mut parse_errors: Vec<String> = scan
        .read_errors
        .iter()
        .map(|(rel, err)| format!("'{}': read error: {}", rel, err))
        .collect();
    parse_errors.extend(scan.walk_errors);

    let mut to_delete: Vec<String> = indexed_meta
        .keys()
        .filter(|rel| {
            !scan.current_map.contains_key(*rel)
                && !scan.read_errors.contains_key(*rel)
                && !is_protected_path(rel, &scan.protected)
        })
        .cloned()
        .collect();

    let vectors_enabled = crate::vectors::feature_enabled();
    let existing_vector_rels = if apply && vectors_enabled {
        indexed_vector_paths(con)?
    } else {
        HashSet::new()
    };

    let mut to_update = Vec::new();
    let mut unchanged_count = 0usize;
    for (rel, file) in &mut scan.current_map {
        match indexed_meta.get(rel).map(|(h, _)| h) {
            Some(existing_hash) if existing_hash == &file.hash => {
                unchanged_count += 1;
                if let Some(ref text) = file.content {
                    if let Err(e) = parse_frontmatter(text) {
                        parse_errors.push(format!("'{}': {}", rel, e));
                        parse_error_rels.insert(rel.clone());
                    }
                }
                if apply && (!vectors_enabled || existing_vector_rels.contains(rel)) {
                    file.content = None;
                }
            }
            _ => to_update.push(file.clone()),
        }
    }
    unchanged_count += scan
        .read_errors
        .keys()
        .filter(|rel| indexed_meta.contains_key(*rel))
        .count();

    let deleted_count = to_delete.len();
    let updated_count = to_update.len();
    let added_count = to_update
        .iter()
        .filter(|f| !indexed_meta.contains_key(&f.rel_path))
        .count();
    let total_count = unchanged_count + updated_count;

    if !apply {
        for file in &to_update {
            if let Some(ref text) = file.content {
                if let Err(e) = parse_frontmatter(text) {
                    parse_errors.push(format!("'{}': {}", file.rel_path, e));
                    parse_error_rels.insert(file.rel_path.clone());
                }
            }
        }
        parse_errors.sort();
        return Ok(SyncReport {
            added: added_count,
            updated: updated_count,
            deleted: deleted_count,
            unchanged: unchanged_count,
            total: total_count,
            parse_errors,
            parse_error_rels,
            vectors: None,
            duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let missing_vectors = vectors_enabled
        && scan
            .current_map
            .keys()
            .any(|rel| !existing_vector_rels.contains(rel));
    let has_orphan_vectors: bool = con.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_vectors WHERE rel_path NOT IN (SELECT rel_path FROM file_meta))",
        [],
        |r| r.get(0),
    )?;

    if to_delete.is_empty() && to_update.is_empty() && !missing_vectors && !has_orphan_vectors {
        parse_errors.sort();
        return Ok(SyncReport {
            added: 0,
            updated: 0,
            deleted: 0,
            unchanged: unchanged_count,
            total: total_count,
            parse_errors,
            parse_error_rels,
            vectors: None,
            duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let mut vector_sources: Vec<(String, String, String)> = Vec::new();
    let mut queued_vectors: HashSet<String> = HashSet::new();
    let mut committed_deleted = 0usize;
    let mut committed_updated = 0usize;
    let mut committed_added = 0usize;
    let mut cas_skipped_updates = 0usize;

    if !to_delete.is_empty() || !to_update.is_empty() || has_orphan_vectors {
        let default_host = crate::storage::machine_id();
        let tx = con.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let current_meta = load_indexed_meta(&tx)?;
        to_delete.retain(|rel| {
            current_meta.get(rel).map(|(h, _)| h) == indexed_meta.get(rel).map(|(h, _)| h)
        });

        let mut retained_updates = Vec::with_capacity(to_update.len());
        for file in to_update {
            if current_meta.get(&file.rel_path).map(|(h, _)| h)
                == indexed_meta.get(&file.rel_path).map(|(h, _)| h)
            {
                retained_updates.push(file);
            } else {
                cas_skipped_updates += 1;
                if let Some(ref text) = file.content {
                    if let Err(e) = parse_frontmatter(text) {
                        parse_errors.push(format!("'{}': {}", file.rel_path, e));
                        parse_error_rels.insert(file.rel_path.clone());
                    }
                }
            }
        }

        committed_deleted = to_delete.len();
        committed_updated = retained_updates.len();
        committed_added = retained_updates
            .iter()
            .filter(|f| !current_meta.contains_key(&f.rel_path))
            .count();

        for del_rel in to_delete {
            let prior_rowid = current_meta.get(&del_rel).and_then(|(_, r)| *r);
            tx.execute(
                "DELETE FROM file_meta WHERE rel_path = ?1",
                params![del_rel],
            )?;
            delete_note_projections(&tx, &del_rel, prior_rowid, true)?;
        }

        let now_iso = chrono::Utc::now().to_rfc3339();
        for file in &retained_updates {
            if vectors_enabled {
                if let Some(ref text) = file.content {
                    queued_vectors.insert(file.rel_path.clone());
                    vector_sources.push((file.rel_path.clone(), file.hash.clone(), text.clone()));
                }
            }
            let prior_rowid = current_meta.get(&file.rel_path).and_then(|(_, r)| *r);
            let fts_rowid = index_single_note(
                &tx,
                file,
                prior_rowid,
                current_meta.contains_key(&file.rel_path),
                &default_host,
                &mut parse_errors,
                &mut parse_error_rels,
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO file_meta (rel_path, blake3_hash, size, indexed_at, fts_rowid) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![&file.rel_path, file.hash, file.size as i64, &now_iso, fts_rowid],
            )?;
        }

        tx.execute(
            "DELETE FROM note_vectors WHERE rel_path NOT IN (SELECT rel_path FROM file_meta)",
            [],
        )?;
        tx.commit()?;
    }

    if vectors_enabled {
        let post_tx_vectors = indexed_vector_paths(con)?;
        for (rel, file) in &scan.current_map {
            if !post_tx_vectors.contains(rel) && queued_vectors.insert(rel.clone()) {
                let text = match &file.content {
                    Some(c) => Some(c.clone()),
                    None => crate::storage::contained_path(vault, rel)
                        .and_then(|abs| read_note_utf8(&abs).ok())
                        .filter(|content| {
                            blake3::hash(content.as_bytes()).to_hex().as_str() == file.hash
                        }),
                };
                if let Some(content) = text {
                    vector_sources.push((rel.clone(), file.hash.clone(), content));
                }
            }
        }
    }
    vector_sources.sort_by(|a, b| a.0.cmp(&b.0));

    let vectors = crate::vectors::sync_note_vectors(con, &vector_sources).unwrap_or_else(|e| {
        format!("failed: {e:#} (text index is current; vectors will be retried)")
    });
    let final_unchanged = unchanged_count + cas_skipped_updates;
    parse_errors.sort();

    Ok(SyncReport {
        added: committed_added,
        updated: committed_updated,
        deleted: committed_deleted,
        unchanged: final_unchanged,
        total: final_unchanged + committed_updated,
        parse_errors,
        parse_error_rels,
        vectors: Some(vectors),
        duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}
