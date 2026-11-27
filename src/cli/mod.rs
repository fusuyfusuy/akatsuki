//! Command-line interface definitions and dispatcher using clap.

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::fmt;
use std::path::PathBuf;

use crate::constants::{CLI_DEFAULT_LIMIT, VERSION};
use crate::graph::{calculate_blast_radius, extract_contract, traverse_graph};
use crate::mutations::{
    append_section_in_note, append_work_log, read_daily_note, replace_section_in_note,
    set_note_property, write_note,
};
use crate::search::{
    execute_sql_query, format_hits_compact, get_keypath, list_notes, list_projects, list_services,
    search_vault_with_notice,
};
use crate::storage::{
    extract_section, extract_toc, read_note_utf8, resolve_note_file_unique, resolve_vault_path,
};
use crate::verify::{
    lint_vault, reconcile_vault, run_verification_tests, verify_links, TestReport,
};

/// Sentinel returned after `lint`/`verify`/`test` has already rendered its
/// failure report, so `main` exits 1 via RAII unwind without re-printing errors.
#[derive(Debug)]
pub struct ReportedFailure;

impl fmt::Display for ReportedFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("verification check failed")
    }
}

impl std::error::Error for ReportedFailure {}

fn print_test_report(rep: &TestReport, dry_run: bool) {
    if dry_run {
        println!(
            "Dry-run: {} assertion(s) discovered, none executed",
            rep.total
        );
    } else {
        println!(
            "Ran {} verification assertion(s): {} PASSED, {} FAILED",
            rep.total, rep.passed, rep.failed
        );
    }
    for item in &rep.results {
        if !item.executed {
            println!("○ [{}] not executed: `{}`", item.source, item.command);
        } else if item.passed {
            println!("✅ [{}] exit 0: `{}`", item.source, item.command);
        } else {
            println!(
                "❌ [{}] exit {}: `{}`",
                item.source, item.exit_code, item.command
            );
            if !item.stderr.is_empty() {
                println!("    stderr: {}", item.stderr);
            }
        }
    }
}

