//! Claude Code: one JSONL transcript per session at <config>/projects/<project>/<id>.jsonl,
//! and subagent transcripts at <project>/<id>/subagents/agent-*.jsonl.

use super::{Calls, read_lines, sig_of, text_of};
use crate::store::{Batch, Indexer, Res, home, iso_utc, strip_injected};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

struct Candidate {
    path: PathBuf,
    id: String,
    parent: Option<String>,
    fork_parent: Option<String>,
    sig: i64,
    key: String,
    mtime: u64,
}

pub fn sync(ix: &mut Indexer) -> rusqlite::Result<()> {
    let mut dirty = Vec::new();
    for dir in config_dirs() {
        let Ok(projects) = fs::read_dir(dir.join("projects")) else { continue };
        for project in projects.flatten() {
            let Ok(entries) = fs::read_dir(project.path()) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|x| x == "jsonl") {
                    if let Some(id) = stem(&path) {
                        collect(ix, path, id, None, &mut dirty);
                    }
                } else if entry.file_type().is_ok_and(|t| t.is_dir())
                    && let Ok(subagents) = fs::read_dir(path.join("subagents"))
                {
                    let parent = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    for sub in subagents.flatten() {
                        let sub = sub.path();
                        if sub.extension().is_some_and(|x| x == "jsonl")
                            && let Some(id) = stem(&sub)
                        {
                            collect(ix, sub, format!("{parent}/{id}"), Some(parent.clone()), &mut dirty);
                        }
                    }
                }
            }
        }
    }

    // Order dirty transcripts so parent sessions are always ingested before their
    // `forkedFrom` children (and top-level sessions before subagents).
    if dirty.len() > 1 {
        let fork_map: HashMap<&str, &str> = dirty
            .iter()
            .filter_map(|c| Some((c.id.as_str(), c.fork_parent.as_deref()?)))
            .collect();
        let depth = |id: &str| -> usize {
            let mut cur = id;
            let mut d = 0;
            while let Some(&next) = fork_map.get(cur) {
                d += 1;
                if d >= 64 || next == cur {
                    break;
                }
                cur = next;
            }
            d
        };
        let depths: Vec<usize> = dirty.iter().map(|c| depth(&c.id)).collect();
        let mut order: Vec<usize> = (0..dirty.len()).collect();
        order.sort_by_key(|&i| (dirty[i].parent.is_some(), depths[i], dirty[i].mtime));
        let mut slots: Vec<Option<Candidate>> = dirty.into_iter().map(Some).collect();
        dirty = order.into_iter().filter_map(|i| slots[i].take()).collect();
    }

    for c in dirty {
        ix.ingest_with_lookup(&c.key, c.sig, &c.id, "claude", |cursor, state, has_session| {
            parse(&c.path, cursor, state, c.parent, has_session)
        })?;
        if ix.out_of_time() {
            return Ok(());
        }
    }
    Ok(())
}

fn collect(ix: &Indexer, path: PathBuf, id: String, parent: Option<String>, out: &mut Vec<Candidate>) {
    let sig = sig_of(&path);
    let key = format!("claude:{}", path.display());
    if ix.known(&key).is_some_and(|k| k.fresh(sig)) {
        return;
    }
    let mtime = fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let fork_parent = if parent.is_none() { peek_fork_parent(&path) } else { None };
    out.push(Candidate { path, id, parent, fork_parent, sig, key, mtime });
}

