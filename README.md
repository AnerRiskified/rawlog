# rawlog

An MCP server that gives coding agents memory by letting them search their own past sessions. It implements [The bitter lesson for agent memory](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory) (Arjun Kumar, December 2026). The post's argument: skip the extraction, summarization and embedding steps. Keep every session as an immutable event log and let the agent query it with full-text search and SQL, compressing only at query time.

rawlog reads the session logs of **Claude Code**, **Codex**, **OpenCode** and **Antigravity CLI** (`agy`) into one SQLite database with an FTS5 index. It serves that database over MCP (stdio) to all four, so any agent can find what any other agent did.

| Layer | In the post | In rawlog |
|---|---|---|
| L2 | Lossless, immutable event log | The `events` table: every user message, reply, reasoning step, tool call and tool result, verbatim. Rows are only appended, never updated or deleted, so the log outlives the agents' own cleanup. For example, Claude Code deletes transcripts after 30 days. |
| L1 | Index of high-scent pointers | Session titles plus bm25-ranked FTS5 snippets. Each one points at `session#seq`, which `sessions_read` opens. |
| L0 | Hot cache of facts, with event refs and invalidation | `cache_fact`: short facts with refs. Changing a fact supersedes the old row instead of deleting it. Agents see every cached fact at the start of each session without making a tool call. |

## Install

Requires Rust 1.91 or newer.

```sh
cargo install --git https://github.com/Anerco/rawlog    # or, from a clone: cargo install --path .
rawlog sync    # optional: index existing logs now rather than on the first server start
```

## Upgrading & migrations

Run these steps on any machine upgrading from an earlier `rawlog` version (or tell your agent: *"update rawlog and handle migrations"*):

1. **Install the latest binary and confirm the version:**
   ```sh
   cargo install --git https://github.com/Anerco/rawlog --force
   rawlog --version
   ```
