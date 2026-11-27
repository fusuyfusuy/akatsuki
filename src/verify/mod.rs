//! Verification, linting, wikilink audit, machine invariant execution, and vault heals.

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

use crate::constants::{DOMAIN_MOCS, IGNORED_VAULT_DIRS, ROOT_ANCHORS};
use crate::index::{open_cache_db, sync_vault_index, sync_vault_index_dry_run, SyncReport};
use crate::storage::{
    contained_path, extract_fenced_blocks, parse_frontmatter, percent_decode, read_note_utf8,
    strip_fenced_code, strip_inline_code, write_atomic, VaultLock,
};

/// Default hard ceiling for a single embedded invariant assertion.
const DEFAULT_INVARIANT_TIMEOUT_SECS: u64 = 10;

/// Longest ceiling `AKATSUKI_INVARIANT_TIMEOUT` may request (24 h); larger values
/// would overflow `Instant` arithmetic.
const MAX_INVARIANT_TIMEOUT_SECS: u64 = 86_400;

/// Wall-clock budget for all invariants of one `test` run.
const INVARIANT_TOTAL_BUDGET_SECS: u64 = 300;

/// `AKATSUKI_INVARIANT_TIMEOUT` overrides the ceiling in seconds, for slow hosts
/// and for the regression suite. A set-but-invalid value is an error, never a
/// silent fallback.
fn invariant_timeout() -> Result<Duration> {
    let Ok(raw) = std::env::var("AKATSUKI_INVARIANT_TIMEOUT") else {
        return Ok(Duration::from_secs(DEFAULT_INVARIANT_TIMEOUT_SECS));
    };
    let secs: u64 = raw.trim().parse().with_context(|| {
        format!("AKATSUKI_INVARIANT_TIMEOUT '{raw}' is not a whole number of seconds")
    })?;
    if secs == 0 {
        bail!("AKATSUKI_INVARIANT_TIMEOUT must be >= 1 second");
    }
    Ok(Duration::from_secs(secs.min(MAX_INVARIANT_TIMEOUT_SECS)))
}

/// Markdown notes that participate in the link graph: every `.md` under the vault
/// except `_templates/` and hidden top-level entries, in a stable order.
fn linkable_notes(vault: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut notes = Vec::new();
    let walker = WalkDir::new(vault).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        !name.starts_with('.') && !IGNORED_VAULT_DIRS.iter().any(|ig| *ig == name)
    });
    for entry in walker {
        let entry = entry.with_context(|| format!("Failed to walk {}", vault.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let rel = relative_slash_path(vault, entry.path());
        notes.push((rel, entry.path().to_path_buf()));
    }
    notes.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(notes)
}

/// Vault-relative path rendered with `/` separators regardless of platform.
fn relative_slash_path(vault: &Path, path: &Path) -> String {
    path.strip_prefix(vault)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Lowercased file stem, the key a wikilink target resolves against.
fn file_stem_lower(path: &str) -> String {
    file_stem_of(path).to_lowercase()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LintReport {
    pub passed: bool,
    pub total_notes: usize,
    pub errors: Vec<String>,
}

/// Python truthiness for a frontmatter field: an empty string, an empty collection,
/// `null`, `false` and `0` all count as absent for a required-field check.
fn field_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
    }
}

/// Raw (non-markdown) assets whose syntax is linted: everything under `50-Configs/`
/// and `60-Scripts/` except dotfiles, in a stable order.
fn raw_asset_files(vault: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut assets = Vec::new();
    for dir in ["50-Configs", "60-Scripts"] {
        let root = vault.join(dir);
        if !root.exists() {
            continue;
        }
        let walker = WalkDir::new(&root)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'));
        for entry in walker {
            let entry = entry.with_context(|| format!("Failed to walk {}", root.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            assets.push((
                relative_slash_path(vault, entry.path()),
                entry.path().to_path_buf(),
            ));
        }
    }
    assets.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(assets)
}

/// Reads a raw asset for linting; an unreadable asset is itself a lint violation.
fn read_asset(rel: &str, abs: &Path) -> std::result::Result<String, String> {
    read_note_utf8(abs).map_err(|e| format!("'{rel}': File read error during lint: {e}"))
}

fn repo_test_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(pytest|pnpm\s+test|npm\s+test|cargo\s+test|bun\s+test|uv\s+run\s+pytest|python3?\s+[\w_./-]*test[\w_-]*\.py|python3?\s+verify_backup\.py)\b",
        )
        .expect("valid repo_test regex")
    })
}

