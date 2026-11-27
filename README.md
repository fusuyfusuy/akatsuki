# akatsuki

A compiled Rust CLI and native MCP stdio server for managing a high-level agent memory base in plain Markdown, backed by a rebuildable SQLite WAL projection.

Markdown files on disk are the single source of truth. `.akatsuki/cache.db` (SQLite WAL + FTS5, plus optional local Candle embeddings) is a derived projection that can be deleted and rebuilt at any time with `akatsuki reconcile`. Every read path reconciles on open so stale caches never answer "nothing found".

## Install

Lexical search (SQLite FTS5 BM25):

```bash
cargo install --path .
```

With local semantic vector search (`intfloat/multilingual-e5-small` via Candle, fused with BM25 through Reciprocal Rank Fusion):

```bash
cargo install --path . --features vectors
akatsuki setup-models   # downloads weights to ~/.cache/akatsuki/models/ (works before a vault exists)
```

## Vault layout

```text
vault/
├── .akatsuki/          # derived SQLite WAL projection cache (gitignored)
├── .akatsuki.lock      # advisory flockfile for serialized writes (gitignored)
├── AGENTS.md           # global architectural invariants
├── INDEX.md            # root map of contents
├── OPERATOR.md         # host/operator reference notes
├── 01-Daily/           # YYYY-MM-DD daily work logs and mutation audit trail
├── 20-Projects/        # project notes & Projects-MOC.md
├── 40-Systems/         # infrastructure notes, Services-Catalog.md & ADRs/
├── 50-Configs/         # raw config files (.yaml, .json, .conf, ...)
├── 60-Scripts/         # operational scripts (.sh, .py, ...)
└── _templates/         # optional templates (ignored consistently with node_modules/, __pycache__/)
```

`node_modules/`, `__pycache__/`, `_templates/`, and dot-prefixed entries are ignored uniformly across indexing, resolution, linting, link verification, and reconciliation.

## Core capabilities & safety boundaries

- **Parallel Merkle sync (schema v0.2.5)**: Blake3 content-hash change detection via Rayon with `O(log N)` FTS5 rowid maintenance, root/subdir unreadable-path protection, and automatic cache rebuild on schema mismatch.
- **Process-safe atomic mutations**: `write`, `set`, `append`, `replace`, and `log` acquire `vault/.akatsuki.lock` (`O_NOFOLLOW` + inode verification, 10s timeout), write via tmp-file + atomic rename, normalize vault-relative POSIX paths, preserve YAML comments on top-level scalar patches (with semantic post-check), auto-register new domain notes in their parent MOC, and release the lock before post-write index/vector sync.
- **Retrieval honesty**: `hybrid` falls back to BM25 when built without `--features vectors` or without weights and always surfaces an explicit `⚠` notice; `--mode vector` fails loudly instead of silently degrading.
- **Read-only SQL sandbox**: `query` runs `SELECT`/`WITH`/`EXPLAIN` on a dedicated `SQLITE_OPEN_READ_ONLY` + `query_only=ON` connection protected by a SQLite authorizer (blocking writes, `ATTACH`, `PRAGMA`, `pragma_*` tables, and `load_extension`), a 5s interrupt deadline, 500-row cap, 64-column cap, and 4 MiB cumulative byte ceiling (including blobs).
- **Machine invariant runner**: `test` executes `bash:verify` blocks in their own process group with a POSIX-aware destructive-command gate, stdin closed, 2 MiB capped output drain, 10s default per-command ceiling (`AKATSUKI_INVARIANT_TIMEOUT`), and a hard 300s aggregate run budget.
- **Spill-safe MCP server**: Supports both JSONL and RFC-9112 fail-closed `Content-Length` stdio framing, panic isolation, strict JSON-RPC 2.0 notification silence, valid-JSON 3,800-byte tool ceilings, and valid-JSON 64 KiB resource ceilings.

## CLI usage

```bash
# Search (modes: hybrid, bm25, vector)
akatsuki search "wireguard routing" --with-graph
akatsuki search "wireguard routing" --mode bm25 --compact

# Read a note, table of contents, or a single section (alias: cat)
akatsuki read Cluster-Topology --toc
akatsuki read Cluster-Topology --section "Routing" --budget 500

# Extract token-dense machine boundary contract (ports, relations, invariants, verifications)
akatsuki contract 40-Systems/Cluster-Topology.md

# Dependency graph and blast radius (bounded at MAX_MAP_NODES = 500 per direction)
akatsuki map auth-service --depth 2 --direction both
akatsuki blast auth-service

# O(1) keypath getter and read-only SQL over the SQLite projection
akatsuki get services.auth.ports
akatsuki query "SELECT rel_path, status FROM entities WHERE type = 'project'"

# Atomic mutations (advisory flock + atomic rename + provenance stamping)
akatsuki write 20-Projects/web.md --content "# Web"
akatsuki set 20-Projects/web --key status --value live
akatsuki append 20-Projects/web -H "Notes" -c "- rotated TLS cert"
akatsuki replace 20-Projects/web -H "Status" -c "Healthy."
akatsuki log --project web --summary "rotate edge cert -> renew SAN; exit 0"

# Health gates, invariants, and reconciliation
akatsuki list --domain 40-Systems --limit 20
akatsuki lint
akatsuki verify
akatsuki test --dry-run
akatsuki reconcile
```

