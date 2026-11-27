//! Knowledge graph, blast radius calculation, map traversal, and contract extraction.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::constants::{DOMAIN_SERVICES_CATALOG, MAX_MAP_NODES};
use crate::index::{extract_target_stem, open_synced_db};
use crate::storage::{parse_frontmatter, read_note_utf8, resolve_note_file_unique};

/// Escapes SQL LIKE special wildcard characters ('%', '_', '\').
pub(crate) fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Upstream dependents, downstream dependencies, and boundary sinks for a target.
#[derive(Debug, Serialize, Deserialize)]
pub struct BlastRadius {
    pub target: String,
    pub upstream: Vec<UpstreamRef>,
    pub downstream: Vec<DownstreamRef>,
    pub boundary_sinks: Vec<ServiceItem>,
}

/// A note that depends on the target, matched through `relations.target_stem`.
#[derive(Debug, Serialize, Deserialize)]
pub struct UpstreamRef {
    pub source_rel: String,
    pub relation_type: String,
}

/// A dependency declared by the target, matched through `relations.source_rel`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DownstreamRef {
    pub target_stem: String,
    pub relation_type: String,
}

/// A container/port allocation the indexer projected for a note.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceItem {
    pub name: String,
    pub container_prefix: String,
    pub ports: String,
    pub host: String,
    pub network: String,
    pub rel_path: String,
}

/// Edges leaving a note: by explicit relative path or by any indexed note with that stem.
const DOWNSTREAM_SQL: &str = "SELECT DISTINCT target_stem, relation_type FROM relations \
     WHERE source_rel = ?1 \
        OR (?3 = 0 AND source_rel IN (SELECT rel_path FROM entities WHERE stem = ?2))";

/// Vault-relative path of a stem, falling back to `{stem}.md` for unindexed notes.
/// Duplicate stems resolve to the lexicographically first path.
fn resolve_stem_rel_path(con: &Connection, stem: &str) -> Result<String> {
    let rel: Option<String> = con
        .query_row(
            "SELECT rel_path FROM entities WHERE stem = ?1 ORDER BY rel_path LIMIT 1",
            params![stem],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(rel
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| format!("{}.md", stem)))
}

fn target_rel_override(con: &Connection, target: &str) -> Result<Option<String>> {
    let trimmed = target.trim().trim_start_matches('/').replace('\\', "/");
    if !trimmed.contains('/') {
        return Ok(None);
    }
    let candidate = if trimmed.ends_with(".md") {
        trimmed
    } else {
        format!("{}.md", trimmed)
    };
    let found: Option<String> = con
        .query_row(
            "SELECT rel_path FROM entities WHERE rel_path = ?1 COLLATE NOCASE LIMIT 1",
            params![candidate],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Some(found.unwrap_or(candidate)))
}

fn indexed_entity_exists(con: &Connection, stem: &str, explicit_rel: Option<&str>) -> Result<bool> {
    if let Some(rel) = explicit_rel {
        return Ok(con.query_row(
            "SELECT EXISTS(SELECT 1 FROM entities WHERE rel_path = ?1 COLLATE NOCASE)",
            params![rel],
            |r| r.get(0),
        )?);
    }
    Ok(con.query_row(
        "SELECT EXISTS(SELECT 1 FROM entities WHERE stem = ?1)",
        params![stem],
        |r| r.get(0),
    )?)
}