/// Peek the first few lines of a dirty JSONL file to see if it was forked from another session.
fn peek_fork_parent(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut buf = String::new();
    for _ in 0..8 {
        buf.clear();
        let n = reader.read_line(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if !buf.contains("\"forkedFrom\"") {
            continue;
        }
        if let Ok(l) = serde_json::from_str::<Line>(&buf)
            && let Some(id) = l.forked_from.and_then(|f| f.session_id)
        {
            return Some(id);
        }
    }
    None
}

/// ~/.claude, $CLAUDE_CONFIG_DIR and any $RAWLOG_CLAUDE_DIRS.
fn config_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![home().join(".claude")];
    dirs.extend(std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from));
    if let Some(extra) = std::env::var_os("RAWLOG_CLAUDE_DIRS") {
        dirs.extend(std::env::split_paths(&extra));
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn stem(path: &Path) -> Option<String> {
    Some(path.file_stem()?.to_str()?.to_owned())
}

#[derive(Deserialize)]
struct ForkedFrom {
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type", borrow, default)]
    ty: Cow<'a, str>,
    #[serde(borrow, default)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    cwd: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    message: Option<&'a RawValue>,
    #[serde(rename = "isMeta", default)]
    is_meta: bool,
    #[serde(rename = "isCompactSummary", default)]
    compact_summary: bool,
    #[serde(rename = "forkedFrom", default)]
    forked_from: Option<ForkedFrom>,
    #[serde(borrow, default)]
    content: Option<&'a RawValue>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(rename = "aiTitle", default)]
    ai_title: Option<String>,
    #[serde(rename = "customTitle", default)]
    custom_title: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    model: Option<String>,
}

fn parse(
    path: &Path,
    cursor: i64,
    state: Option<String>,
    parent: Option<String>,
    has_session: &dyn Fn(&str) -> bool,
) -> Res<Batch> {
    let mut b = Batch { cursor, ..Batch::default() };
    b.meta.parent = parent;
    let mut calls = Calls::load(state);
    let mut parent_present: HashMap<String, bool> = HashMap::new();
    b.cursor = read_lines(path, cursor, |line| {
        if let Ok(l) = serde_json::from_str::<Line>(line) {
            record(l, &mut b, &mut calls, &mut parent_present, has_session);
        }
    })?;
    b.state = calls.save();
    Ok(b)
}

fn record(
    l: Line,
    b: &mut Batch,
    calls: &mut Calls,
    parent_present: &mut HashMap<String, bool>,
    has_session: &dyn Fn(&str) -> bool,
) {
    // Claude Code copies the parent's entire JSONL into a forked session (including T3
    // Code background compaction forks) and tags every copied line with `forkedFrom`.
    // When the parent session is already in rawlog, keep metadata as fallback but skip
    // re-indexing those inherited events.
    if let Some(ff) = l.forked_from {
        if b.meta.project.is_none()
            && let Some(cwd) = l.cwd.as_deref()
        {
            b.meta.project = Some(cwd.to_owned());
        }
        if b.meta.model.is_none()
            && let Some(msg) = l.message.and_then(|m| serde_json::from_str::<Message>(m.get()).ok())
        {
            b.meta.model = msg.model;
        }
        if let Some(pid) = ff.session_id.filter(|s| !s.is_empty()) {
            if b.meta.parent.is_none() {
                b.meta.parent = Some(pid.clone());
            }
            let exists = *parent_present.entry(pid.clone()).or_insert_with(|| has_session(&pid));
            if exists {
                return;
            }
        }
    }

    let ts = l.timestamp.as_deref().and_then(iso_utc);
    match &*l.ty {
        "user" | "assistant" if !l.is_meta => {
            if b.meta.project.is_none() {
                b.meta.project = l.cwd.map(Cow::into_owned);
            }
            let Some(msg) = l.message.and_then(|m| serde_json::from_str::<Message>(m.get()).ok()) else {
                return;
            };
            if b.meta.model.is_none() {
                b.meta.model = msg.model.clone();
            }
            let said = match (&*l.ty, l.compact_summary) {
                ("assistant", _) => "assistant",
                (_, true) => "system",
                _ => "user",
            };
            blocks(msg.content, said, &ts, b, calls);
        }
        "system" => {
            if let Some(text) = l.content.and_then(|c| serde_json::from_str::<String>(c.get()).ok()) {
                b.push(&ts, "system", None, text);
            }
        }
        "summary" => b.meta.title(l.summary.as_deref(), 1),
        "ai-title" => b.meta.title(l.ai_title.as_deref(), 1),
        "custom-title" => b.meta.title(l.custom_title.as_deref(), 2),
        _ => {}
    }
}

fn blocks(content: Value, said: &'static str, ts: &Option<String>, b: &mut Batch, calls: &mut Calls) {
    let items = match content {
        Value::String(text) => {
            let text = if said == "user" { strip_injected(&text) } else { text };
            return b.push(ts, said, None, text);
        }
        Value::Array(items) => items,
        _ => return,
    };
    for item in items {
        match item["type"].as_str().unwrap_or_default() {
            "text" => {
                let raw = text_of(&item["text"]);
                let text = if said == "user" { strip_injected(&raw) } else { raw };
                b.push(ts, said, None, text);
            }
            "thinking" => b.push(ts, "reasoning", None, text_of(&item["thinking"])),
            "tool_use" | "server_tool_use" => {
                let name = item["name"].as_str().unwrap_or("?");
                if let Some(id) = item["id"].as_str() {
                    calls.open(id, name);
                }
                b.push(ts, "tool_call", Some(name), item["input"].to_string());
            }
            t if t.ends_with("tool_result") => {
                let name = item["tool_use_id"].as_str().and_then(|id| calls.close(id));
                let mut text = strip_injected(&text_of(&item["content"]));
                if item["is_error"] == true {
                    text.insert_str(0, "[error] ");
                }
                b.push(ts, "tool_result", name.as_deref(), text);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn forked_from_skips_inherited_events_when_parent_exists_and_keeps_post_fork() {
        let dir = std::env::temp_dir().join(format!("rawlog-claude-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("child.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"user","timestamp":"2026-12-25T10:00:00Z","cwd":"/home/aner/app","forkedFrom":{{"sessionId":"parent-1","messageUuid":"u1"}},"message":{{"content":"old prompt","model":"claude-opus-5-6"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"assistant","timestamp":"2026-12-25T10:00:05Z","forkedFrom":{{"sessionId":"parent-1","messageUuid":"a1"}},"message":{{"content":[{{"type":"text","text":"old reply"}}],"model":"claude-opus-5-6"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"custom-title","customTitle":"T3 Code (background compaction)"}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","timestamp":"2026-12-25T10:05:00Z","message":{{"content":"brand new turn after fork"}}}}"#).unwrap();
        drop(f);

        // When parent exists: only post-fork event is kept; project, model, parent preserved; compaction title ignored.
        let b = parse(&path, 0, None, None, &|id| id == "parent-1").unwrap();
        assert_eq!(b.events.len(), 1);
        assert_eq!(b.events[0].text, "brand new turn after fork");
        assert_eq!(b.meta.parent.as_deref(), Some("parent-1"));
        assert_eq!(b.meta.project.as_deref(), Some("/home/aner/app"));
        assert_eq!(b.meta.model.as_deref(), Some("claude-opus-5-6"));
        assert!(b.meta.title.is_none());

        // When parent was pruned before rawlog ran: lossless fallback keeps all 3 events.
        let b2 = parse(&path, 0, None, None, &|_| false).unwrap();
        assert_eq!(b2.events.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }
}