pub fn lint_vault(vault: &Path) -> Result<LintReport> {
    let mut con = open_cache_db(vault)?;
    let sync = sync_vault_index(vault, &mut con)?;

    let repo_test_re = repo_test_regex();

    let mut errors = Vec::new();
    let parse_failed_rels = &sync.parse_error_rels;
    for err in &sync.parse_errors {
        errors.push(err.clone());
    }

    let mut indexed_rels = HashSet::new();
    {
        let mut stmt = con.prepare("SELECT rel_path, type, metadata_json FROM entities")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        for row in rows {
            let (rel, note_type, metadata_json) = row?;
            indexed_rels.insert(rel.clone());
            if parse_failed_rels.contains(&rel) {
                continue;
            }

            let meta: Value = serde_json::from_str(&metadata_json)
                .with_context(|| format!("Corrupt metadata_json for '{}'", rel))?;
            let needed: &[&str] = match note_type.as_str() {
                "project" => &["title", "date", "type", "tags", "summary", "status"],
                "system" | "daily" | "agent" | "config" | "script" | "reference" | "adr"
                | "report" | "specification" => &["title", "date", "type", "tags", "summary"],
                _ => &["title", "date", "type", "summary"],
            };
            let missing: Vec<&str> = needed
                .iter()
                .copied()
                .filter(|field| !field_truthy(meta.get(*field)))
                .collect();
            if !missing.is_empty() {
                errors.push(format!(
                    "'{}' [{}]: Missing required field(s): {}",
                    rel,
                    note_type,
                    missing.join(", ")
                ));
            }
            for text_field in ["title", "summary"] {
                if let Some(val) = meta.get(text_field) {
                    if !val.is_null() && !val.is_string() {
                        errors.push(format!(
                            "'{}': Field '{}' must be a string",
                            rel, text_field
                        ));
                    }
                }
            }
            if let Some(raw_date) = meta.get("date") {
                if !raw_date.is_null() {
                    match raw_date.as_str() {
                        Some(date_val) if !date_val.trim().is_empty() => {
                            if chrono::NaiveDate::parse_from_str(date_val.trim(), "%Y-%m-%d")
                                .is_err()
                            {
                                errors.push(format!(
                                    "'{}': Field 'date' must use YYYY-MM-DD format (found '{}')",
                                    rel,
                                    date_val.trim()
                                ));
                            }
                        }
                        Some(_) => {}
                        None => {
                            errors.push(format!(
                                "'{}': Field 'date' must be a YYYY-MM-DD string (found {})",
                                rel, raw_date
                            ));
                        }
                    }
                }
            }

            let Some(note_path) = contained_path(vault, &rel).filter(|p| p.exists()) else {
                continue;
            };
            match read_note_utf8(&note_path) {
                Ok(text) => match parse_frontmatter(&text) {
                    Ok((_, body)) => {
                        if !extract_fenced_blocks(&body, "tasks").is_empty()
                            || !extract_fenced_blocks(&body, "dataviewjs").is_empty()
                            || strip_inline_code(&strip_fenced_code(&body)).contains("<%")
                        {
                            errors.push(format!(
                                "'{}': Prohibited Obsidian plugin block or Templater macro (tasks/dataviewjs/<%)",
                                rel
                            ));
                        }
                        for cmd in extract_fenced_blocks(&body, "bash:verify") {
                            let active = strip_shell_comments(&cmd);
                            if repo_test_re.is_match(&active) {
                                errors.push(format!(
                                    "'{}': Boundary violation: bash:verify block invokes repo unit tests ('{}'). Akatsuki tests strictly machine invariants (ports, containers, daemons).",
                                    rel, cmd.trim()
                                ));
                            }
                        }
                    }
                    Err(e) => errors.push(format!("'{}': {}", rel, e)),
                },
                Err(e) => errors.push(format!("'{}': File read error during lint: {}", rel, e)),
            }
        }
    }
    let total_notes = indexed_rels.union(parse_failed_rels).count();

    for (rel, abs) in raw_asset_files(vault)? {
        let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "yml" | "yaml" => {
                let text = match read_asset(&rel, &abs) {
                    Ok(text) => text,
                    Err(msg) => {
                        errors.push(msg);
                        continue;
                    }
                };
                if let Err(e) = serde_yaml::from_str::<serde_yaml::Value>(&text) {
                    errors.push(format!("'{}': YAML syntax error: {}", rel, e));
                }
            }
            "json" => {
                let text = match read_asset(&rel, &abs) {
                    Ok(text) => text,
                    Err(msg) => {
                        errors.push(msg);
                        continue;
                    }
                };
                if let Err(e) = serde_json::from_str::<serde_json::Value>(&text) {
                    errors.push(format!("'{}': JSON syntax error: {}", rel, e));
                }
            }
            "sh" => match Command::new("bash").arg("-n").arg(&abs).output() {
                Ok(out) => {
                    if !out.status.success() {
                        errors.push(format!(
                            "'{}': Bash syntax error: {}",
                            rel,
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                }
                Err(e) => {
                    errors.push(format!(
                        "'{}': Failed to spawn bash -n for syntax check: {}",
                        rel, e
                    ));
                }
            },
            // Python syntax cannot be checked in-process; skip silently.
            "py" => {}
            _ => {}
        }
    }

    Ok(LintReport {
        passed: errors.is_empty(),
        total_notes,
        errors,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LinkReport {
    pub passed: bool,
    pub broken_wikilinks: Vec<(String, String)>,
    pub broken_markdown_links: Vec<(String, String)>,
    pub orphan_notes: Vec<String>,
}

/// Link audit before it is flattened into `LinkReport`: broken links, orphan notes,
/// and the notes a domain MOC fails to index.
struct LinkAudit {
    broken: Vec<(String, String)>,
    broken_markdown: Vec<(String, String)>,
    orphans: Vec<String>,
    unindexed: Vec<(String, String)>,
}

fn link_audit_regexes() -> (&'static Regex, &'static Regex) {
    static WIKILINK: OnceLock<Regex> = OnceLock::new();
    static MDLINK: OnceLock<Regex> = OnceLock::new();
    (
        WIKILINK.get_or_init(|| {
            Regex::new(r"\[\[([^\]\|]+)(?:\|[^\]]+)?\]\]").expect("valid wikilink regex")
        }),
        MDLINK.get_or_init(|| {
            Regex::new(r#"\[(?:[^\]]*)\]\(([^)#\s]+)(?:#[^)\s]*)?(?:\s+["'][^"']*["'])?\)"#)
                .expect("valid mdlink regex")
        }),
    )
}

/// Audits the vault's link graph by walking the markdown files themselves.
///
/// The `relations` projection is deliberately not consulted: it is derived from the
/// same files, so a stale projection would make this report disagree with the vault.
fn audit_links(vault: &Path) -> Result<LinkAudit> {
    let notes = linkable_notes(vault)?;
    let vault_canon = fs::canonicalize(vault).unwrap_or_else(|_| vault.to_path_buf());

    let mut stems: HashMap<String, Vec<String>> = HashMap::new();
    let mut rels: HashMap<String, String> = HashMap::new();
    let mut inbound: HashMap<String, HashSet<String>> = HashMap::new();
    for (rel, _) in &notes {
        stems
            .entry(file_stem_lower(rel))
            .or_default()
            .push(rel.clone());
        rels.insert(
            rel.strip_suffix(".md").unwrap_or(rel).to_lowercase(),
            rel.clone(),
        );
        inbound.insert(rel.clone(), HashSet::new());
    }

    let (wikilink_re, mdlink_re) = link_audit_regexes();

    let mut broken = Vec::new();
    let mut broken_markdown = Vec::new();

    for (src_rel, abs) in &notes {
        let text = match read_note_utf8(abs) {
            Ok(text) => text,
            Err(e) => {
                broken.push((src_rel.clone(), format!("Unreadable file: {e}")));
                continue;
            }
        };

        // Strip code blocks so documented examples are not audited as real links.
        let without_fences = strip_fenced_code(&text);
        let clean = strip_inline_code(&without_fences);

        for cap in wikilink_re.captures_iter(&clean) {
            let whole = cap.get(0).context("wikilink match without a full span")?;
            // An escaped `\[[` is documentation, not a link. An even number of backslashes means the backslashes are escaped.
            let backslashes = clean[..whole.start()]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count();
            if backslashes % 2 == 1 {
                continue;
            }
            let target = cap[1].trim();
            let without_anchor = target.split('#').next().unwrap_or("").trim();
            if without_anchor.is_empty() {
                continue;
            }
            let norm_clean = without_anchor.replace('\\', "/");
            let norm_stripped = norm_clean.trim_start_matches("./");
            let norm = norm_stripped
                .strip_suffix(".md")
                .unwrap_or(norm_stripped)
                .to_lowercase();
            let is_embed = whole.start() >= 1 && clean.as_bytes()[whole.start() - 1] == b'!';
            let has_non_md_ext = !norm_stripped.ends_with(".md")
                && Path::new(norm_stripped)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| !ext.is_empty());
            if is_embed && has_non_md_ext {
                continue;
            }
            if let Some(target_rel) = rels.get(&norm) {
                if let Some(sources) = inbound.get_mut(target_rel) {
                    sources.insert(src_rel.clone());
                }
            } else if norm.contains('/') {
                let suffix = format!("/{norm}");
                let suffix_matches: Vec<&String> = rels
                    .iter()
                    .filter(|(k, _)| k.ends_with(&suffix))
                    .map(|(_, v)| v)
                    .collect();
                if suffix_matches.is_empty() {
                    broken.push((src_rel.clone(), target.to_string()));
                } else {
                    for target_rel in suffix_matches {
                        if let Some(sources) = inbound.get_mut(target_rel) {
                            sources.insert(src_rel.clone());
                        }
                    }
                }
            } else if let Some(target_rels) = stems.get(&norm) {
                for target_rel in target_rels {
                    if let Some(sources) = inbound.get_mut(target_rel) {
                        sources.insert(src_rel.clone());
                    }
                }
            } else {
                broken.push((src_rel.clone(), target.to_string()));
            }
        }

        for cap in mdlink_re.captures_iter(&clean) {
            let target = cap[1].trim();
            if is_external_or_anchor_link(target) {
                continue;
            }
            let decoded = percent_decode(target);
            if decoded.starts_with('/') {
                broken_markdown.push((src_rel.clone(), target.to_string()));
                continue;
            }
            let joined = abs.parent().unwrap_or(vault).join(&decoded);
            match joined.canonicalize() {
                Ok(resolved) => match resolved.strip_prefix(&vault_canon) {
                    Ok(rel) => {
                        if resolved.is_file() {
                            let target_rel = rel.to_string_lossy().replace('\\', "/");
                            if let Some(sources) = inbound.get_mut(&target_rel) {
                                sources.insert(src_rel.clone());
                            }
                        } else if !resolved.is_dir() {
                            broken_markdown.push((src_rel.clone(), target.to_string()));
                        }
                    }
                    Err(_) => broken_markdown.push((src_rel.clone(), target.to_string())),
                },
                Err(_) => broken_markdown.push((src_rel.clone(), target.to_string())),
            }
        }
    }

    let is_root_anchor = |rel: &str| {
        ROOT_ANCHORS
            .iter()
            .any(|anchor| anchor.eq_ignore_ascii_case(rel))
    };

    let mut orphans = Vec::new();
    for (rel, _) in &notes {
        if is_root_anchor(rel) || rel.starts_with("01-Daily/") || rel.starts_with("_bridge/") {
            continue;
        }
        if rel.starts_with("50-Configs/") && !rel.ends_with("Configs-MOC.md") {
            continue;
        }
        if rel.starts_with("60-Scripts/") && !rel.ends_with("Scripts-MOC.md") {
            continue;
        }
        if inbound[rel].is_empty() {
            orphans.push(rel.clone());
        }
    }

    // Graph closure: every note in a primary domain must be reachable from its parent
    // MOC or from INDEX.md.
    let mut unindexed = Vec::new();
    for (rel, _) in &notes {
        if is_root_anchor(rel)
            || rel.starts_with("01-Daily/")
            || DOMAIN_MOCS.iter().any(|(_, moc)| moc == rel)
            || rel == "40-Systems/ADRs/ADRs-MOC.md"
        {
            continue;
        }
        let domain = match rel.split_once('/') {
            Some((domain, _)) => domain,
            None => "",
        };
        let parent_moc = match DOMAIN_MOCS.iter().find(|(known, _)| *known == domain) {
            Some((_, moc)) => *moc,
            None => continue,
        };
        let sources = &inbound[rel];
        let mut indexed = sources.iter().any(|s| s.eq_ignore_ascii_case("index.md"))
            || sources.contains(parent_moc);
        if rel.starts_with("40-Systems/ADRs/") {
            indexed = indexed || sources.contains("40-Systems/ADRs/ADRs-MOC.md");
        }
        if !indexed {
            unindexed.push((rel.clone(), parent_moc.to_string()));
        }
    }

    Ok(LinkAudit {
        broken,
        broken_markdown,
        orphans,
        unindexed,
    })
}

pub fn verify_links(vault: &Path) -> Result<LinkReport> {
    let audit = audit_links(vault)?;
    let passed = audit.broken.is_empty()
        && audit.broken_markdown.is_empty()
        && audit.orphans.is_empty()
        && audit.unindexed.is_empty();

    let mut orphan_notes = audit.orphans;
    orphan_notes.extend(
        audit
            .unindexed
            .iter()
            .map(|(rel, moc)| format!("{rel}: not linked from {moc} or INDEX.md")),
    );

    Ok(LinkReport {
        passed,
        broken_wikilinks: audit.broken,
        broken_markdown_links: audit.broken_markdown,
        orphan_notes,
    })
}

#[derive(Debug, Serialize)]
pub struct ReconcileReport {
    pub dry_run: bool,
    pub actions: Vec<String>,
    pub sync: SyncReport,
}

/// Quotes frontmatter scalars containing `": "`, the shape that makes strict YAML
/// frontmatter unparseable. Returns the note's new content when at least one line
/// needs quoting, leaving every other byte of the file untouched.
fn quote_colon_scalars(text: &str, rel: &str, actions: &mut Vec<String>) -> Option<String> {
    if parse_frontmatter(text).is_ok() {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines
        .first()
        .is_none_or(|line| line.trim_start_matches('\u{feff}').trim_end() != "---")
    {
        return None;
    }
    let closing = (1..lines.len()).find(|&i| lines[i].trim_end() == "---")?;
    let fm_start = lines[0].len();
    let fm_end: usize = lines[..closing].iter().map(|line| line.len()).sum();

    let mut pending_actions = Vec::new();
    let mut block_indent: Option<usize> = None;
    let mut rewritten = String::with_capacity(fm_end - fm_start);
    for line in text[fm_start..fm_end].split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        let terminator = &line[body.len()..];
        let indent_len = body.len() - body.trim_start().len();

        if let Some(parent_indent) = block_indent {
            if body.trim().is_empty() || indent_len > parent_indent {
                rewritten.push_str(line);
                continue;
            }
            block_indent = None;
        }
        if is_block_scalar_header(body) {
            block_indent = Some(indent_len);
        }

        let stripped = body.trim();
        if stripped.contains(':') && !stripped.starts_with('-') && !stripped.starts_with('#') {
            if let Some((key, raw_value)) = stripped.split_once(':') {
                let raw_trimmed = raw_value.trim();
                let (value, comment_suffix) = match raw_trimmed.find(" #") {
                    Some(idx)
                        if !raw_trimmed.starts_with('"') && !raw_trimmed.starts_with('\'') =>
                    {
                        (raw_trimmed[..idx].trim_end(), &raw_trimmed[idx..])
                    }
                    _ => (raw_trimmed, ""),
                };
                let already_quoted = (value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\''));
                let is_flow_mapping = value.starts_with('{') && value.ends_with('}');
                let is_flow_sequence = value.starts_with('[') && value.ends_with(']');
                if value.contains(": ") && !already_quoted && !is_flow_mapping && !is_flow_sequence
                {
                    let indent = &body[..indent_len];
                    rewritten.push_str(&format!(
                        "{indent}{key}: \"{}\"{comment_suffix}{terminator}",
                        value.replace('\\', "\\\\").replace('"', "\\\"")
                    ));
                    pending_actions.push(format!("Auto-quoted frontmatter field '{key}' in {rel}"));
                    continue;
                }
            }
        }
        rewritten.push_str(line);
    }

    if pending_actions.is_empty() {
        return None;
    }
    let mut new_content = String::with_capacity(text.len() + rewritten.len());
    new_content.push_str(&text[..fm_start]);
    new_content.push_str(&rewritten);
    new_content.push_str(&text[fm_end..]);
    if parse_frontmatter(&new_content).is_err() {
        return None;
    }
    actions.extend(pending_actions);
    Some(new_content)
}

/// True for a `key: |` / `key: >` line (optional chomping/indent indicators and trailing `# comment`).
fn is_block_scalar_header(line: &str) -> bool {
    let Some((_, value)) = line.split_once(':') else {
        return false;
    };
    let value = value.trim();
    let Some(rest) = value.strip_prefix(['|', '>']) else {
        return false;
    };
    let after_indicators = rest.trim_start_matches(|c| matches!(c, '+' | '-' | '0'..='9'));
    after_indicators.is_empty()
        || (after_indicators.starts_with(char::is_whitespace)
            && after_indicators.trim_start().starts_with('#'))
}

/// Reconciles the vault with its projection: quotes colon-bearing frontmatter scalars,
/// appends unindexed notes to their parent MOC, then synchronizes the index.
///
/// Every write is committed under `VaultLock` through a tmp-file rename; `dry_run`
/// performs the full scan, reports the actions it would take, and writes nothing.
pub fn reconcile_vault(vault: &Path, dry_run: bool) -> Result<ReconcileReport> {
    let mut actions = Vec::new();

    // Held across every read-modify-write below so a concurrent edit between the
    // read and the rename can never be overwritten with stale bytes. Not nested:
    // nothing under this scope acquires the lock again (ADR-0003).
    let heal_lock = if dry_run {
        None
    } else {
        Some(VaultLock::acquire(vault)?)
    };

    for (rel, abs) in linkable_notes(vault)? {
        let text = match fs::read_to_string(&abs) {
            Ok(text) => text,
            // An unreadable note is skipped rather than aborting the heal of every
            // other note in the vault.
            Err(_) => continue,
        };
        let new_content = match quote_colon_scalars(&text, &rel, &mut actions) {
            Some(content) => content,
            None => continue,
        };
        if dry_run {
            continue;
        }
        write_atomic(&abs, &new_content)?;
    }

    for (rel, parent_moc_rel) in audit_links(vault)?.unindexed {
        let Some(parent_moc) = contained_path(vault, &parent_moc_rel).filter(|p| p.is_file())
        else {
            continue;
        };
        let mut moc_text = read_note_utf8(&parent_moc)
            .with_context(|| format!("Failed to read MOC {}", parent_moc.display()))?;
        let stem = file_stem_of(&rel);
        let rel_no_md = rel.strip_suffix(".md").unwrap_or(&rel);
        let target_link = format!("[[{rel_no_md}]]");
        let moc_uncode = strip_inline_code(&strip_fenced_code(&moc_text)).to_lowercase();
        let rel_lower = rel_no_md.to_lowercase();
        let stem_lower = stem.to_lowercase();
        if moc_uncode.contains(&format!("[[{rel_lower}]]"))
            || moc_uncode.contains(&format!("[[{rel_lower}|"))
            || moc_uncode.contains(&format!("[[{stem_lower}]]"))
            || moc_uncode.contains(&format!("[[{stem_lower}|"))
        {
            continue;
        }

        actions.push(format!(
            "Appended unindexed note '{rel}' to {parent_moc_rel}"
        ));
        if dry_run {
            continue;
        }
        if !moc_text.ends_with('\n') {
            moc_text.push('\n');
        }
        moc_text.push_str(&format!("- {target_link}\n"));
        write_atomic(&parent_moc, &moc_text)?;
    }
    drop(heal_lock);

    let mut con = open_cache_db(vault)?;
    let sync = if dry_run {
        sync_vault_index_dry_run(vault, &mut con)?
    } else {
        sync_vault_index(vault, &mut con)?
    };

    Ok(ReconcileReport {
        dry_run,
        actions,
        sync,
    })
}

/// File stem as written on disk — MOC entries link by the note's own capitalisation.
fn file_stem_of(rel: &str) -> String {
    Path::new(rel)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| rel.to_string())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TestItem {
    pub source: String,
    pub command: String,
    pub passed: bool,
    pub executed: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TestReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub results: Vec<TestItem>,
}

pub fn run_verification_tests(
    vault: &Path,
    note_filter: Option<&str>,
    dry_run: bool,
) -> Result<TestReport> {
    let _ = invariant_timeout()?;
    let _ = invariant_env_mode()?;
    let mut con = open_cache_db(vault)?;
    let _ = sync_vault_index(vault, &mut con)?;

    let sql = if note_filter.is_some() {
        "SELECT v.source_rel, v.command \
         FROM verifications v \
         LEFT JOIN entities e ON e.rel_path = v.source_rel \
         WHERE v.source_rel LIKE ?1 ESCAPE '\\' \
            OR COALESCE(e.stem, '') LIKE ?1 ESCAPE '\\' \
            OR COALESCE(e.title, '') LIKE ?1 ESCAPE '\\'"
    } else {
        "SELECT source_rel, command FROM verifications"
    };

    let mut stmt = con.prepare(sql)?;
    let rows: Vec<(String, String)> = if let Some(filt) = note_filter {
        let pat = format!("%{}%", crate::graph::escape_like(filt));
        stmt.query_map([pat], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if note_filter.is_some() && rows.is_empty() {
        bail!(
            "No 'bash:verify' invariants found for note filter '{}'",
            note_filter.unwrap_or_default()
        );
    }

    let mut results = Vec::new();
    let mut passed = 0;
    let mut failed = 0;
    let started = Instant::now();
    let total_budget = Duration::from_secs(INVARIANT_TOTAL_BUDGET_SECS);
    for (src, cmd) in rows {
        let elapsed = started.elapsed();
        if !dry_run && elapsed >= total_budget {
            failed += 1;
            results.push(TestItem {
                source: src,
                command: cmd,
                passed: false,
                executed: false,
                exit_code: 124,
                stdout: String::new(),
                stderr: format!(
                    "Not run: aggregate budget of {INVARIANT_TOTAL_BUDGET_SECS}s exhausted"
                ),
            });
            continue;
        }
        if dry_run {
            results.push(TestItem {
                source: src,
                command: cmd,
                passed: false,
                executed: false,
                exit_code: 0,
                stdout: "[DRY-RUN - not executed]".to_string(),
                stderr: String::new(),
            });
            continue;
        }

        let remaining_budget = total_budget.saturating_sub(elapsed);
        let (code, stdout, stderr) = run_invariant(&cmd, vault, remaining_budget);
        let ok = code == 0;
        if ok {
            passed += 1;
        } else {
            failed += 1;
        }
        results.push(TestItem {
            source: src,
            command: cmd,
            passed: ok,
            executed: true,
            exit_code: code,
            stdout,
            stderr,
        });
    }

    Ok(TestReport {
        total: results.len(),
        passed,
        failed,
        results,
    })
}

/// Returns true if `target` is a fragment (`#...`) or has an RFC 3986 URI scheme (`scheme:...`).
fn is_external_or_anchor_link(target: &str) -> bool {
    if target.starts_with('#') {
        return true;
    }
    if let Some((scheme, _)) = target.split_once(':') {
        let mut chars = scheme.chars();
        return scheme.len() >= 2
            && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    }
    false
}

fn strip_shell_quotes(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
                out.push(' ');
            }
            Some('"') => {
                if c == '\\' {
                    let _ = chars.next();
                } else if c == '"' {
                    quote = None;
                }
                out.push(' ');
            }
            _ => {
                if c == '\\' {
                    let _ = chars.next();
                    out.push(' ');
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    out.push(' ');
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

fn has_forbidden_redirection(unquoted: &str) -> bool {
    let sanitized = unquoted
        .replace(">>/dev/null", "")
        .replace(">> /dev/null", "")
        .replace("&>/dev/null", "")
        .replace("&> /dev/null", "")
        .replace(">/dev/null", "")
        .replace("> /dev/null", "")
        .replace("2>&1", "")
        .replace(">&2", "")
        .replace("1>&2", "");
    sanitized.contains('>')
}

fn strip_shell_comments(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    for line in command.split_inclusive('\n') {
        let mut prev_space = quote.is_none();
        let mut chars = line.char_indices().peekable();
        let mut cut = line.len();
        while let Some((idx, c)) = chars.next() {
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        quote = None;
                    }
                    prev_space = false;
                }
                Some('"') => {
                    if c == '\\' {
                        let _ = chars.next();
                    } else if c == '"' {
                        quote = None;
                    }
                    prev_space = false;
                }
                _ => {
                    if c == '\\' {
                        let _ = chars.next();
                        prev_space = false;
                    } else if c == '\'' || c == '"' {
                        quote = Some(c);
                        prev_space = false;
                    } else if c == '#' && prev_space {
                        cut = idx;
                        break;
                    } else {
                        prev_space = c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(');
                    }
                }
            }
        }
        out.push_str(&line[..cut]);
        if cut < line.len() && line.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Splits shell script into simple command word vectors, unquoting interior
/// single/double quotes and backslash escapes so obfuscated commands like `r""m`
/// or `"-delete"` are normalized identically to bash word expansion.
fn split_shell_commands(active: &str) -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current_cmd: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut paren_quotes: Vec<Option<char>> = Vec::new();
    let mut chars = active.chars().peekable();

    let flush_word = |word: &mut String, in_word: &mut bool, cmd: &mut Vec<String>| {
        if *in_word {
            cmd.push(std::mem::take(word));
            *in_word = false;
        }
    };
    let flush_cmd = |cmd: &mut Vec<String>, cmds: &mut Vec<Vec<String>>| {
        if !cmd.is_empty() {
            cmds.push(std::mem::take(cmd));
        }
    };

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    word.push(c);
                }
            }
            Some('"') => {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        word.push(next);
                    }
                } else if c == '"' {
                    quote = None;
                } else if c == '$' && chars.peek() == Some(&'(') {
                    chars.next();
                    paren_quotes.push(Some('"'));
                    quote = None;
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                } else if c == '`' {
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                } else {
                    word.push(c);
                }
            }
            _ => {
                if c == '\\' {
                    in_word = true;
                    if let Some(next) = chars.next() {
                        word.push(next);
                    }
                } else if c == '\'' || c == '"' {
                    in_word = true;
                    quote = Some(c);
                } else if c == '$' && chars.peek() == Some(&'(') {
                    chars.next();
                    paren_quotes.push(None);
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                } else if c == '(' {
                    paren_quotes.push(None);
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                } else if c == ')' {
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                    if let Some(saved) = paren_quotes.pop() {
                        quote = saved;
                    }
                } else if matches!(c, ';' | '|' | '&' | '`' | '\n' | '{' | '}') {
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                    flush_cmd(&mut current_cmd, &mut commands);
                } else if c.is_whitespace() {
                    flush_word(&mut word, &mut in_word, &mut current_cmd);
                } else {
                    in_word = true;
                    word.push(c);
                }
            }
        }
    }
    flush_word(&mut word, &mut in_word, &mut current_cmd);
    flush_cmd(&mut current_cmd, &mut commands);
    commands
}

fn is_dangerous_tee(args: &[String]) -> bool {
    let mut after_dd = false;
    let mut operands: Vec<&str> = Vec::new();
    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with('-') && arg != "-" {
            continue;
        }
        operands.push(arg.as_str());
    }
    operands.is_empty() || operands.iter().any(|op| *op != "/dev/null")
}