Pass `--json` to any subcommand for structured stdout (errors emit `{"error": "..."}` on stdout when `--json` is set) or `--vault <dir>` to target a specific directory.

## MCP server

Run over stdio:

```json
{
  "mcpServers": {
    "akatsuki": {
      "command": "akatsuki",
      "args": ["mcp"],
      "env": {
        "AKATSUKI_VAULT": "/path/to/vault"
      }
    }
  }
}
```

### Tools (20)

| Tool | CLI | Arguments |
| :--- | :--- | :--- |
| `akatsuki_search` | `search` | `query`, `mode`, `domain`, `limit`, `with_graph` |
| `akatsuki_read` | `read` | `note` (`path`/`target`), `section`, `toc`, `budget` |
| `akatsuki_contract` | `contract` | `note` (`target`/`path`) |
| `akatsuki_blast` | `blast` | `target` (`note`/`path`) |
| `akatsuki_map` | `map` | `target` (`note`/`path`), `depth`, `direction` |
| `akatsuki_services` | `services` | *(none)* |
| `akatsuki_projects` | `projects` | *(none)* |
| `akatsuki_get` | `get` | `key` (`keypath`) |
| `akatsuki_query` | `query` | `sql` (read-only `SELECT`/`WITH`/`EXPLAIN`) |
| `akatsuki_list_notes` | `list` | `domain`, `limit` |
| `akatsuki_daily` | `daily` | `date` |
| `akatsuki_record_log` | `log` | `summary`, `project` *(optional)*, `device` |
| `akatsuki_write_note` | `write` | `path`, `content`, `overwrite`, `raw` |
| `akatsuki_set` | `set` | `note`, `key`, `value` |
| `akatsuki_append_section` | `append` | `note`, `heading`, `content` |
| `akatsuki_replace_section` | `replace` | `note`, `heading`, `content` |
| `akatsuki_lint` | `lint` | *(none)* |
| `akatsuki_verify` | `verify` | *(none)* |
| `akatsuki_test` | `test` | `note` (`target`), `dry_run` |
| `akatsuki_reconcile` | `reconcile` | `dry_run` |

All MCP tool responses stay within the 3,800-byte host spill ceiling (structured JSON tools degrade into bounded, valid JSON summary envelopes rather than mid-payload byte cuts).

### Resources

`resources/list`, `resources/templates/list`, and `resources/read` expose:
- Static resources: `akatsuki://services`, `akatsuki://projects`, `akatsuki://operator`, `akatsuki://daily`, `akatsuki://invariants`, `akatsuki://index`
- Template: `akatsuki://{note}`

Resource payloads are capped at 64 KiB (`application/json` resources are trimmed cleanly as valid JSON).

## Vault resolution & environment

Vault discovery checks, in order:
1. `--vault <dir>`
2. `$AKATSUKI_VAULT`
3. `AKATSUKI_VAULT=` in `~/.config/knowledge-base/env`
4. Upward directory walk from `cwd` (excluding `$HOME`) for `.akatsuki/`, `20-Projects/` + `40-Systems/`, or `INDEX.md` + `AGENTS.md`
5. Common local paths (`~/configs/knowledge-base/akatsuvault`, `~/configs/knowledge-base/akatsuki`, `~/.config/akatsuki`, `~/.akatsuki`, `~/akatsuki`)

Other environment variables:
- `AKATSUKI_HOST`: host name recorded in `updated_by` and `log` entries.
- `AKATSUKI_INVARIANT_TIMEOUT`: per-command timeout in seconds for `akatsuki test` (default `10`, clamped to the remaining 300s aggregate run budget).
- `AKATSUKI_INVARIANT_ENV`: `inherit` (default) or `clean` (`PATH`, `HOME`, `LANG` only).

**Trust model**: `akatsuki test` executes `bash:verify` code blocks from the vault in their own process group with stdin closed, a destructive-command gate, and output capped at 2 MiB. Only run `akatsuki test` on vaults you author or trust.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo clippy --features vectors --all-targets -- -D warnings
cargo test --features vectors --lib
```

## License

MIT