2. **Optional — create or update `~/.config/rawlog/config.json`** to skip ephemeral `/tmp` directories and harness utility sessions on future syncs (see [Configuration](#configuration) below):
   ```json
   {
     "default": "save",
     "agents": {},
     "models": {},
     "model_contains": [],
     "exclude_sessions": [],
     "exclude_projects": ["/tmp", "/tmp/*"],
     "exclude_titles": [
       "T3 Code generateThreadTitle",
       "T3 Code generateBranchName",
       "Generate a title that will help the user*",
       "You generate concise git branch names*",
       "<command-name>/usage*",
       "<command-name>/compact*",
       "Reply with the single word*",
       "Reply with: ok"
     ]
   }
   ```
3. **Preview and run `rawlog clean`** (migrates older DBs in place, automatically creates a verified `0600` online backup `rawlog.db.backup-YYYYMMDD-HHMMSS` next to the DB before touching anything):
   ```sh
   rawlog clean --dry-run   # optional: preview what will be deduplicated/pruned
   rawlog clean             # backs up, deduplicates Claude forks, prunes trash, fixes titles, rebuilds FTS5 & compacts disk
   ```
   What `rawlog clean` does automatically (even if you have no `config.json`):
   - Takes a standalone online SQLite backup (`--no-backup` to skip).
   - Losslessly deduplicates Claude `forkedFrom` / background-compaction fork chains while preserving every unique post-fork event and linking `parent`.
   - Removes zero-event ghosts, system-only plugin stubs, sessions matching `config.json` exclusions, and universal `/tmp` / T3 title-gen / branch-gen / `/usage` / `/compact` utility sessions (`--keep-utility` to keep those).
   - Strips `<t3_code_instructions>`, `<runtime_info>`, and `<system-reminder>` wrappers, fixes boilerplate and `[T3 Code: ...]` delegated titles, and repairs misclassified `recall` tags.
   - Prunes stale `claude:*` cursors for transcripts already deleted on disk, rebuilds an optimized `events_fts` excluding `recall` and `ToolSearch`, creates secondary indexes (`events_ts`, `events_kind`, `sessions_parent`), verifies `PRAGMA quick_check` and FTS5 `integrity-check`, and swaps cleanly into place.
4. **Catch up and verify zero warnings:**
   ```sh
   rawlog sync
   ```
5. **Restart older agent sessions** so long-lived `rawlog` MCP processes from before the upgrade pick up the new binary and release the old unlinked DB file descriptor. Once you're happy with the upgraded index, delete the `.backup-*` file in `~/.local/share/rawlog/` to reclaim its disk space.

## Configuration

Optional file at `~/.config/rawlog/config.json` (or `$RAWLOG_CONFIG`). A missing file saves everything.

- `default`, `agents` (`"claude"`, `"codex"`, `"opencode"`, `"antigravity"`), `models` (`"<agent>:<model>"`), and `model_contains` (`[{"contains": "...", "mode": "off"}]`) accept modes `"save"`, `"readonly"`, or `"off"`.
- `exclude_sessions` skips exact session IDs.
- `exclude_projects` and `exclude_titles` accept `*` wildcard globs (e.g. `"/tmp/*"`, `"Generate a title*"`).

Skipped sessions still advance their `sources` cursor so `rawlog sync` does not re-read them on every run.

## Register with your agents

```sh
claude mcp add --scope user rawlog -- ~/.cargo/bin/rawlog
codex mcp add rawlog -- ~/.cargo/bin/rawlog
opencode mcp add --global rawlog -- ~/.cargo/bin/rawlog
agy mcp add rawlog ~/.cargo/bin/rawlog
```

Each agent starts its own `rawlog` process, and they all share one database. To pass an environment variable to rawlog:

| Agent | Flag | Where it goes |
|---|---|---|
| Claude Code | `-e KEY=value` | after the name |
| Codex, OpenCode | `--env KEY=value` | anywhere |
| agy | `--env KEY=value` | before the name |

For example:

```sh
claude mcp add --scope user rawlog -e RAWLOG_CLAUDE_DIRS=$HOME/.claude-work -- ~/.cargo/bin/rawlog
```

## Tools

| Tool | What it does |
|---|---|
| `sessions_list` | Lists sessions, most recent first, including model. Filters: agent, project, title, time range, `include_subagents`. |
| `sessions_search` | FTS5 search over every event, ranked by kind-weighted BM25 (favoring `user`/`assistant` dialogue over verbose tool outputs) with mild recency boost and a per-session cap (default 3). Supports phrases, `prefix*`, AND/OR/NOT, NEAR and `tool:Name`, auto-quoting punctuation in bare tokens. Filters: agent, session, `exclude_session`, project, event kind, time range. Sorts by relevance, newest or oldest. |
| `sessions_read` | Prints a session's events verbatim from `from_seq` to `to_seq`. Pass `id#seq` to read around a search hit; a negative `from_seq` counts from the end. Filter with `kinds` (e.g. `["user", "assistant"]`) or `compact: true` to clip verbose tool output. |
| `sessions_query` | Runs one read-only SQL statement on a read-only connection, with a 15 s time limit. |
| `cache_fact` | Saves, updates or invalidates an L0 fact. Each fact cites its source events as `session#seq`. |

Every result is capped at 40,000 characters and says how to fetch the rest. The tables available to `sessions_query`:

```sql
sessions(id, agent, project, title, started, updated, events, parent, model)
events(id, session_id, seq, ts, kind, tool, text)  -- kind: user, assistant, reasoning, tool_call, tool_result, system, recall
events_fts(text, tool)                             -- FTS5 over events, rowid = events.id
cache(key, value, refs, created, superseded)
```

Times are UTC, formatted `YYYY-MM-DD HH:MM:SS`.

## What it reads

| Agent | Source | Resumes from |
|---|---|---|
| Claude Code | `~/.claude/projects/*/*.jsonl`, including subagent transcripts. Also any directories in `$CLAUDE_CONFIG_DIR` and `$RAWLOG_CLAUDE_DIRS`. | byte offset |
| Codex | Rollouts in `$CODEX_HOME/sessions` and `$CODEX_HOME/archived_sessions`. Thread names come from `session_index.jsonl`. | byte offset |
| OpenCode | `$XDG_DATA_HOME/opencode/opencode.db` | message `seq` |
| Antigravity | `~/.gemini/antigravity-cli/conversations/*.db`, `~/.gemini/antigravity/conversations/*.db`, T3 Code provider dirs (`~/.t3/userdata/providers/antigravity/*/antigravity-acp/conversations/*.db`), and any `$RAWLOG_AGY_DIRS`, where each step is a protobuf blob. Titles and workspaces come from `conversation_summaries.db`. | step index |

**Keeping the index current**

- The server answers the MCP handshake immediately and catches up on new log entries in a background thread.
- Before each tool call, it indexes whatever was logged since the last call. This runs at most every 2 s and spends at most 3 s per call, so a search sees the conversation it is part of. If it runs out of time, the result says so.
- A message that is still being written, such as a streaming reply or a running tool, is skipped and picked up by a later sync. After 10 minutes without changes, it is treated as final.
- Several rawlog processes can write at once without conflict. The database uses WAL mode, each source keeps its own cursor, and each batch of new entries is written in one `BEGIN IMMEDIATE` transaction.

**What gets stored**

- Calls to rawlog's own tools and their results are stored with `kind = 'recall'` and kept out of the search index, so searches never return earlier searches.
- Inline base64 payloads and images are stored as placeholders such as `[image screenshot.png]`.
- The database holds everything your agents saw, including any secrets that appeared in tool output. It stays on your machine, and rawlog creates it readable only by you.

## How each agent sees cached facts

rawlog delivers cached facts in two places: the MCP server instructions and the `cache_fact` tool description. Not every client shows both to the model.

| Agent | When the model sees cached facts |
|---|---|
| Claude Code | At startup, from the server instructions |
| OpenCode | At startup, from the server instructions |
| Codex | At startup, from the `cache_fact` tool description (Codex does not show server instructions to the model) |
| Antigravity CLI | After one file read: agy saves the instructions to `~/.gemini/antigravity-cli/mcp/rawlog/instructions.md`, and the agent reads that file when it needs it |

A fact cached during a session reaches other agents when their next session starts.

## Command line

```
rawlog                     serve MCP over stdio (what the agents run)
rawlog sync                index everything new, prune stale Claude cursors, and print totals
rawlog clean [flags]       back up, deduplicate forks, prune trash, rebuild FTS5, and compact DB
                           flags: --dry-run, --no-backup, --keep-utility
rawlog rebuild-fts         rebuild the FTS5 index cleanly (excluding recall and ToolSearch noise)
rawlog call <tool> [json]  run one tool, e.g. rawlog call sessions_search '{"query": "flaky test"}'
```

## Environment

| Variable | Default | Purpose |
|---|---|---|
| `RAWLOG_DB` | `$XDG_DATA_HOME/rawlog/rawlog.db` | Database file |
| `RAWLOG_CLAUDE_DIRS` | none | Extra Claude Code config directories, separated by `:` |
| `RAWLOG_AGY_DIRS` | none | Extra Antigravity data directories (containing `conversations/`), separated by `:` |
| `CLAUDE_CONFIG_DIR` | none | Also read if set, for example when inherited from a Claude Code session started with it |
| `CODEX_HOME` | `~/.codex` | Codex home directory |
| `XDG_DATA_HOME` | `~/.local/share` | Where OpenCode's database and rawlog's live |

## Performance

Measured on one machine (WSL2) with a release build.

**Inputs**

| Agent | Log size |
|---|---|
| Claude Code | 1.07 GB of transcripts |
| Codex | 213 MB |
| OpenCode | 1.38 GB database |
| Antigravity | 83 MB |

**Results**

| Measurement | Result |
|---|---|
| First sync | 1,085 sessions and 299,591 events in 20–43 s, using about 27 MB of memory at peak |
| Database size | 719 MB: events 537 MB, full-text index 155 MB |
| Sync with nothing new | about 10 ms, 5 MB of memory |
| A search, including that sync | 10–40 ms |
| Tool schemas | about 4.7 KB of context |

## Limitations

- Antigravity conversations are read only from SQLite `.db` files, the format the CLI uses. Other formats are skipped, and only the CLI was tested.
- OpenCode is read from its SQLite database. Its older JSON-file storage is not read.
- The database grows over time as logs accumulate. Run `rawlog clean` to deduplicate/prune and compact it without losing history (deleting `rawlog.db` manually loses sessions the agents have already pruned).

## License

MIT. See [LICENSE](LICENSE).