/// Security gate for invariant assertion commands.
/// Rejects dangerous, destructive, or system-modifying operations before bash execution.
fn is_dangerous_invariant_command(command: &str) -> bool {
    let active = strip_shell_comments(command);
    let unquoted = strip_shell_quotes(&active);
    if has_forbidden_redirection(&unquoted) {
        return true;
    }
    if active.contains(":(){ :|:& };:") || active.contains(":(){:|:&};:") {
        return true;
    }

    let lower = active.to_lowercase();
    if lower.contains("dd if=") || lower.contains("mkfs") {
        return true;
    }

    for words in split_shell_commands(&active) {
        for (idx, word) in words.iter().enumerate() {
            let low = word.to_ascii_lowercase();
            let base = low.rsplit('/').next().unwrap_or(low.as_str());
            let rest = &words[idx + 1..];
            match base {
                "rm" | "rmdir" | "shred" | "unlink" | "reboot" | "shutdown" | "passwd"
                | "poweroff" | "halt" => return true,
                "mkfs" => return true,
                "dd" if rest
                    .iter()
                    .any(|a| a.to_ascii_lowercase().starts_with("of=")) =>
                {
                    return true
                }
                "init" if rest.iter().any(|a| a == "0" || a == "6") => return true,
                "find" if rest.iter().any(|a| a.eq_ignore_ascii_case("-delete")) => return true,
                "tee" if is_dangerous_tee(rest) => return true,
                _ => {}
            }
        }
    }

    false
}