fn query_boundary_sinks(
    con: &Connection,
    stem: &str,
    explicit_rel: Option<&str>,
) -> Result<Vec<ServiceItem>> {
    if let Some(rel) = explicit_rel {
        let mut stmt = con.prepare_cached(
            "SELECT DISTINCT name, container_prefix, ports, host, network, rel_path FROM services \
             WHERE rel_path = ?1 COLLATE NOCASE \
                OR (rel_path = ?2 AND (name = ?3 OR container_prefix = ?3))",
        )?;
        let rows = stmt
            .query_map(params![rel, DOMAIN_SERVICES_CATALOG, stem], |r| {
                Ok(ServiceItem {
                    name: r.get(0)?,
                    container_prefix: r.get(1)?,
                    ports: r.get(2)?,
                    host: r.get(3)?,
                    network: r.get(4)?,
                    rel_path: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok(rows);
    }

    let escaped_stem = escape_like(stem);
    let exact_rel = format!("{}.md", stem);
    let sink_rel = format!("%/{}.md", escaped_stem);
    let mut stmt = con.prepare_cached(
        "SELECT DISTINCT name, container_prefix, ports, host, network, rel_path FROM services \
         WHERE name = ?1 OR container_prefix = ?1 \
            OR ((rel_path = ?3 OR rel_path LIKE ?2 ESCAPE '\\') \
                AND rel_path != ?4)",
    )?;
    let rows = stmt
        .query_map(
            params![stem, sink_rel, exact_rel, DOMAIN_SERVICES_CATALOG],
            |r| {
                Ok(ServiceItem {
                    name: r.get(0)?,
                    container_prefix: r.get(1)?,
                    ports: r.get(2)?,
                    host: r.get(3)?,
                    network: r.get(4)?,
                    rel_path: r.get(5)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Computes the blast radius of `stem` against an already-reconciled index.
fn blast_radius_with(
    con: &Connection,
    stem: &str,
    explicit_rel: Option<&str>,
) -> Result<BlastRadius> {
    let mut stmt_up = con.prepare(
        "SELECT DISTINCT source_rel, relation_type FROM relations WHERE target_stem = ?1",
    )?;
    let upstream: Vec<UpstreamRef> = stmt_up
        .query_map(params![stem], |r| {
            Ok(UpstreamRef {
                source_rel: r.get(0)?,
                relation_type: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let (source_rel_arg, exact_flag) = match explicit_rel {
        Some(rel) => (rel.to_string(), 1i64),
        None => (format!("{}.md", stem), 0i64),
    };
    let mut stmt_down = con.prepare(DOWNSTREAM_SQL)?;
    let downstream: Vec<DownstreamRef> = stmt_down
        .query_map(params![source_rel_arg, stem, exact_flag], |r| {
            Ok(DownstreamRef {
                target_stem: r.get(0)?,
                relation_type: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut seen_sinks: HashSet<(String, String)> = HashSet::new();
    let mut boundary_sinks = Vec::new();
    for item in query_boundary_sinks(con, stem, explicit_rel)? {
        if seen_sinks.insert((item.name.clone(), item.rel_path.clone())) {
            boundary_sinks.push(item);
        }
    }

    Ok(BlastRadius {
        target: stem.to_string(),
        upstream,
        downstream,
        boundary_sinks,
    })
}

/// Calculates upstream dependents, downstream dependencies, and boundary sinks.
pub fn calculate_blast_radius(vault: &Path, target: &str) -> Result<BlastRadius> {
    let con = open_synced_db(vault)?;
    let explicit_rel = target_rel_override(&con, target)?;
    let stem = extract_target_stem(target);
    let known = indexed_entity_exists(&con, &stem, explicit_rel.as_deref())?;
    if explicit_rel.is_some() && !known {
        anyhow::bail!("Target path '{}' not found in vault index", target);
    }
    let radius = blast_radius_with(&con, &stem, explicit_rel.as_deref())?;
    if !known && radius.upstream.is_empty() && radius.boundary_sinks.is_empty() {
        anyhow::bail!(
            "Target '{}' not found: no indexed note, inbound link or service",
            target
        );
    }
    Ok(radius)
}

/// A relation row attached to a contract's note.
#[derive(Debug, Serialize, Deserialize)]
pub struct NoteRelation {
    pub relation_type: String,
    pub target: String,
}

/// Machine boundary contract of a single note.
#[derive(Debug, Serialize, Deserialize)]
pub struct NoteContract {
    pub stem: String,
    pub rel_path: String,
    pub title: String,
    pub note_type: String,
    pub summary: String,
    pub status: Option<String>,
    pub repo: Option<String>,
    pub host: Option<String>,
    pub network: Option<String>,
    pub ports: Vec<String>,
    pub relations: Vec<NoteRelation>,
    pub invariants: Vec<String>,
    pub dependencies: Vec<String>,
    pub dependents: Vec<String>,
    pub verifications: Vec<String>,
}

/// Extracts the machine boundary contract of the note named by `note_query`.
pub fn extract_contract(vault: &Path, note_query: &str) -> Result<NoteContract> {
    let note_path = resolve_note_file_unique(vault, note_query)?;

    let content = read_note_utf8(&note_path)?;
    let (fm, _) = parse_frontmatter(&content)
        .with_context(|| format!("Note '{}' has invalid frontmatter", note_path.display()))?;

    let stem = note_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let canon_vault = std::fs::canonicalize(vault).unwrap_or_else(|_| vault.to_path_buf());
    let rel_path = note_path
        .strip_prefix(&canon_vault)
        .or_else(|_| note_path.strip_prefix(vault))
        .unwrap_or(&note_path)
        .to_string_lossy()
        .replace('\\', "/");

    let title = fm
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(&stem)
        .to_string();
    let note_type = fm
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("note")
        .to_string();
    let summary = fm
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let status = fm
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let repo = fm
        .get("repo")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let host = fm
        .get("host")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let network = fm
        .get("network")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let con = open_synced_db(vault)?;

    // Scope ports and outgoing dependencies strictly to `rel_path` so duplicate
    // stems across domains never contaminate one another's contracts.
    let mut stmt_ports = con.prepare(
        "SELECT name, ports FROM services \
         WHERE rel_path = ?1 \
            OR ((name = ?2 OR container_prefix = ?2) \
                AND NOT EXISTS (SELECT 1 FROM entities e2 WHERE e2.stem = ?2 AND e2.rel_path != ?1))",
    )?;
    let ports: Vec<String> = stmt_ports
        .query_map(params![rel_path, stem], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, p)| !p.is_empty())
        .map(|(n, p)| format!("{}: {}", n, p))
        .collect();

    let mut stmt_up =
        con.prepare("SELECT DISTINCT source_rel FROM relations WHERE target_stem = ?1")?;
    let dependents: Vec<String> = stmt_up
        .query_map(params![stem], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut stmt_rel = con.prepare(
        "SELECT DISTINCT relation_type, target_stem FROM relations WHERE source_rel = ?1",
    )?;
    let relations: Vec<NoteRelation> = stmt_rel
        .query_map(params![rel_path], |r| {
            Ok(NoteRelation {
                relation_type: r.get(0)?,
                target: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let dependencies: Vec<String> = relations.iter().map(|r| r.target.clone()).collect();

    let mut stmt_inv =
        con.prepare("SELECT DISTINCT invariant_text FROM invariants WHERE source_rel = ?1")?;
    let invariants: Vec<String> = stmt_inv
        .query_map(params![rel_path], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut stmt =
        con.prepare("SELECT DISTINCT command FROM verifications WHERE source_rel = ?1")?;
    let verifications: Vec<String> = stmt
        .query_map(params![rel_path], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(NoteContract {
        stem,
        rel_path,
        title,
        note_type,
        summary,
        status,
        repo,
        host,
        network,
        ports,
        relations,
        invariants,
        dependencies,
        dependents,
        verifications,
    })
}

/// One node of a rendered traversal tree.
#[derive(Debug, Serialize)]
struct TreeNode {
    stem: String,
    rel_path: String,
    rel_type: String,
    cycle: bool,
    children: Vec<TreeNode>,
}

/// A boundary sink as carried in the map payload.
#[derive(Debug, Serialize)]
struct MapSink {
    name: String,
    ports: String,
    host: String,
    network: String,
    rel_path: String,
}

/// The map JSON payload, in traversal order.
#[derive(Debug, Serialize)]
struct MapPayloadJson<'a> {
    target: &'a str,
    rel_path: String,
    depth: usize,
    direction: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    downstream: &'a [TreeNode],
    upstream: &'a [TreeNode],
    boundary_sinks: &'a [MapSink],
}

/// Structured traversal plus its rendered ASCII tree.
#[derive(Debug)]
pub struct MapPayload {
    pub payload: serde_json::Value,
    pub text: String,
}

struct TraversalBudget<'a> {
    remaining_nodes: usize,
    truncated: bool,
    seen_depth: HashMap<String, usize>,
    edge_cache: &'a mut HashMap<String, Vec<(String, String)>>,
    rel_cache: &'a mut HashMap<String, String>,
}

fn resolve_stem_rel_path_cached(
    con: &Connection,
    stem: &str,
    cache: &mut HashMap<String, String>,
) -> Result<String> {
    let key = stem.to_lowercase();
    if let Some(rel) = cache.get(&key) {
        return Ok(rel.clone());
    }
    let rel = resolve_stem_rel_path(con, stem)?;
    cache.insert(key, rel.clone());
    Ok(rel)
}

/// Children reachable from `stem` by declared dependencies, up to `max_depth`.
fn traverse_down(
    con: &Connection,
    stem: &str,
    explicit_rel: Option<&str>,
    current_depth: usize,
    max_depth: usize,
    ancestors: &[String],
    budget: &mut TraversalBudget<'_>,
) -> Result<Vec<TreeNode>> {
    if current_depth >= max_depth {
        return Ok(Vec::new());
    }

    let key = explicit_rel
        .map(|r| format!("rel:{}", r.to_lowercase()))
        .unwrap_or_else(|| stem.to_lowercase());
    let rows = if let Some(cached) = budget.edge_cache.get(&key) {
        cached.clone()
    } else {
        let (rel_arg, exact_flag) = match explicit_rel {
            Some(rel) => (rel.to_string(), 1i64),
            None => (format!("{}.md", stem), 0i64),
        };
        let mut stmt = con.prepare_cached(DOWNSTREAM_SQL)?;
        let fetched: Vec<(String, String)> = stmt
            .query_map(params![rel_arg, stem, exact_flag], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        budget.edge_cache.insert(key, fetched.clone());
        fetched
    };

    if budget.remaining_nodes == 0 {
        if !rows.is_empty() {
            budget.truncated = true;
        }
        return Ok(Vec::new());
    }

    let mut children = Vec::with_capacity(rows.len());
    for (child_stem, relation_type) in rows {
        if budget.remaining_nodes == 0 {
            budget.truncated = true;
            break;
        }
        budget.remaining_nodes -= 1;

        let cycle = ancestors
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&child_stem));
        let mut nested = Vec::new();
        let next_depth = current_depth + 1;
        if !cycle && next_depth < max_depth {
            let child_rem = max_depth - next_depth;
            let child_key = child_stem.to_lowercase();
            let covered = budget
                .seen_depth
                .get(&child_key)
                .is_some_and(|&prev| prev >= child_rem);
            if !covered {
                let mut path = ancestors.to_vec();
                path.push(child_stem.clone());
                let had_budget = budget.remaining_nodes > 0;
                nested =
                    traverse_down(con, &child_stem, None, next_depth, max_depth, &path, budget)?;
                if had_budget {
                    budget.seen_depth.insert(child_key, child_rem);
                }
            }
        }
        children.push(TreeNode {
            rel_path: resolve_stem_rel_path_cached(con, &child_stem, budget.rel_cache)?,
            stem: child_stem,
            rel_type: relation_type,
            cycle,
            children: nested,
        });
    }
    Ok(children)
}

/// Dependents of `stem` that point at it through `relations.target_stem`.
fn traverse_up(
    con: &Connection,
    stem: &str,
    current_depth: usize,
    max_depth: usize,
    ancestors: &[String],
    budget: &mut TraversalBudget<'_>,
) -> Result<Vec<TreeNode>> {
    if current_depth >= max_depth {
        return Ok(Vec::new());
    }

    let key = stem.to_lowercase();
    let rows = if let Some(cached) = budget.edge_cache.get(&key) {
        cached.clone()
    } else {
        let mut stmt = con.prepare_cached(
            "SELECT DISTINCT source_rel, relation_type FROM relations WHERE target_stem = ?1",
        )?;
        let fetched: Vec<(String, String)> = stmt
            .query_map(params![stem], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        budget.edge_cache.insert(key, fetched.clone());
        fetched
    };

    if budget.remaining_nodes == 0 {
        if !rows.is_empty() {
            budget.truncated = true;
        }
        return Ok(Vec::new());
    }

    let mut children = Vec::with_capacity(rows.len());
    for (source_rel, relation_type) in rows {
        if budget.remaining_nodes == 0 {
            budget.truncated = true;
            break;
        }
        budget.remaining_nodes -= 1;

        let child_stem = extract_target_stem(&source_rel);
        let cycle = ancestors
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&child_stem));
        let mut nested = Vec::new();
        let next_depth = current_depth + 1;
        if !cycle && next_depth < max_depth {
            let child_rem = max_depth - next_depth;
            let child_key = child_stem.to_lowercase();
            let covered = budget
                .seen_depth
                .get(&child_key)
                .is_some_and(|&prev| prev >= child_rem);
            if !covered {
                let mut path = ancestors.to_vec();
                path.push(child_stem.clone());
                let had_budget = budget.remaining_nodes > 0;
                nested = traverse_up(con, &child_stem, next_depth, max_depth, &path, budget)?;
                if had_budget {
                    budget.seen_depth.insert(child_key, child_rem);
                }
            }
        }
        children.push(TreeNode {
            stem: child_stem,
            rel_path: source_rel,
            rel_type: relation_type,
            cycle,
            children: nested,
        });
    }
    Ok(children)
}

/// Collects every stem appearing in a tree, regardless of cycle marking.
fn collect_stems(nodes: &[TreeNode], stems: &mut BTreeSet<String>) {
    for node in nodes {
        stems.insert(node.stem.clone());
        collect_stems(&node.children, stems);
    }
}

/// Renders tree nodes recursively into ASCII/Markdown lines with cycle markers.
fn render_tree_lines(nodes: &[TreeNode], prefix: &str, out: &mut Vec<String>) {
    for (i, node) in nodes.iter().enumerate() {
        let is_last = i + 1 == nodes.len();
        let connector = if is_last { "└── " } else { "├── " };
        let rel_type = if node.rel_type.is_empty() {
            String::new()
        } else {
            format!("[{}] ", node.rel_type)
        };
        let cycle = if node.cycle { " ↺ (cycle)" } else { "" };
        let mut display = format!("**{}**", node.stem);
        if !node.rel_path.is_empty() && node.rel_path != format!("{}.md", node.stem) {
            display.push_str(&format!(" (`{}`)", node.rel_path));
        }
        out.push(format!(
            "{}{}{}{}{}",
            prefix, connector, rel_type, display, cycle
        ));

        if !node.children.is_empty() {
            let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });
            render_tree_lines(&node.children, &child_prefix, out);
        }
    }
}

/// Maps the knowledge graph around `target` up to `depth` hops in `direction`.
///
/// `depth` is clamped to 1..=5 and an unknown `direction` falls back to `both`,
/// matching the legacy traversal contract.
pub fn traverse_graph(
    vault: &Path,
    target: &str,
    depth: usize,
    direction: &str,
) -> Result<MapPayload> {
    let depth = depth.clamp(1, 5);
    let direction = direction.trim().to_lowercase();
    let direction = if matches!(direction.as_str(), "both" | "down" | "up") {
        direction
    } else {
        "both".to_string()
    };

    let con = open_synced_db(vault)?;
    let explicit_rel = target_rel_override(&con, target)?;
    let stem = extract_target_stem(target);
    let known = indexed_entity_exists(&con, &stem, explicit_rel.as_deref())?;
    if explicit_rel.is_some() && !known {
        anyhow::bail!("Target path '{}' not found in vault index", target);
    }
    let root = vec![stem.clone()];

    let mut down_cache = HashMap::new();
    let mut rel_cache = HashMap::new();
    let (downstream, down_truncated) = if direction == "both" || direction == "down" {
        let mut down_budget = TraversalBudget {
            remaining_nodes: MAX_MAP_NODES,
            truncated: false,
            seen_depth: HashMap::new(),
            edge_cache: &mut down_cache,
            rel_cache: &mut rel_cache,
        };
        let nodes = traverse_down(
            &con,
            &stem,
            explicit_rel.as_deref(),
            0,
            depth,
            &root,
            &mut down_budget,
        )?;
        (nodes, down_budget.truncated)
    } else {
        (Vec::new(), false)
    };

    let mut up_cache = HashMap::new();
    let (upstream, up_truncated) = if direction == "both" || direction == "up" {
        let mut up_budget = TraversalBudget {
            remaining_nodes: MAX_MAP_NODES,
            truncated: false,
            seen_depth: HashMap::new(),
            edge_cache: &mut up_cache,
            rel_cache: &mut rel_cache,
        };
        let nodes = traverse_up(&con, &stem, 0, depth, &root, &mut up_budget)?;
        (nodes, up_budget.truncated)
    } else {
        (Vec::new(), false)
    };
    let truncated = down_truncated || up_truncated;

    let mut stems: BTreeSet<String> = BTreeSet::new();
    stems.insert(stem.clone());
    collect_stems(&downstream, &mut stems);
    collect_stems(&upstream, &mut stems);

    let mut seen_sinks: HashSet<(String, String)> = HashSet::new();
    let mut sinks: Vec<MapSink> = Vec::new();
    for sink_stem in &stems {
        let sink_rel = if sink_stem.eq_ignore_ascii_case(&stem) {
            explicit_rel.as_deref()
        } else {
            None
        };
        for item in query_boundary_sinks(&con, sink_stem, sink_rel)? {
            if seen_sinks.insert((item.name.clone(), item.rel_path.clone())) {
                sinks.push(MapSink {
                    name: item.name,
                    ports: item.ports,
                    host: item.host,
                    network: item.network,
                    rel_path: item.rel_path,
                });
            }
        }
    }

    if !known && upstream.is_empty() && downstream.is_empty() && sinks.is_empty() {
        anyhow::bail!(
            "Target '{}' not found: no indexed note, link or service",
            target
        );
    }

    let fallback_rel = resolve_stem_rel_path_cached(&con, &stem, &mut rel_cache)?;
    let payload = serde_json::to_value(MapPayloadJson {
        target: &stem,
        rel_path: explicit_rel.unwrap_or(fallback_rel),
        depth,
        direction: &direction,
        truncated,
        downstream: &downstream,
        upstream: &upstream,
        boundary_sinks: &sinks,
    })?;

    let mut out = vec![format!(
        "# 🗺️ Knowledge Map: `{}` (depth: {}, direction: {})\n",
        stem, depth, direction
    )];
    if truncated {
        out.push(format!(
            "*(Traversal capped at {} nodes per direction; lower depth or focus a sub-node.)*\n",
            MAX_MAP_NODES
        ));
    }

    if direction == "both" || direction == "down" {
        out.push("## ⬇️ Downstream Dependencies (Required by Target)".to_string());
        if downstream.is_empty() {
            out.push(format!(
                "- *No downstream dependencies detected within depth {}.*",
                depth
            ));
        } else {
            out.push(format!("- **{}**", stem));
            render_tree_lines(&downstream, "  ", &mut out);
        }
        out.push(String::new());
    }

    if direction == "both" || direction == "up" {
        out.push("## ⬆️ Upstream Dependents (Affected Services / Entry Points)".to_string());
        if upstream.is_empty() {
            out.push(format!(
                "- *No upstream dependents detected within depth {}.*",
                depth
            ));
        } else {
            out.push(format!("- **{}**", stem));
            render_tree_lines(&upstream, "  ", &mut out);
        }
        out.push(String::new());
    }

    out.push("## 🔌 Boundary Sinks (Containers, Ports & Networks)".to_string());
    if sinks.is_empty() {
        out.push("- *No discrete container/port allocation mapped.*".to_string());
    } else {
        for sink in &sinks {
            let ports = if sink.ports.is_empty() {
                String::new()
            } else {
                format!(", Ports: `{}`", sink.ports)
            };
            let host = if sink.host.is_empty() {
                String::new()
            } else {
                format!(", Host: `{}`", sink.host)
            };
            let network = if sink.network.is_empty() {
                String::new()
            } else {
                format!(", Network: `{}`", sink.network)
            };
            out.push(format!(
                "- **Service `{}`** ({}){}{}{}",
                sink.name, sink.rel_path, ports, host, network
            ));
        }
    }

    Ok(MapPayload {
        payload,
        text: out.join("\n"),
    })
}