#[derive(Parser)]
#[command(name = "akatsuki", version = VERSION, about = "Universal Living System Memory & Architectural Contracts Gateway")]
pub struct Cli {
    #[arg(long, global = true, help = "Explicit vault directory path")]
    pub vault: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    #[command(about = "Search living architecture notes via BM25, Candle vectors, or hybrid RRF")]
    Search {
        query: String,
        #[arg(short, long)]
        domain: Option<String>,
        #[arg(short = 'n', long, default_value_t = CLI_DEFAULT_LIMIT)]
        limit: usize,
        #[arg(short, long, default_value = "hybrid", value_parser = ["hybrid", "bm25", "vector"])]
        mode: String,
        #[arg(short = 'g', long)]
        with_graph: bool,
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(
        alias = "cat",
        about = "Read an akatsuki note or specific markdown section"
    )]
    Read {
        note: String,
        #[arg(short, long)]
        section: Option<String>,
        #[arg(
            long,
            conflicts_with = "section",
            help = "Print markdown table of contents outline"
        )]
        toc: bool,
        #[arg(
            short,
            long,
            help = "Maximum approximate tokens (~4 chars each) to return"
        )]
        budget: Option<usize>,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Extract token-dense machine boundary contract from note")]
    Contract {
        note: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Calculate architectural blast radius for a service or note")]
    Blast {
        target: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Traverse knowledge graph relations from an origin note")]
    Map {
        target: String,
        #[arg(short, long, default_value_t = 2)]
        depth: usize,
        #[arg(long, default_value = "both", value_parser = ["both", "down", "up"])]
        direction: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "List live containerized services, ports, and network topologies")]
    Services {
        #[arg(long)]
        json: bool,
    },

    #[command(about = "List active software project architectures and repository paths")]
    Projects {
        #[arg(long)]
        json: bool,
    },

    #[command(
        about = "O(1) exact property getter across services, entities, and note frontmatter"
    )]
    Get {
        keypath: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Execute read-only SQL query against SQLite projection cache")]
    Query {
        sql: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Record a telegraphic caveman work log entry into today's daily note")]
    Log {
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long, allow_hyphen_values = true)]
        summary: String,
        #[arg(short, long)]
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Write or update a note under process advisory lock")]
    Write {
        path: String,
        #[arg(short, long, allow_hyphen_values = true)]
        content: String,
        #[arg(long)]
        overwrite: bool,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Surgically replace a markdown section under a heading")]
    Replace {
        note: String,
        #[arg(short = 'H', long)]
        heading: String,
        #[arg(short, long, allow_hyphen_values = true)]
        content: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Set frontmatter YAML property on note")]
    Set {
        note: String,
        #[arg(short, long)]
        key: String,
        #[arg(short, long, allow_hyphen_values = true)]
        value: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Atomically append markdown bullets or text under a specific heading")]
    Append {
        note: String,
        #[arg(short = 'H', long)]
        heading: String,
        #[arg(short, long, allow_hyphen_values = true)]
        content: String,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Read today's or specified daily horizon and work ledger")]
    Daily {
        #[arg(short, long)]
        date: Option<String>,
        #[arg(long)]
        json: bool,
    },

    #[command(
        alias = "ls",
        about = "List notes in vault with optional domain filtering"
    )]
    List {
        #[arg(short, long)]
        domain: Option<String>,
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Statically lint notes for YAML frontmatter and schema conformance")]
    Lint {
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Verify bidirectional wikilinks and orphan notes across vault")]
    Verify {
        #[arg(long)]
        json: bool,
    },

    #[command(about = "Run living machine invariant tests (ports, containers, daemons)")]
    Test {
        note: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(
        about = "Rebuild the projection and repair frontmatter quoting and domain MOC links"
    )]
    Reconcile {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(
        about = "Provision Hugging Face Candle E5-Small model weights into ~/.cache/akatsuki"
    )]
    SetupModels {},

    #[command(about = "Start Model Context Protocol (MCP) JSON-RPC 2.0 stdio server")]
    Mcp {},
}

impl Commands {
    pub fn is_json(&self) -> bool {
        match self {
            Commands::Search { json, .. }
            | Commands::Read { json, .. }
            | Commands::Contract { json, .. }
            | Commands::Blast { json, .. }
            | Commands::Map { json, .. }
            | Commands::Services { json }
            | Commands::Projects { json }
            | Commands::Get { json, .. }
            | Commands::Query { json, .. }
            | Commands::Log { json, .. }
            | Commands::Write { json, .. }
            | Commands::Replace { json, .. }
            | Commands::Set { json, .. }
            | Commands::Append { json, .. }
            | Commands::Daily { json, .. }
            | Commands::List { json, .. }
            | Commands::Lint { json }
            | Commands::Verify { json }
            | Commands::Test { json, .. }
            | Commands::Reconcile { json, .. } => *json,
            Commands::SetupModels {} | Commands::Mcp {} => false,
        }
    }
}

pub fn run_cli(cli: Cli) -> Result<()> {
    if matches!(cli.command, Commands::SetupModels {}) {
        let status = crate::vectors::setup_models()?;
        println!("{}", status);
        return Ok(());
    }

    let vault = resolve_vault_path(cli.vault.as_deref())?;

    match cli.command {
        Commands::Search {
            query,
            domain,
            limit,
            mode,
            with_graph,
            compact,
            json,
        } => {
            let outcome = search_vault_with_notice(
                &vault,
                &query,
                domain.as_deref(),
                limit,
                with_graph,
                &mode,
            )?;
            let hits = outcome.hits;
            let degradation = outcome.notice.or_else(|| {
                if mode == "bm25" {
                    None
                } else {
                    crate::vectors::hybrid_note(&vault)
                }
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
                if let Some(note) = degradation {
                    eprintln!("⚠ {}", note);
                }
            } else if compact {
                println!("{}", format_hits_compact(&hits));
                if let Some(note) = degradation {
                    println!("⚠ {}", note);
                }
            } else {
                println!("Found {} matching note(s) [Mode: {}]:", hits.len(), mode);
                if let Some(note) = degradation {
                    println!("  ⚠ {}", note);
                }
                for h in hits {
                    println!(
                        "\n- **{}** (`{}`) [Score: {}]: {}",
                        h.title, h.rel_path, h.score, h.summary
                    );
                    if let Some(ref b) = h.breadcrumb {
                        println!("    Section: {}", b);
                    }
                    if !h.snippet.is_empty() {
                        println!("    Snippet: {}", h.snippet);
                    }
                }
            }
        }
        Commands::Read {
            note,
            section,
            toc,
            budget,
            json,
        } => {
            let note_path = resolve_note_file_unique(&vault, &note)?;
            let raw_content = read_note_utf8(&note_path)?;
            if toc {
                let toc_lines = extract_toc(&raw_content);
                let stem = note_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&note);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "path": note_path.display().to_string(),
                            "note": stem,
                            "toc": toc_lines,
                        }))?
                    );
                } else {
                    println!("Table of Contents for {}:", stem);
                    if toc_lines.is_empty() {
                        println!("  (no headings)");
                    } else {
                        for line in toc_lines {
                            println!("  {}", line);
                        }
                    }
                }
                return Ok(());
            }
            let content = if let Some(sec) = section {
                match extract_section(&raw_content, &sec) {
                    Some(text) => text,
                    None => {
                        let toc_lines = extract_toc(&raw_content);
                        let hint = if toc_lines.is_empty() {
                            "  (no headings)".to_string()
                        } else {
                            format!("  - {}", toc_lines.join("\n  - "))
                        };
                        anyhow::bail!(
                            "Section '{}' not found in '{}'.\nAvailable sections:\n{}",
                            sec,
                            note_path.display(),
                            hint
                        );
                    }
                }
            } else {
                raw_content
            };
            let content = crate::storage::apply_token_budget(&content, budget);
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "path": note_path.display().to_string(), "content": content })
                );
            } else {
                println!("{}", content);
            }
        }
        Commands::Contract { note, json } => {
            let contract = extract_contract(&vault, &note)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&contract)?);
            } else {
                println!("{}", serde_yaml::to_string(&contract)?);
            }
        }
        Commands::Blast { target, json } => {
            let blast = calculate_blast_radius(&vault, &target)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&blast)?);
            } else {
                println!("# 💥 Architectural Blast Radius: `{}`\n", blast.target);
                println!("## ⬆️ Upstream Dependents:");
                for u in &blast.upstream {
                    println!("- **`{}`** ({})", u.source_rel, u.relation_type);
                }
                println!("\n## ⬇️ Downstream Dependencies:");
                for d in &blast.downstream {
                    println!("- **`{}`** ({})", d.target_stem, d.relation_type);
                }
                println!("\n## 🎯 Boundary Sinks & Ports:");
                for s in &blast.boundary_sinks {
                    println!(
                        "- **{}** (`{}`): {} [host: {}, net: {}]",
                        s.name, s.container_prefix, s.ports, s.host, s.network
                    );
                }
            }
        }
        Commands::Map {
            target,
            depth,
            direction,
            json,
        } => {
            let map = traverse_graph(&vault, &target, depth, &direction)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&map.payload)?);
            } else {
                println!("{}", map.text);
            }
        }
        Commands::Services { json } => {
            let items = list_services(&vault)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                for s in items {
                    println!(
                        "- **{}** (ports: {}): {}",
                        s["name"].as_str().unwrap_or(""),
                        s["ports"].as_str().unwrap_or(""),
                        s["role"].as_str().unwrap_or("")
                    );
                }
            }
        }
        Commands::Projects { json } => {
            let items = list_projects(&vault)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                for p in items {
                    println!(
                        "- **{}** (`{}`): [{}] {}",
                        p["title"].as_str().unwrap_or(""),
                        p["stem"].as_str().unwrap_or(""),
                        p["status"].as_str().unwrap_or("unknown"),
                        p["summary"].as_str().unwrap_or("")
                    );
                }
            }
        }
        Commands::Get { keypath, json } => {
            let val = get_keypath(&vault, &keypath)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "keypath": keypath,
                        "value": val
                    }))?
                );
            } else {
                match val {
                    serde_json::Value::String(s) => println!("{}", s),
                    other => println!("{}", serde_json::to_string_pretty(&other)?),
                }
            }
        }
        Commands::Query { sql, json } => {
            let results = execute_sql_query(&vault, &sql)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for r in results {
                    println!("{}", serde_json::to_string(&r)?);
                }
            }
        }
        Commands::Log {
            project,
            summary,
            device,
            json,
        } => {
            let p_str = project.unwrap_or_default();
            let entry = append_work_log(&vault, &p_str, &summary, device.as_deref())?;
            if json {
                println!("{}", serde_json::json!({ "entry": entry }));
            } else {
                println!("Recorded: {}", entry);
            }
        }
        Commands::Write {
            path,
            content,
            overwrite,
            raw,
            json,
        } => {
            let p = write_note(&vault, &path, &content, overwrite, raw)?;
            if json {
                println!("{}", serde_json::json!({ "path": p.display().to_string() }));
            } else {
                println!("Note successfully written: {}", p.display());
            }
        }
        Commands::Replace {
            note,
            heading,
            content,
            json,
        } => {
            replace_section_in_note(&vault, &note, &heading, &content)?;
            if json {
                println!("{}", serde_json::json!({ "status": "ok" }));
            } else {
                println!("Section '{}' replaced successfully in '{}'", heading, note);
            }
        }
        Commands::Set {
            note,
            key,
            value,
            json,
        } => {
            set_note_property(&vault, &note, &key, &value)?;
            if json {
                println!("{}", serde_json::json!({ "status": "ok" }));
            } else {
                println!("Property '{}' updated in '{}'", key, note);
            }
        }
        Commands::Append {
            note,
            heading,
            content,
            json,
        } => {
            append_section_in_note(&vault, &note, &heading, &content)?;
            if json {
                println!("{}", serde_json::json!({ "status": "ok" }));
            } else {
                println!("Content appended under '{}' in '{}'", heading, note);
            }
        }
        Commands::Daily { date, json } => {
            let (content, exists) = read_daily_note(&vault, date.as_deref())?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "content": content, "exists": exists })
                );
            } else {
                println!("{}", content);
            }
        }
        Commands::List {
            domain,
            limit,
            json,
        } => {
            let mut notes = list_notes(&vault, domain.as_deref())?;
            if let Some(max_items) = limit {
                notes.truncate(max_items);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&notes)?);
            } else {
                for n in notes {
                    let stem = n["stem"].as_str().unwrap_or("");
                    let title = n["title"].as_str().unwrap_or("");
                    let rel = n["rel_path"].as_str().unwrap_or("");
                    println!("- **{}** (`{}`): {}", title, rel, stem);
                }
            }
        }
        Commands::Lint { json } => {
            let rep = lint_vault(&vault)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else if rep.passed {
                println!("PASSED: All {} notes conform to schema.", rep.total_notes);
            } else {
                println!("FAILED: {} violation(s) found:", rep.errors.len());
                for e in rep.errors {
                    println!("  - {}", e);
                }
            }
            if !rep.passed {
                return Err(ReportedFailure.into());
            }
        }
        Commands::Verify { json } => {
            let rep = verify_links(&vault)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else if rep.passed {
                println!("PASSED: Zero broken wikilinks, zero orphan notes.");
            } else {
                println!("FAILED: Verification issues found:");
                for (src, tgt) in rep.broken_wikilinks {
                    println!("  - Broken wikilink in '{}' -> [[{}]]", src, tgt);
                }
                for (src, tgt) in rep.broken_markdown_links {
                    println!("  - Broken markdown link in '{}' -> ({})", src, tgt);
                }
                for orph in rep.orphan_notes {
                    println!("  - Orphan note: {}", orph);
                }
            }
            if !rep.passed {
                return Err(ReportedFailure.into());
            }
        }
        Commands::Test {
            note,
            dry_run,
            json,
        } => {
            let rep = run_verification_tests(&vault, note.as_deref(), dry_run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                print_test_report(&rep, dry_run);
            }
            if rep.failed > 0 {
                return Err(ReportedFailure.into());
            }
        }
        Commands::Reconcile { dry_run, json } => {
            let report = reconcile_vault(&vault, dry_run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let prefix = if dry_run { "[DRY-RUN] " } else { "" };
                println!(
                    "{prefix}Vault reconciliation completed in {:.2}ms ({} notes total, {} added, {} updated, {} deleted).",
                    report.sync.duration_ms,
                    report.sync.total,
                    report.sync.added,
                    report.sync.updated,
                    report.sync.deleted
                );
                for action in &report.actions {
                    println!("  - {}", action);
                }
                for err in &report.sync.parse_errors {
                    println!("  - unindexable frontmatter: {}", err);
                }
                if let Some(note) = &report.sync.vectors {
                    println!("  - vectors: {}", note);
                }
            }
        }
        Commands::SetupModels {} => {
            let status = crate::vectors::setup_models()?;
            println!("{}", status);
        }
        Commands::Mcp {} => {
            crate::mcp::run_mcp_server(&vault)?;
        }
    }

    Ok(())
}