/// Environment variables an invariant keeps under `AKATSUKI_INVARIANT_ENV=clean`.
const CLEAN_ENV_ALLOWLIST: [&str; 3] = ["PATH", "HOME", "LANG"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum InvariantEnvMode {
    Inherit,
    Clean,
}

fn invariant_env_mode() -> Result<InvariantEnvMode> {
    match std::env::var("AKATSUKI_INVARIANT_ENV") {
        Err(std::env::VarError::NotPresent) => Ok(InvariantEnvMode::Inherit),
        Ok(raw) => match raw.trim() {
            "" | "inherit" => Ok(InvariantEnvMode::Inherit),
            "clean" => Ok(InvariantEnvMode::Clean),
            other => {
                bail!("Invalid AKATSUKI_INVARIANT_ENV '{other}': expected 'clean' or 'inherit'")
            }
        },
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("Invalid AKATSUKI_INVARIANT_ENV: non-UTF-8 value")
        }
    }
}

/// Spawns `bash -c` in its own process group with stdin closed. Vault-authored
/// shell is executed by design (see README trust model); the environment is
/// inherited unless `AKATSUKI_INVARIANT_ENV=clean` scrubs it to an allowlist.
fn spawn_invariant(
    command: &str,
    cwd: &Path,
    env_mode: InvariantEnvMode,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let script = format!("set -eo pipefail;\n{}", command);
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(&script)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if env_mode == InvariantEnvMode::Clean {
        cmd.env_clear();
        for key in CLEAN_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    cmd.spawn()
}

struct CappedPipe {
    buf: Arc<Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

/// Captures at most 2 MiB from `pipe` incrementally on a thread, then keeps draining
/// (and discarding) so the child never receives SIGPIPE and partial output survives
/// even if a `setsid` grandchild outlives a timeout.
fn drain_capped<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> Option<CappedPipe> {
    const MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024;
    let mut pipe = pipe?;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_writer = Arc::clone(&buf);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf_writer.lock() {
                        let remaining = MAX_CAPTURE_BYTES.saturating_sub(guard.len());
                        if remaining > 0 {
                            guard.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    Some(CappedPipe { buf, done: rx })
}

/// SIGKILLs the whole process group led by `pgid` (reaping background stragglers
/// such as `(sleep 30 &)`; ESRCH on an empty group is ignored). Must only be
/// called BEFORE `child.wait()` so the PGID cannot be reused by another process.
fn reap_group(pgid: u32) {
    let kill_bin = ["/bin/kill", "/usr/bin/kill"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("kill");
    let _ = Command::new(kill_bin)
        .arg("-KILL")
        .arg("--")
        .arg(format!("-{pgid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn received(pipe: Option<CappedPipe>, wait: Duration) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let _ = pipe.done.recv_timeout(wait);
    pipe.buf
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// Executes one invariant under a hard ceiling clamped to `remaining_budget`.
/// A wedged assertion (`nc -z`, an unbounded `curl`) must never stall the caller,
/// let alone the MCP request loop.
fn run_invariant(command: &str, cwd: &Path, remaining_budget: Duration) -> (i32, String, String) {
    if is_dangerous_invariant_command(command) {
        return (
            1,
            String::new(),
            "Security violation: command contains prohibited destructive or system-modifying operations".to_string(),
        );
    }
    let env_mode = match invariant_env_mode() {
        Ok(mode) => mode,
        Err(e) => return (1, String::new(), format!("{e:#}")),
    };
    let timeout = match invariant_timeout() {
        Ok(timeout) => timeout.min(remaining_budget.max(Duration::from_secs(1))),
        Err(e) => return (1, String::new(), format!("{e:#}")),
    };

    let mut child = match spawn_invariant(command, cwd, env_mode) {
        Ok(child) => child,
        Err(e) => return (1, String::new(), format!("Failed to spawn bash: {}", e)),
    };
    let pgid = child.id();
    let rx_out = drain_capped(child.stdout.take());
    let rx_err = drain_capped(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(done)) => {
                status = Some(done);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("Failed to await invariant: {}", e);
                reap_group(pgid);
                let _ = child.wait();
                return (
                    1,
                    String::new(),
                    format!("Failed to await invariant: {}", e),
                );
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            reap_group(pgid);
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let drain_wait = if timed_out {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(500)
    };
    let stdout = received(rx_out, drain_wait);
    let stderr = received(rx_err, drain_wait);

    if timed_out {
        return (
            124,
            String::from_utf8_lossy(&stdout).trim().to_string(),
            format!(
                "Timed out after {}s; process group killed",
                timeout.as_secs()
            ),
        );
    }

    let code = status.and_then(|s| s.code()).unwrap_or(1);
    (
        code,
        String::from_utf8_lossy(&stdout).trim().to_string(),
        String::from_utf8_lossy(&stderr).trim().to_string(),
    )
}
