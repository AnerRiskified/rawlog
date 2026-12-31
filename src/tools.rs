//! The tools: the post's sessions_list, sessions_search, sessions_read and sessions_query
//! over the event log (L2), and cache_fact for its L0 hot cache. Session titles and FTS5
//! snippets are the L1 index: scent that points into the log.

use crate::store::{self, MARK, Res, clip, now_ms};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Most characters one tool result may carry; the agent's context is the scarce resource.
const BUDGET: usize = 40_000;
const QUERY_TIME_LIMIT: Duration = Duration::from_secs(15);

const GUIDE: &str = "\
rawlog holds your own past sessions on this machine (Claude Code, Codex, OpenCode and Antigravity) as one immutable event log: every user message, reply, reasoning step, tool call and tool result, up to the moment of the call.

When a task touches earlier work, decisions, preferences, errors, commands or files, search the log instead of guessing or asking the user to repeat themselves: sessions_search (ranked to favor user/assistant dialogue over raw tool output; pass exclude_session to skip the current thread), then sessions_read around the best hits (pass \"id#seq\" and kinds=[\"user\",\"assistant\"] or compact=true to avoid dumping large tool outputs), then sessions_query for exact SQL. Snippets are leads: read the events before relying on them.

When you work out a fact that future sessions will need often (a preference, location, convention or decision), save it with cache_fact and cite the events it came from.";

/// The L0 cache, newest first: the facts every session starts with.
fn cached_facts(c: &Connection) -> String {
    let facts = c
        .prepare("SELECT key, value, refs, created FROM cache WHERE superseded IS NULL ORDER BY created DESC LIMIT 60")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    let mut out = String::new();
    for (key, value, refs, created) in facts {
        if out.len() > 6_000 {
            break;
        }
        let _ = write!(out, "\n- {key}: {value}");
        if let Some(refs) = refs {
            let _ = write!(out, " [{refs}]");
        }
        let _ = write!(out, " ({})", clip(&created, 10));
    }
    out
}

/// Server instructions: how to use the log, then the L0 cache. Claude Code and OpenCode
/// put these in context at startup, so cached facts cost no search at all.
pub fn instructions(c: &Connection) -> String {
    let facts = cached_facts(c);
    if facts.is_empty() {
        return GUIDE.to_owned();
    }
    format!("{GUIDE}\n\nCached facts (L0 cache over the log, newest first; refs are session#seq):{facts}")
}

/// The tools. Clients that do not show server instructions to the model (Codex) still show
/// tool descriptions, so the L0 cache rides along in `cache_fact`'s description when
/// `include_cache_in_tool` is true.
pub fn list(c: &Connection, include_cache_in_tool: bool) -> Value {
    let mut cache_doc = "L0 hot cache: save a short fact derived from the log that future sessions will need often (a preference, location, convention or decision). Every agent sees cached facts at startup, without searching. Cite the events it came from in refs. Saving an existing key supersedes it, keeping the old value as history; an empty value invalidates the key.".to_owned();
    if include_cache_in_tool {
        let facts = cached_facts(c);
        if !facts.is_empty() {
            let _ = write!(cache_doc, "\n\nCached now (newest first; refs are session#seq):{facts}");
        }
    }
    let agent = json!({"type": "string", "enum": ["claude", "codex", "opencode", "antigravity"], "description": "Only this agent's sessions."});
    let since = json!({"type": "string", "description": "UTC date or time, e.g. 2026-11-01 or 2026-11-01 14:00."});
    let project = json!({"type": "string", "description": "Substring of the project directory."});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let kind_enum = json!(["user", "assistant", "reasoning", "tool_call", "tool_result", "system"]);
    json!([
        {
            "name": "sessions_list",
            "title": "List past sessions",
            "description": "List past agent sessions (Claude Code, Codex, OpenCode, Antigravity), most recent first: id, last activity (UTC), agent, model, event count, project directory and title.",
            "inputSchema": {"type": "object", "properties": {
                "agent": agent,
                "project": project,
                "title": {"type": "string", "description": "Substring of the title."},
                "since": since,
                "until": since,
                "include_subagents": {"type": "boolean", "description": "Include child/subagent sessions (default true)."},
                "limit": {"type": "integer", "description": "Default 30, at most 200."},
                "offset": {"type": "integer"}
            }},
            "annotations": read_only
        },
        {
            "name": "sessions_search",
            "title": "Search past sessions",
            "description": "Full-text search (SQLite FTS5, kind-weighted BM25 favoring user/assistant dialogue over verbose tool outputs, capped to a few hits per session by default). Returns snippets with session id and event seq. FTS5 syntax works: \"exact phrase\", prefix*, AND/OR/NOT, NEAR(a b, 10), tool:Name. Punctuation in bare tokens (paths, hyphens, dots) is auto-quoted. Follow up with sessions_read.",
            "inputSchema": {"type": "object", "required": ["query"], "properties": {
                "query": {"type": "string"},
                "agent": agent,
                "session": {"type": "string", "description": "Only this session (id or id prefix)."},
                "exclude_session": {"type": "string", "description": "Skip this session (id or id prefix), e.g. the current thread."},
                "project": project,
                "kind": {"type": "string", "enum": kind_enum},
                "since": since,
                "until": since,
                "sort": {"type": "string", "enum": ["relevance", "newest", "oldest"], "description": "Default relevance."},
                "per_session": {"type": "integer", "description": "Max hits per session (default 3 across sessions; 0 for unlimited)."},
                "limit": {"type": "integer", "description": "Default 20, at most 100."}
            }},
            "annotations": read_only
        },
        {
            "name": "sessions_read",
            "title": "Read a past session",
            "description": "Read one session's events verbatim and in order, from from_seq to to_seq inclusive. session may be \"id#seq\" to read around a search hit. A negative from_seq counts from the end (-20 reads the last 20 events). Filter with kinds (e.g. [\"user\", \"assistant\"]) or compact=true to avoid dumping large tool outputs.",
            "inputSchema": {"type": "object", "required": ["session"], "properties": {
                "session": {"type": "string", "description": "Session id, id prefix, or id#seq (aliases: session_id, ref)."},
                "from_seq": {"type": "integer"},
                "to_seq": {"type": "integer"},
                "kinds": {"type": "array", "items": {"type": "string", "enum": kind_enum}, "description": "Only show events of these kinds, e.g. [\"user\", \"assistant\"]."},
                "compact": {"type": "boolean", "description": "Clip tool_call, tool_result and reasoning events to 300 chars while keeping user/assistant full."},
                "max_chars": {"type": "integer", "description": "Per event; default 4000."}
            }},
            "annotations": read_only
        },
        {
            "name": "sessions_query",
            "title": "SQL over past sessions",
            "description": "Run one read-only SQLite query over the log. Tables: sessions(id, agent, project, title, started, updated, events, parent, model); events(id, session_id, seq, ts, kind, tool, text) indexed on (session_id, seq), (ts) and (kind), where kind is user, assistant, reasoning, tool_call, tool_result, system or recall (calls to this server, kept out of search); events_fts, the FTS5 index of events(text, tool) with rowid = events.id (MATCH, bm25(events_fts), snippet(events_fts, 0, '[', ']', '…', 20)); cache(key, value, refs, created, superseded). Times are UTC 'YYYY-MM-DD HH:MM:SS'.",
            "inputSchema": {"type": "object", "required": ["sql"], "properties": {
                "sql": {"type": "string"},
                "max_rows": {"type": "integer", "description": "Default 100, at most 1000."}
            }},
            "annotations": read_only
        },
        {
            "name": "cache_fact",
            "title": "Cache a fact",
            "description": cache_doc,
            "inputSchema": {"type": "object", "required": ["key"], "properties": {
                "key": {"type": "string", "description": "Short and stable, e.g. user.timezone or repo.release_command."},
                "value": {"type": "string"},
                "refs": {"type": "array", "items": {"type": "string"}, "description": "Source events as session#seq."}
            }},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}
        }
    ])
}

pub fn call(c: &mut Connection, name: &str, args: &Value) -> Result<String, String> {
    let result = match name {
        "sessions_list" => list_sessions(c, args),
        "sessions_search" => search(c, args),
        "sessions_read" => read(c, args),
        "sessions_query" => query(c, args),
        "cache_fact" => cache_fact(args),
        _ => Err(format!("unknown tool: {name}").into()),
    };
    result.map_err(|e| e.to_string())
}

pub fn cli_call(name: &str, json: &str) -> Res<()> {
    let args: Value = serde_json::from_str(json)?;
    store::sync(&mut store::open(Duration::from_secs(60))?, None, &mut |m| eprintln!("{m}"))?;
    let text = call(&mut store::open_reader()?, name, &args)?;
    println!("{text}");
    Ok(())
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn int(args: &Value, key: &str) -> Option<i64> {
    match args.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn flag(args: &Value, key: &str) -> Option<bool> {
    match args.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A date or time argument in the stored form, so plain string comparison works.
fn when(s: &str, end_of_day: bool) -> String {
    let s = s.trim_end_matches('Z').replacen('T', " ", 1);
    if end_of_day && s.len() == 10 { format!("{s} 23:59:59") } else { s }
}

fn oneline(s: &str, max: usize) -> String {
    let mut out = String::new();
    for word in s.split_whitespace() {
        if out.len() >= max {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    clip(&out, max).to_owned()
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(path)
}

/// Human-readable short project label for search hits: turns T3 worktree paths like
/// `/home/aner/.t3/worktrees/outprinted/t3-9ae0...` into `outprinted (wt)` instead of
/// the opaque worktree hash.
pub fn display_project(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if let Some((_, rest)) = normalized.split_once("/.t3/worktrees/")
        && let Some(repo) = rest.split('/').find(|s| !s.is_empty())
    {
        return format!("{repo} (wt)");
    }
    if let Some((_, rest)) = normalized.split_once("/.t3/scratch/")
        && let Some(slug) = rest.split('/').find(|s| !s.is_empty())
    {
        return format!("scratch/{}", clip(slug, 32));
    }
    basename(path).to_owned()
}

/// SQL conditions joined with AND, each with one `?` placeholder.
#[derive(Default)]
struct Filter {
    sql: String,
    args: Vec<String>,
}

impl Filter {
    fn add(&mut self, cond: &str, arg: impl Into<String>) {
        self.sql.push_str(" AND ");
        self.sql.push_str(cond);
        self.args.push(arg.into());
    }
}

/// The full id of the one session whose id is `id` or starts with it.
fn resolve(c: &Connection, id: &str) -> Res<String> {
    let ids: Vec<String> = c
        .prepare_cached("SELECT id FROM sessions WHERE id >= ?1 AND id < ?1 || char(1114111) ORDER BY id = ?1 DESC, id LIMIT 2")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match ids.as_slice() {
        [] => Err(format!("no session id starts with {id:?}").into()),
        [first, ..] if first == id => Ok(first.clone()),
        [only] => Ok(only.clone()),
        _ => Err(format!("{id:?} matches more than one session; give more of the id").into()),
    }
}

fn list_sessions(c: &Connection, a: &Value) -> Res<String> {
    let limit = int(a, "limit").unwrap_or(30).clamp(1, 200);
    let offset = int(a, "offset").unwrap_or(0).max(0);
    let include_subagents = flag(a, "include_subagents").unwrap_or(true);
    let mut f = Filter::default();
    if let Some(v) = text(a, "agent") {
        f.add("agent = ?", v);
    }
    if let Some(v) = text(a, "project") {
        f.add("project LIKE '%' || ? || '%'", v);
    }
    if let Some(v) = text(a, "title") {
        f.add("title LIKE '%' || ? || '%'", v);
    }
    if let Some(v) = text(a, "since") {
        f.add("updated >= ?", when(v, false));
    }
    if let Some(v) = text(a, "until") {
        f.add("started <= ?", when(v, true));
    }
    let parent_cond = if include_subagents { "" } else { " AND parent IS NULL" };
    let total: i64 = c.query_row(
        &format!("SELECT count(*) FROM sessions WHERE events > 0{parent_cond}{}", f.sql),
        params_from_iter(&f.args),
        |r| r.get(0),
    )?;
    let mut stmt = c.prepare(&format!(
        "SELECT id, agent, model, updated, events, project, title FROM sessions
         WHERE events > 0{parent_cond}{} ORDER BY updated DESC LIMIT {limit} OFFSET {offset}",
        f.sql
    ))?;
    let mut rows = stmt.query(params_from_iter(&f.args))?;
    let mut body = String::new();
    let mut shown = 0;
    while let Some(r) = rows.next()? {
        let (id, agent, model, updated, events): (String, String, Option<String>, Option<String>, i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let (project, title): (Option<String>, Option<String>) = (r.get(5)?, r.get(6)?);
        let who = match model.as_deref().filter(|m| !m.is_empty() && *m != "<synthetic>") {
            Some(m) => format!("{agent}/{m}"),
            None => agent,
        };
        let _ = write!(
            body,
            "\n{id}  {}  {who}  {events} events  {}  {}",
            clip(updated.as_deref().unwrap_or("?"), 16),
            project.as_deref().unwrap_or("-"),
            oneline(title.as_deref().unwrap_or(""), 100)
        );
        shown += 1;
        if body.len() > BUDGET {
            break;
        }
    }
    Ok(match shown {
        0 => format!("{MARK} no sessions match"),
        n => format!("{MARK} sessions {}-{} of {total}, most recent first{body}", offset + 1, offset + n),
    })
}

struct Hit {
    id: i64,
    session: String,
    seq: i64,
    ts: Option<String>,
    kind: String,
    tool: Option<String>,
    agent: String,
    project: Option<String>,
    title: Option<String>,
    snippet: String,
    score: f64,
    live_self: bool,
}

fn kind_weight(kind: &str) -> f64 {
    match kind {
        "user" => 3.0,
        "assistant" => 2.5,
        "reasoning" => 1.15,
        "tool_call" => 0.45,
        "system" => 0.35,
        "tool_result" => 0.25,
        _ => 0.2,
    }
}

/// Parse stored UTC "YYYY-MM-DD HH:MM:SS" to Unix seconds for mild recency boosting.
fn parse_utc_secs(ts: &str) -> Option<i64> {
    let b = ts.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |from: usize, to: usize| ts.get(from..to)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

fn recency_boost(ts: Option<&str>, now_secs: i64) -> f64 {
    let Some(secs) = ts.and_then(parse_utc_secs) else { return 1.0 };
    let age_days = ((now_secs - secs).max(0) as f64) / 86_400.0;
    1.0 + 0.25 / (1.0 + age_days / 14.0)
}

/// True if this looks like the caller's own live turn-0 prompt just indexed seconds ago.
fn is_live_self_hit(seq: i64, kind: &str, ts: Option<&str>, now_secs: i64) -> bool {
    if seq != 0 || kind != "user" {
        return false;
    }
    ts.and_then(parse_utc_secs).is_some_and(|s| now_secs - s <= 25)
}

fn search(c: &Connection, a: &Value) -> Res<String> {
    let query = text(a, "query").ok_or("query is required")?;
    let limit = int(a, "limit").unwrap_or(20).clamp(1, 100) as usize;
    let has_session_filter = text(a, "session").is_some();
    let has_exclude_filter = text(a, "exclude_session").is_some();
    let has_kind_filter = text(a, "kind").is_some();
    let per_session = match int(a, "per_session") {
        Some(n) if n <= 0 => usize::MAX,
        Some(n) => n as usize,
        None if has_session_filter => usize::MAX,
        None => 3,
    };
    let mut f = Filter::default();
    if let Some(v) = text(a, "agent") {
        f.add("s.agent = ?", v);
    }
    if let Some(v) = text(a, "session") {
        f.add("e.session_id = ?", resolve(c, v.split('#').next().unwrap_or(v))?);
    }
    if let Some(v) = text(a, "exclude_session") {
        let prefix = v.split('#').next().unwrap_or(v);
        match resolve(c, prefix) {
            Ok(id) => f.add("e.session_id != ?", id),
            Err(_) => f.add("e.session_id NOT LIKE ? || '%'", prefix),
        }
    }
    if let Some(v) = text(a, "project") {
        f.add("s.project LIKE '%' || ? || '%'", v);
    }
    if let Some(v) = text(a, "kind") {
        f.add("e.kind = ?", v);
    }
    if let Some(v) = text(a, "since") {
        f.add("e.ts >= ?", when(v, false));
    }
    if let Some(v) = text(a, "until") {
        f.add("e.ts <= ?", when(v, true));
    }
    let sort_mode = text(a, "sort").unwrap_or("relevance");
    let now_secs = now_ms() / 1000;

    let fetch_candidates = |q: &str, extra_where: &str, order_sql: &str, pool: usize| -> rusqlite::Result<Vec<Hit>> {
        let sql = format!(
            "SELECT e.id, e.session_id, e.seq, e.ts, e.kind, e.tool, s.agent, s.project, s.title,
                    snippet(events_fts, -1, '[', ']', '…', 24), bm25(events_fts)
             FROM events_fts JOIN events e ON e.id = events_fts.rowid JOIN sessions s ON s.id = e.session_id
             WHERE events_fts MATCH ? AND e.kind != 'recall'{extra_where}{} ORDER BY {order_sql} LIMIT {pool}",
            f.sql
        );
        let mut stmt = c.prepare_cached(&sql)?;
        let params = std::iter::once(q).chain(f.args.iter().map(String::as_str));
        stmt.query_map(params_from_iter(params), |r| {
            let seq: i64 = r.get(2)?;
            let ts: Option<String> = r.get(3)?;
            let kind: String = r.get(4)?;
            let bm25: f64 = r.get(10)?;
            // bm25 is negative (more negative = better match).
            let score = bm25 * kind_weight(&kind) * recency_boost(ts.as_deref(), now_secs);
            let live_self = !has_session_filter && !has_exclude_filter && is_live_self_hit(seq, &kind, ts.as_deref(), now_secs);
            Ok(Hit {
                id: r.get(0)?,
                session: r.get(1)?,
                seq,
                ts,
                kind,
                tool: r.get(5)?,
                agent: r.get(6)?,
                project: r.get(7)?,
                title: r.get(8)?,
                snippet: r.get(9)?,
                score,
                live_self,
            })
        })?
        .collect()
    };

    let run = |q: &str| -> rusqlite::Result<Vec<Hit>> {
        match sort_mode {
            "newest" => fetch_candidates(q, "", "e.ts DESC", (limit * 4).clamp(80, 300)),
            "oldest" => fetch_candidates(q, "", "e.ts", (limit * 4).clamp(80, 300)),
            _ if has_kind_filter => {
                let mut rows = fetch_candidates(q, "", "rank", (limit * 6).clamp(120, 360))?;
                rows.sort_by(|a, b| a.score.total_cmp(&b.score));
                Ok(rows)
            }
            _ => {
                // Pull a dedicated dialogue pool so high-signal user/assistant hits can
                // never be pushed out of the candidate window by dense tool_result spam.
                let mut chat = fetch_candidates(
                    q,
                    " AND e.kind IN ('user', 'assistant', 'reasoning')",
                    "rank",
                    (limit * 4).clamp(80, 240),
                )?;
                let general = fetch_candidates(q, "", "rank", (limit * 6).clamp(120, 360))?;
                let mut seen: HashSet<i64> = chat.iter().map(|h| h.id).collect();
                for h in general {
                    if seen.insert(h.id) {
                        chat.push(h);
                    }
                }
                chat.sort_by(|a, b| a.score.total_cmp(&b.score));
                Ok(chat)
            }
        }
    };

    let sanitized = sanitize_fts(query);
    let mut note: Option<String> = None;
    let mut hits = run(&sanitized);
    let plain_words = words(query);
    let has_bool_ops = has_explicit_fts_ops(query);

    // If FTS5 still rejected syntax (e.g. malformed operators), retry as quoted AND words.
    if hits.is_err() && !plain_words.is_empty() {
        let all = plain_words.join(" ");
        hits = run(&all);
        if hits.is_ok() {
            note = Some(format!("searched as: {all}"));
        }
    }

    // Don't let a lone live self-hit on turn #0 stop us from finding real past sessions.
    let has_real_hit = |r: &rusqlite::Result<Vec<Hit>>| {
        r.as_ref().is_ok_and(|v| v.iter().any(|h| !h.live_self))
    };

    // Quorum partial fallback: only for plain multi-word queries without explicit boolean ops.
    if !has_real_hit(&hits) && !has_bool_ops && plain_words.len() >= 2 && plain_words.len() <= 10 {
        let any = plain_words.join(" OR ");
        if let Ok(mut partial) = run(&any) {
            let needles: Vec<String> = plain_words
                .iter()
                .map(|w| w.trim_matches(['"', '*']).to_ascii_lowercase())
                .filter(|w| !w.is_empty())
                .collect();
            let n = needles.len();
            let quorum = if n <= 2 { 1 } else { n.div_ceil(2) };
            let mut scored: Vec<(usize, Hit)> = partial
                .drain(..)
                .filter_map(|h| {
                    let hay = format!("{} {}", h.snippet, h.title.as_deref().unwrap_or("")).to_ascii_lowercase();
                    // Use a 5-char stem prefix for longer words so Porter-stemmed hits
                    // (e.g. "surfing" matching "[surfed]") count toward the quorum.
                    let matched = needles
                        .iter()
                        .filter(|t| {
                            let stem = if t.len() >= 5 { clip(t, 5) } else { t.as_str() };
                            hay.contains(stem)
                        })
                        .count();
                    (matched >= quorum).then_some((matched, h))
                })
                .collect();
            if !scored.is_empty() {
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.score.total_cmp(&b.1.score)));
                hits = Ok(scored.into_iter().map(|(_, h)| h).collect());
                note = Some(format!("0 exact matches for all terms; showing partial matches with ≥{quorum}/{n} terms"));
            }
        }
    }

    let raw_hits = hits.map_err(|e| format!("search failed ({e}); quote terms with punctuation, e.g. \"src/main.rs\""))?;
    let hits = diversify_hits(raw_hits, limit, per_session);

    let mut out = format!("{MARK} {} hit{} for {query}", hits.len(), if hits.len() == 1 { "" } else { "s" });
    if let Some(n) = note.filter(|_| !hits.is_empty()) {
        let _ = write!(out, " ({n})");
    } else if hits.is_empty() && has_bool_ops {
        out.push_str(" (try fewer terms or check boolean grouping)");
    }
    for (i, h) in hits.iter().enumerate() {
        if out.len() > BUDGET {
            let _ = write!(out, "\n(output limit reached after {i} hits; narrow the search to see the rest)");
            break;
        }
        let what = match &h.tool {
            Some(tool) => format!("{} {tool}", h.kind),
            None => h.kind.clone(),
        };
        let live_tag = if h.live_self { " [live]" } else { "" };
        let _ = write!(
            out,
            "\n{}. {}#{}  {}  {}  {what}{live_tag}  {} · {}\n   {}",
            i + 1,
            h.session,
            h.seq,
            clip(h.ts.as_deref().unwrap_or("?"), 16),
            h.agent,
            display_project(h.project.as_deref().unwrap_or("-")),
            oneline(h.title.as_deref().unwrap_or(""), 80),
            oneline(&h.snippet, 500)
        );
    }
    Ok(out)
}

/// Apply per-session cap, deduplicate identical cross-session clones, and move live
/// current-turn self-hits behind historical hits.
fn diversify_hits(mut hits: Vec<Hit>, limit: usize, per_session: usize) -> Vec<Hit> {
    // Stable partition: historical hits before brand-new live turn-0 self-hits.
    let (mut hist, live): (Vec<Hit>, Vec<Hit>) = hits.drain(..).partition(|h| !h.live_self);
    hist.extend(live);

    let mut out = Vec::with_capacity(limit.min(hist.len()));
    let mut by_session: HashMap<String, usize> = HashMap::new();
    let mut seen_content: HashSet<(Option<String>, String, Option<String>, String)> = HashSet::new();
    for h in hist {
        if out.len() >= limit {
            break;
        }
        let count = by_session.entry(h.session.clone()).or_default();
        if *count >= per_session {
            continue;
        }
        let sig = (
            h.ts.clone(),
            h.kind.clone(),
            h.tool.clone(),
            clip(&h.snippet, 80).to_owned(),
        );
        if !seen_content.insert(sig) {
            continue;
        }
        *count += 1;
        out.push(h);
    }
    out
}

fn has_explicit_fts_ops(query: &str) -> bool {
    query.contains('(')
        || query.contains(')')
        || query.contains(" OR ")
        || query.contains(" NOT ")
        || query.contains(" NEAR")
}

/// Sanitize a user/agent FTS5 query in place:
/// - Preserves `"quoted phrases"`, parentheses, `AND`/`OR`/`NOT`/`NEAR`, `text:`/`tool:` prefixes, and trailing `*`.
/// - Inserts explicit `AND` before `(` (except after `NEAR` or an operator) and after `)` where SQLite FTS5 rejects implicit AND.
/// - Quotes bare tokens containing punctuation (`gemini-api`, `round-4`, `src/main.rs`, `.codex`, `http://...`) while keeping trailing `*` outside quotes.
pub fn sanitize_fts(query: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Prev {
        None,
        Term,
        RParen,
        Op,
        Near,
        LParen,
    }

    let bytes = query.as_bytes();
    let mut i = 0;
    let mut out = String::with_capacity(query.len() + 16);
    let mut prev = Prev::None;
    let mut paren_depth: i32 = 0;

    let push_sep = |out: &mut String, need_and: bool| {
        if !out.is_empty() && !out.ends_with('(') && !out.ends_with(' ') {
            out.push(' ');
        }
        if need_and {
            out.push_str("AND ");
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'"' {
            let need_and = matches!(prev, Prev::RParen);
            push_sep(&mut out, need_and);
            out.push('"');
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        out.push_str("\"\"");
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = query[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            out.push('"');
            if i < bytes.len() && bytes[i] == b'*' {
                out.push('*');
                i += 1;
            }
            prev = Prev::Term;
            continue;
        }
        if b == b'(' {
            let need_and = matches!(prev, Prev::Term | Prev::RParen);
            if prev != Prev::Near {
                push_sep(&mut out, need_and);
            }
            out.push('(');
            paren_depth += 1;
            prev = Prev::LParen;
            i += 1;
            continue;
        }
        if b == b')' {
            if paren_depth > 0 {
                out.push(')');
                paren_depth -= 1;
                prev = Prev::RParen;
            }
            i += 1;
            continue;
        }
        // Bare token up to whitespace, parens, or quote.
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b'"') {
            i += 1;
        }
        let tok = &query[start..i];
        if matches!(tok, "AND" | "OR" | "NOT") {
            if matches!(prev, Prev::Term | Prev::RParen) {
                push_sep(&mut out, false);
                out.push_str(tok);
                prev = Prev::Op;
            }
            continue;
        }
        if tok == "NEAR" {
            let need_and = matches!(prev, Prev::RParen);
            push_sep(&mut out, need_and);
            out.push_str("NEAR");
            prev = Prev::Near;
            continue;
        }
        // Preserve comma-separated NEAR distance argument like `, 10` inside NEAR(...)
        if paren_depth > 0 && tok == "," {
            out.push(',');
            continue;
        }

        let need_and = matches!(prev, Prev::RParen);
        let (tok_clean, trailing_comma) = if paren_depth > 0 {
            match tok.strip_suffix(',') {
                Some(t) if !t.is_empty() => (t, ","),
                _ => (tok, ""),
            }
        } else {
            (tok, "")
        };
        let (col, body) = if let Some(rest) = tok_clean.strip_prefix("text:").filter(|r| !r.is_empty()) {
            (Some("text:"), rest)
        } else if let Some(rest) = tok_clean.strip_prefix("tool:").filter(|r| !r.is_empty()) {
            (Some("tool:"), rest)
        } else {
            (None, tok_clean)
        };
        let (core, star) = match body.strip_suffix('*') {
            Some(c) if !c.is_empty() => (c, "*"),
            _ => (body, ""),
        };
        let clean_bare = !core.is_empty() && core.chars().all(|c| c.is_alphanumeric() || c == '_');
        if clean_bare {
            push_sep(&mut out, need_and);
            if let Some(c) = col {
                out.push_str(c);
            }
            out.push_str(core);
            out.push_str(star);
            out.push_str(trailing_comma);
            prev = Prev::Term;
        } else if core.chars().any(char::is_alphanumeric) {
            // Quote tokens containing hyphens, dots, slashes, colons, etc.
            push_sep(&mut out, need_and);
            if let Some(c) = col {
                out.push_str(c);
            }
            let _ = write!(out, "\"{}\"{star}{trailing_comma}", core.replace('"', "\"\""));
            prev = Prev::Term;
        }
    }
    for _ in 0..paren_depth {
        out.push(')');
    }
    for op in [" AND", " OR", " NOT"] {
        if let Some(trimmed) = out.strip_suffix(op) {
            out = trimmed.to_owned();
        }
    }
    out
}

/// The query's words, each quoted so FTS5 takes punctuation (paths, flags, dotted names)
/// literally, keeping a trailing * as a prefix search.
fn words(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter(|w| !matches!(*w, "AND" | "OR" | "NOT" | "NEAR"))
        .filter_map(|w| {
            let core = w.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '/' | '.' | '-' | '@' | '#' | ':'));
            let core = core.trim_end_matches(['.', ':', '-']);
            core.chars().any(char::is_alphanumeric).then(|| {
                let star = if w.ends_with('*') { "*" } else { "" };
                format!("\"{}\"{star}", core.replace('"', "\"\""))
            })
        })
        .collect()
}

fn parse_kinds(a: &Value) -> Vec<String> {
    let valid = |k: &str| matches!(k, "user" | "assistant" | "reasoning" | "tool_call" | "tool_result" | "system" | "recall");
    match a.get("kinds") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|k| valid(k))
            .map(str::to_owned)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|k| valid(k))
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn read(c: &Connection, a: &Value) -> Res<String> {
    // Accept common parameter aliases (`session_id`, `ref`) so deferred-schema guesses still work.
    let arg = text(a, "session")
        .or_else(|| text(a, "session_id"))
        .or_else(|| text(a, "ref"))
        .ok_or("session is required")?;
    let (id, at) = match arg.split_once('#') {
        Some((id, seq)) => (id, seq.trim().parse::<i64>().ok()),
        None => (arg, None),
    };
    let id = resolve(c, id)?;
    let (agent, model, project, title, total): (String, Option<String>, Option<String>, Option<String>, i64) = c.query_row(
        "SELECT agent, model, project, title, events FROM sessions WHERE id = ?1",
        [&id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let kinds = parse_kinds(a);
    let compact = flag(a, "compact").unwrap_or(false);
    let mut from = int(a, "from_seq").or(at.map(|seq| (seq - 5).max(0))).unwrap_or(0);
    if from < 0 {
        from = (total + from).max(0);
    }
    let default_span = if !kinds.is_empty() || compact {
        if at.is_some() { 40 } else { 150 }
    } else if at.is_some() {
        15
    } else {
        29
    };
    let to = int(a, "to_seq").unwrap_or(from + default_span).min((total - 1).max(0));
    let max_chars = int(a, "max_chars").unwrap_or(4000).clamp(100, BUDGET as i64) as usize;
    let who = match model.as_deref().filter(|m| !m.is_empty() && *m != "<synthetic>") {
        Some(m) => format!("{agent}/{m}"),
        None => agent,
    };
    let mut out = format!(
        "{MARK} {who} session {id} · {} · {} · events {from}-{to} of {total}",
        project.as_deref().unwrap_or("-"),
        oneline(title.as_deref().unwrap_or(""), 100)
    );
    if !kinds.is_empty() {
        let _ = write!(out, " (kinds={})", kinds.join(","));
    } else if compact {
        out.push_str(" (compact)");
    }

    let mut stmt = c.prepare_cached(
        "SELECT seq, ts, kind, tool, text FROM events WHERE session_id = ?1 AND seq BETWEEN ?2 AND ?3 ORDER BY seq",
    )?;
    let mut rows = stmt.query((&id, from, to))?;
    let mut shown_any = false;
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(0)?;
        let kind: String = r.get(2)?;
        if !kinds.is_empty() && !kinds.iter().any(|k| k == &kind) {
            continue;
        }
        let room = BUDGET.saturating_sub(out.len());
        if room < 300 {
            let _ = write!(out, "\n\n(output limit reached; continue with from_seq={seq})");
            return Ok(out);
        }
        let (ts, tool): (Option<String>, Option<String>) = (r.get(1)?, r.get(3)?);
        let body = r.get_ref(4)?.as_str()?;
        let cap = if compact && matches!(kind.as_str(), "tool_call" | "tool_result" | "reasoning") {
            300.min(max_chars)
        } else {
            max_chars
        };
        let shown = clip(body, cap.min(room - 200));
        let _ = write!(out, "\n\n#{seq} {} {kind}", ts.as_deref().unwrap_or("?"));
        if let Some(tool) = tool {
            let _ = write!(out, " {tool}");
        }
        let _ = write!(out, "\n{shown}");
        if shown.len() < body.len() {
            let _ = write!(out, " … [{} more chars; raise max_chars to see them]", body.len() - shown.len());
        }
        shown_any = true;
    }
    if !shown_any && !kinds.is_empty() {
        out.push_str("\n\n(no events of those kinds in this seq range; widen from_seq/to_seq)");
    }
    if to + 1 < total {
        let _ = write!(out, "\n\n(more: from_seq={})", to + 1);
    }
    Ok(out)
}

fn query(c: &mut Connection, a: &Value) -> Res<String> {
    let sql = text(a, "sql").ok_or("sql is required")?;
    let max_rows = int(a, "max_rows").unwrap_or(100).clamp(1, 1000) as usize;
    let started = Instant::now();
    c.progress_handler(10_000, Some(move || started.elapsed() > QUERY_TIME_LIMIT))?;
    let out = run_sql(c, sql, max_rows);
    c.progress_handler(0, None::<fn() -> bool>)?;
    out.map_err(|e| match e.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::OperationInterrupted => {
            format!("query ran past {}s; narrow it (filter on events_fts MATCH, session_id or ts)", QUERY_TIME_LIMIT.as_secs()).into()
        }
        _ => e,
    })
}

fn run_sql(c: &Connection, sql: &str, max_rows: usize) -> Res<String> {
    let mut stmt = c.prepare(sql)?;
    if !stmt.readonly() {
        return Err("sessions_query only runs read-only statements".into());
    }
    let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let mut rows = stmt.query([])?;
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut size = 0;
    let mut more = false;
    while let Some(r) = rows.next()? {
        if table.len() == max_rows || size > BUDGET {
            more = true;
            break;
        }
        let row: Vec<String> = (0..columns.len()).map(|i| cell(r.get_ref(i))).collect();
        size += row.iter().map(String::len).sum::<usize>();
        table.push(row);
    }
    if let ([row], [column]) = (table.as_slice(), columns.as_slice()) {
        return Ok(format!("{MARK} {column}\n{}", clip(&row[0], BUDGET)));
    }
    let mut out = format!(
        "{MARK} {} row{}{}\n{}",
        table.len(),
        if table.len() == 1 { "" } else { "s" },
        if more { " shown, more not (use LIMIT/OFFSET or raise max_rows)" } else { "" },
        columns.join("\t")
    );
    for row in &table {
        out.push('\n');
        let cells: Vec<String> = row.iter().map(|v| clip(v, 2000).replace('\t', "\\t").replace('\r', "\\r").replace('\n', "\\n")).collect();
        out.push_str(&cells.join("\t"));
        if out.len() > BUDGET {
            out.push_str("\n(output limit reached)");
            break;
        }
    }
    Ok(out)
}

fn cell(v: rusqlite::Result<ValueRef>) -> String {
    match v {
        Ok(ValueRef::Null) => "NULL".to_owned(),
        Ok(ValueRef::Integer(i)) => i.to_string(),
        Ok(ValueRef::Real(f)) => f.to_string(),
        Ok(ValueRef::Text(t)) => String::from_utf8_lossy(t).into_owned(),
        Ok(ValueRef::Blob(b)) => format!("<{} byte blob>", b.len()),
        Err(e) => e.to_string(),
    }
}

fn cache_fact(a: &Value) -> Res<String> {
    let key = text(a, "key").ok_or("key is required")?;
    let value = text(a, "value").unwrap_or_default();
    if value.len() > 1000 {
        return Err("keep cached facts short (at most 1000 characters) and cite the events in refs instead".into());
    }
    let refs = match a.get("refs") {
        Some(Value::Array(refs)) => refs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        Some(Value::String(refs)) => refs.trim().to_owned(),
        _ => String::new(),
    };
    let mut conn = store::open(Duration::from_secs(10))?;
    let tx = conn.transaction()?;
    let replaced = tx.execute("UPDATE cache SET superseded = datetime('now') WHERE key = ?1 AND superseded IS NULL", [key])?;
    if !value.is_empty() {
        tx.execute(
            "INSERT INTO cache (key, value, refs) VALUES (?1, ?2, ?3)",
            (key, value, Some(&refs).filter(|r| !r.is_empty())),
        )?;
    }
    tx.commit()?;
    Ok(match (value.is_empty(), replaced) {
        (true, 0) => format!("{MARK} nothing cached under {key}"),
        (true, _) => format!("{MARK} invalidated {key}"),
        (false, 0) => format!("{MARK} cached {key}; agents see it from their next session"),
        (false, _) => format!("{MARK} updated {key}; the old value stays in the cache table as history"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Ev, Meta, append, init_schema};

    #[test]
    fn sanitize_fts_preserves_booleans_and_quotes_punctuation() {
        assert_eq!(sanitize_fts("gemini-api billing"), "\"gemini-api\" billing");
        assert_eq!(
            sanitize_fts("outprinted (tweet OR tweets) (reply OR post)"),
            "outprinted AND (tweet OR tweets) AND (reply OR post)"
        );
        assert_eq!(
            sanitize_fts("\"fit ring\" AND (\"printed\" OR \"caliper\")"),
            "\"fit ring\" AND (\"printed\" OR \"caliper\")"
        );
        assert_eq!(sanitize_fts("src/main.rs tool:Bash"), "\"src/main.rs\" tool:Bash");
        assert_eq!(sanitize_fts("NEAR(surf barrel, 5)"), "NEAR(surf barrel, 5)");
        assert_eq!(sanitize_fts("round-4*"), "\"round-4\"*");
        assert_eq!(sanitize_fts("foo NOT bar"), "foo NOT bar");
        assert_eq!(sanitize_fts("foo OR"), "foo");
    }

    #[test]
    fn quorum_fallback_avoids_single_word_or_spam() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let tx = conn.transaction().unwrap();
        append(&tx, "s1", "claude", &Meta::default(), &[Ev {
            ts: Some("2026-12-20 10:00:00".into()),
            kind: "assistant",
            tool: None,
            text: "only mentions outprinted here".into(),
        }]).unwrap();
        append(&tx, "s2", "claude", &Meta::default(), &[Ev {
            ts: Some("2026-12-20 10:01:00".into()),
            kind: "assistant",
            tool: None,
            text: "outprinted bambu plate slicing works well".into(),
        }]).unwrap();
        tx.commit().unwrap();

        // 5-word query where no row has all 5 words ("nonexistent" missing), quorum = 3/5:
        // s2 matches 4/5 and is returned; s1 only matches 1/5 ("outprinted") and is filtered out!
        let res = search(&conn, &json!({"query": "outprinted bambu plate slicing nonexistent"})).unwrap();
        assert!(res.contains("s2#0"), "expected s2 in quorum results:\n{res}");
        assert!(!res.contains("s1#0"), "single-word OR spam s1 should be excluded:\n{res}");
        assert!(res.contains("partial matches with ≥3/5 terms"), "expected clear quorum notice:\n{res}");
    }

    #[test]
    fn display_project_normalizes_t3_worktrees() {
        assert_eq!(
            display_project("/home/aner/.t3/worktrees/outprinted/t3-9ae01234"),
            "outprinted (wt)"
        );
        assert_eq!(display_project("/home/aner/surf-game"), "surf-game");
    }

    #[test]
    fn search_ranks_dialogue_above_tool_spam_and_caps_per_session() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let tx = conn.transaction().unwrap();
        // Session 1: 10 noisy tool_results spamming "playwright"
        let spam: Vec<Ev> = (0..10)
            .map(|i| Ev {
                ts: Some(format!("2026-12-20 10:00:{i:02}")),
                kind: "tool_result",
                tool: Some("Bash".into()),
                text: "node_modules/@playwright/test playwright playwright-core playwright".into(),
            })
            .collect();
        append(&tx, "sess-spam", "claude", &Meta { project: Some("/home/aner/outprinted".into()), ..Meta::default() }, &spam).unwrap();

        // Session 2: 1 concise assistant decision mentioning "playwright" once
        let chat = vec![Ev {
            ts: Some("2026-12-20 11:00:00".into()),
            kind: "assistant",
            tool: None,
            text: "We decided to run playwright headless via SwiftShader on Linux.".into(),
        }];
        append(&tx, "sess-chat", "claude", &Meta { project: Some("/home/aner/outprinted".into()), ..Meta::default() }, &chat).unwrap();
        tx.commit().unwrap();

        let res = search(&conn, &json!({"query": "playwright", "limit": 10})).unwrap();
        let lines: Vec<&str> = res.lines().filter(|l| l.starts_with("1. ") || l.contains("sess-spam")).collect();
        assert!(lines[0].contains("sess-chat"), "expected assistant hit #1, got:\n{res}");
        // per_session default 3 caps sess-spam to 3 hits
        assert_eq!(res.matches("sess-spam#").count(), 3, "expected per_session cap=3, got:\n{res}");

        // exclude_session works
        let excluded = search(&conn, &json!({"query": "playwright", "exclude_session": "sess-chat"})).unwrap();
        assert!(!excluded.contains("sess-chat"));
    }

    #[test]
    fn sessions_read_supports_aliases_kinds_and_compact() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let tx = conn.transaction().unwrap();
        let big = "x".repeat(2000);
        let evs = vec![
            Ev { ts: Some("2026-12-20 10:00:00".into()), kind: "user", tool: None, text: "please check".into() },
            Ev { ts: Some("2026-12-20 10:00:01".into()), kind: "tool_result", tool: Some("Bash".into()), text: big },
            Ev { ts: Some("2026-12-20 10:00:02".into()), kind: "assistant", tool: None, text: "all fixed".into() },
        ];
        append(&tx, "abc12345", "claude", &Meta::default(), &evs).unwrap();
        tx.commit().unwrap();

        // Alias `ref` + `kinds`
        let res = read(&conn, &json!({"ref": "abc12345", "kinds": ["user", "assistant"]})).unwrap();
        assert!(res.contains("please check"));
        assert!(res.contains("all fixed"));
        assert!(!res.contains("Bash"));

        // `compact: true` clips tool_result to 300 chars
        let compact = read(&conn, &json!({"session_id": "abc12345", "compact": true})).unwrap();
        assert!(compact.contains("1700 more chars"));
    }
}
