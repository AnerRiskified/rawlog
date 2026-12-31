//! `rawlog clean`: safe, lossless database cleanup, migration and compaction.
//!
//! Designed to run when upgrading from older rawlog versions (or periodically):
//!   1. Takes an online SQLite backup (`rawlog.db.backup-YYYYMMDD-HHMMSS`, mode 0600).
//!   2. Reads the live DB read-only and writes a fresh, compact `rawlog.db.clean`:
//!      - Removes zero-event ghost sessions, system-only stubs, and sessions excluded by
//!        `config.json` (plus universal `/tmp` & T3 title/branch/usage utility micro-sessions
//!        unless `--keep-utility` is passed).
//!      - Losslessly deduplicates Claude `forkedFrom` / background-compaction fork chains
//!        (keeping every unique post-fork event, setting `parent`, inheriting real titles,
//!        and never deduplicating events within the same session).
//!      - Strips harness boilerplate (`<t3_code_instructions>`, `<runtime_info>`,
//!        `<system-reminder>`), repairs boilerplate/delegated session titles, and repairs
//!        misclassified `recall` / rawlog-error tags.
//!      - Prunes stale `claude:<path>` cursors from `sources` for files already deleted on
//!        disk while keeping cursors for still-present excluded files so `rawlog sync` does
//!        not re-read them.
//!      - Builds a clean, optimized `events_fts` (excluding `recall` and `ToolSearch`) plus
//!        all secondary indexes, verifies SQLite & FTS5 integrity, and swaps cleanly into place.

use crate::store::{
    self, Config, Meta, Mode, Res, TOOLS, first_line, glob_match, is_boilerplate_title,
    is_file_io_tool, is_fts_eligible, now_ms, strip_injected, utc_secs,
};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_UTILITY_PROJECTS: [&str; 3] = [
    "/tmp",
    "/tmp/*",
    "*/.outprinted/documents/agents/*",
];

const DEFAULT_UTILITY_TITLES: [&str; 8] = [
    "T3 Code generateThreadTitle",
    "T3 Code generateBranchName",
    "Generate a title that will help the user*",
    "You generate concise git branch names*",
    "<command-name>/usage*",
    "<command-name>/compact*",
    "Reply with the single word*",
    "Reply with: ok",
];

#[derive(Default, Clone, Copy)]
pub struct CleanOpts {
    pub dry_run: bool,
    pub backup: bool,
    pub prune_utility: bool,
}

#[derive(Default, Debug)]
pub struct CleanReport {
    pub orig_sessions: usize,
    pub orig_events: usize,
    pub kept_sessions: usize,
    pub kept_events: usize,
    pub dropped_zero: usize,
    pub dropped_config: usize,
    pub dropped_utility: usize,
    pub dropped_pure_clone: usize,
    pub dropped_compaction_stub: usize,
    pub dropped_system_only: usize,
    pub dedup_events_removed: usize,
    pub boilerplate_events_cleaned: usize,
    pub boilerplate_bytes_stripped: usize,
    pub titles_fixed: usize,
    pub parent_titles_inherited: usize,
    pub recall_false_pos_fixed: usize,
    pub recall_err_fixed: usize,
    pub stale_sources_pruned: usize,
    pub fts_indexed: usize,
    pub orig_bytes: u64,
    pub final_bytes: u64,
    pub backup_path: Option<PathBuf>,
}

struct SessionRow {
    id: String,
    agent: String,
    project: Option<String>,
    title: Option<String>,
    started: Option<String>,
    updated: Option<String>,
    events: i64,
    parent: Option<String>,
    title_rank: i64,
    model: Option<String>,
}

struct EvRow {
    ts: Option<String>,
    kind: String,
    tool: Option<String>,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Fingerprint(u64, u64, usize);

fn fingerprint(ts: Option<&str>, kind: &str, tool: Option<&str>, text: &str) -> Fingerprint {
    let mut h1 = DefaultHasher::new();
    ts.hash(&mut h1);
    kind.hash(&mut h1);
    tool.hash(&mut h1);
    text.len().hash(&mut h1);
    text.hash(&mut h1);

    let mut h2: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |state: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *state ^= 0xff;
        *state = state.wrapping_mul(0x0000_0100_0000_01b3);
    };
    feed(&mut h2, ts.unwrap_or("").as_bytes());
    feed(&mut h2, kind.as_bytes());
    feed(&mut h2, tool.unwrap_or("").as_bytes());
    feed(&mut h2, text.as_bytes());

    Fingerprint(h1.finish(), h2, text.len())
}

pub fn cli_clean(args: &[&str]) -> Res<()> {
    let mut opts = CleanOpts { dry_run: false, backup: true, prune_utility: true };
    for &arg in args {
        match arg {
            "--dry-run" => opts.dry_run = true,
            "--no-backup" => opts.backup = false,
            "--keep-utility" => opts.prune_utility = false,
            "-h" | "--help" => {
                eprintln!(
                    "Usage: rawlog clean [--dry-run] [--no-backup] [--keep-utility]\n\n\
                     Back up rawlog.db, deduplicate Claude fork clones, purge empty/excluded/utility\n\
                     sessions, strip harness boilerplate, fix titles, rebuild FTS5, and compact disk."
                );
                return Ok(());
            }
            other => return Err(format!("unknown flag for clean: {other}").into()),
        }
    }
    let path = store::db_path();
    if !path.exists() {
        return Err(format!("database not found at {}", path.display()).into());
    }
    let started = Instant::now();
    let cfg = Config::load();
    let report = clean_db(&path, &cfg, opts)?;
    print_report(&path, &report, opts, started.elapsed());
    Ok(())
}

fn print_report(path: &Path, r: &CleanReport, opts: CleanOpts, elapsed: Duration) {
    let prefix = if opts.dry_run { "[dry-run] " } else { "" };
    if let Some(bp) = &r.backup_path {
        eprintln!("{prefix}backup: {} ({:.1} MB)", bp.display(), fs::metadata(bp).map_or(0, |m| m.len()) as f64 / 1_048_576.0);
    }
    eprintln!(
        "{prefix}sessions: {} -> {} (dropped: {} zero-event, {} config, {} utility/tmp, {} pure-clone, {} compaction-stub, {} system-only)",
        r.orig_sessions,
        r.kept_sessions,
        r.dropped_zero,
        r.dropped_config,
        r.dropped_utility,
        r.dropped_pure_clone,
        r.dropped_compaction_stub,
        r.dropped_system_only,
    );
    eprintln!(
        "{prefix}events:   {} -> {} ({} fork dupes removed, {} boilerplate cleaned [{:.2} MB], {} titles fixed, {} parent titles inherited)",
        r.orig_events,
        r.kept_events,
        r.dedup_events_removed,
        r.boilerplate_events_cleaned,
        r.boilerplate_bytes_stripped as f64 / 1_048_576.0,
        r.titles_fixed,
        r.parent_titles_inherited,
    );
    eprintln!(
        "{prefix}hygiene:  {} read_file recalls restored, {} rawlog errors moved to recall, {} stale source cursors pruned",
        r.recall_false_pos_fixed,
        r.recall_err_fixed,
        r.stale_sources_pruned,
    );
    if opts.dry_run {
        eprintln!("[dry-run] no changes written ({:.1}s). Run `rawlog clean` to apply.", elapsed.as_secs_f64());
    } else {
        eprintln!(
            "cleaned {} ({:.1} MB -> {:.1} MB, {} FTS-indexed events) in {:.1}s",
            path.display(),
            r.orig_bytes as f64 / 1_048_576.0,
            r.final_bytes as f64 / 1_048_576.0,
            r.fts_indexed,
            elapsed.as_secs_f64(),
        );
        eprintln!("note: restart any already-running agent sessions so they open the cleaned database and latest binary.");
    }
}

fn create_private_file(path: &Path) -> Res<()> {
    if path.exists() {
        fs::remove_file(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    }
    Ok(())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

fn db_total_bytes(path: &Path) -> u64 {
    [path.to_path_buf(), sidecar(path, "-wal"), sidecar(path, "-shm")]
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum()
}

fn online_backup(src_conn: &Connection, live_path: &Path) -> Res<PathBuf> {
    let stamp = utc_secs(now_ms() / 1000).replace(' ', "-").replace(':', "");
    let dst_path = sidecar(live_path, &format!(".backup-{stamp}"));
    create_private_file(&dst_path)?;
    let mut dst = Connection::open(&dst_path)?;
    {
        let backup = Backup::new(src_conn, &mut dst)?;
        backup.run_to_completion(4096, Duration::ZERO, None)?;
    }
    dst.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")?;
    let qc: String = dst.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if qc != "ok" {
        return Err(format!("backup integrity check failed: {qc}").into());
    }
    Ok(dst_path)
}

fn is_default_utility(project: Option<&str>, title: Option<&str>) -> bool {
    if let Some(p) = project
        && DEFAULT_UTILITY_PROJECTS.iter().any(|pat| glob_match(pat, p))
    {
        return true;
    }
    if let Some(t) = title
        && DEFAULT_UTILITY_TITLES.iter().any(|pat| glob_match(pat, t))
    {
        return true;
    }
    false
}

fn load_sessions(src: &Connection) -> rusqlite::Result<Vec<SessionRow>> {
    let has_model: i64 = src
        .prepare("SELECT count(*) FROM pragma_table_info('sessions') WHERE name = 'model'")?
        .query_row([], |r| r.get(0))?;
    let sql = if has_model > 0 {
        "SELECT id, agent, project, title, started, updated, events, parent, title_rank, model FROM sessions"
    } else {
        "SELECT id, agent, project, title, started, updated, events, parent, title_rank, NULL FROM sessions"
    };
    let mut stmt = src.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(SessionRow {
            id: r.get(0)?,
            agent: r.get(1)?,
            project: r.get(2)?,
            title: r.get(3)?,
            started: r.get(4)?,
            updated: r.get(5)?,
            events: r.get(6)?,
            parent: r.get(7)?,
            title_rank: r.get(8)?,
            model: r.get(9)?,
        })
    })?;
    rows.collect()
}

/// Core clean/migrate routine (used by `rawlog clean` and unit tests).
pub fn clean_db(live_path: &Path, cfg: &Config, opts: CleanOpts) -> Res<CleanReport> {
    let mut report = CleanReport { orig_bytes: db_total_bytes(live_path), ..CleanReport::default() };

    let src = Connection::open_with_flags(
        live_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src.busy_timeout(Duration::from_secs(30))?;

    if !opts.dry_run && opts.backup {
        report.backup_path = Some(online_backup(&src, live_path)?);
    }

    let clean_path = sidecar(live_path, ".clean");
    let mut dst: Option<Connection> = if opts.dry_run {
        None
    } else {
        for ext in ["", "-wal", "-shm"] {
            let p = sidecar(&clean_path, ext);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
        }
        create_private_file(&clean_path)?;
        let conn = Connection::open(&clean_path)?;
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA synchronous = OFF;
             PRAGMA journal_mode = MEMORY;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -131072;
             CREATE TABLE sessions (
               id TEXT PRIMARY KEY,
               agent TEXT NOT NULL,
               project TEXT,
               title TEXT,
               started TEXT,
               updated TEXT,
               events INTEGER NOT NULL DEFAULT 0,
               parent TEXT,
               model TEXT,
               title_rank INTEGER NOT NULL DEFAULT -1
             );
             CREATE TABLE events (
               id INTEGER PRIMARY KEY,
               session_id TEXT NOT NULL,
               seq INTEGER NOT NULL,
               ts TEXT,
               kind TEXT NOT NULL,
               tool TEXT,
               text TEXT NOT NULL,
               UNIQUE (session_id, seq)
             );
             CREATE VIRTUAL TABLE events_fts USING fts5 (
               text, tool, content = 'events', content_rowid = 'id',
               tokenize = 'porter unicode61 remove_diacritics 2'
             );
             CREATE TABLE cache (
               id INTEGER PRIMARY KEY,
               key TEXT NOT NULL,
               value TEXT NOT NULL,
               refs TEXT,
               created TEXT NOT NULL DEFAULT (datetime('now')),
               superseded TEXT
             );
             CREATE TABLE sources (
               key TEXT PRIMARY KEY,
               sig INTEGER NOT NULL,
               cursor INTEGER NOT NULL,
               state TEXT
             );",
        )?;
        Some(conn)
    };

    // 1. Copy cache & non-stale sources
    {
        let mut stmt = src.prepare("SELECT id, key, value, refs, created, superseded FROM cache")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if let Some(d) = dst.as_ref() {
                d.prepare_cached("INSERT INTO cache (id, key, value, refs, created, superseded) VALUES (?1,?2,?3,?4,?5,?6)")?
                    .execute((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))?;
            }
        }
    }
    {
        let mut stmt = src.prepare("SELECT key, sig, cursor, state FROM sources")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            if let Some(p) = key.strip_prefix("claude:")
                && !Path::new(p).exists()
            {
                report.stale_sources_pruned += 1;
                continue;
            }
            if let Some(d) = dst.as_ref() {
                d.prepare_cached("INSERT INTO sources (key, sig, cursor, state) VALUES (?1,?2,?3,?4)")?
                    .execute((&key, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?))?;
            }
        }
    }

    // 2. Load & pre-filter sessions
    let all_sessions = load_sessions(&src)?;
    report.orig_sessions = all_sessions.len();
    report.orig_events = all_sessions.iter().map(|s| s.events.max(0) as usize).sum();

    let mut claude_groups: BTreeMap<String, Vec<SessionRow>> = BTreeMap::new();
    let mut others: Vec<SessionRow> = Vec::new();
    for s in all_sessions {
        if s.events <= 0 {
            report.dropped_zero += 1;
            continue;
        }
        let meta = Meta {
            project: s.project.clone(),
            title: s.title.clone().map(|t| (t, s.title_rank)),
            parent: s.parent.clone(),
            model: s.model.clone(),
        };
        if cfg.mode_for_batch(&s.agent, &s.id, &meta, s.title.as_deref()) != Mode::Save {
            report.dropped_config += 1;
            continue;
        }
        if opts.prune_utility && is_default_utility(s.project.as_deref(), s.title.as_deref()) {
            report.dropped_utility += 1;
            continue;
        }
        if s.agent == "claude"
            && let Some(st) = s.started.clone()
        {
            claude_groups.entry(st).or_default().push(s);
        } else {
            others.push(s);
        }
    }

    let mut final_titles: HashMap<String, String> = HashMap::new();
    let mut need_parent_title: Vec<(String, String)> = Vec::new();

    // Helper closure to clean and write one session's events.
    let mut process = |s: SessionRow,
                       dedup_map: Option<&mut HashMap<Fingerprint, String>>,
                       group_root_title: Option<&str>,
                       dst: &mut Option<Connection>,
                       report: &mut CleanReport|
     -> rusqlite::Result<Option<String>> {
        let mut stmt = src.prepare_cached("SELECT ts, kind, tool, text FROM events WHERE session_id = ?1 ORDER BY seq")?;
        let raw_events: Vec<EvRow> = stmt
            .query_map([&s.id], |r| {
                Ok(EvRow { ts: r.get(0)?, kind: r.get(1)?, tool: r.get(2)?, text: r.get(3)? })
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut kept: Vec<EvRow> = Vec::with_capacity(raw_events.len());
        let mut session_fps: Vec<Fingerprint> = Vec::new();
        let mut inferred_parent: Option<String> = None;

        for mut ev in raw_events {
            if let Some(map) = dedup_map.as_deref() {
                let fp = fingerprint(ev.ts.as_deref(), &ev.kind, ev.tool.as_deref(), &ev.text);
                if let Some(prev_sid) = map.get(&fp) {
                    report.dedup_events_removed += 1;
                    inferred_parent = Some(prev_sid.clone());
                    continue;
                }
                session_fps.push(fp);
            }

            // Repair misclassified recall / rawlog error tags.
            let tool = ev.tool.as_deref().unwrap_or("");
            if ev.kind == "recall" && is_file_io_tool(tool) {
                ev.kind = "tool_result".to_owned();
                report.recall_false_pos_fixed += 1;
            } else if ev.kind == "tool_result" && TOOLS.iter().any(|n| tool.ends_with(n)) {
                ev.kind = "recall".to_owned();
                report.recall_err_fixed += 1;
            }

            // Strip harness wrappers from user & tool_result.
            if matches!(ev.kind.as_str(), "user" | "tool_result") && ev.text.contains('<') {
                let cleaned = strip_injected(&ev.text);
                if cleaned.len() != ev.text.len() {
                    report.boilerplate_bytes_stripped += ev.text.len().saturating_sub(cleaned.len());
                    report.boilerplate_events_cleaned += 1;
                    ev.text = cleaned;
                }
                if ev.text.is_empty() {
                    continue;
                }
            }

            kept.push(ev);
        }

        if kept.is_empty() {
            report.dropped_pure_clone += 1;
            return Ok(None);
        }

        // Drop compaction-only dead fork stubs & system-only startup-notice stubs.
        let has_real_turn = kept.iter().any(|e| e.kind != "system");
        if !has_real_turn {
            if dedup_map.is_some() && s.title.as_deref() == Some("T3 Code (background compaction)") {
                report.dropped_compaction_stub += 1;
                report.dedup_events_removed += kept.len();
            } else {
                report.dropped_system_only += 1;
            }
            return Ok(None);
        }

        // Also check first user prompt against default utility titles / config exclude_titles
        // (catches cases where an AI title hid a `/usage` or `Generate a title` stub? Only for tiny <=4 event utility stubs).
        let first_user_line = kept.iter().find(|e| e.kind == "user").map(|e| first_line(&e.text));
        if kept.len() <= 4
            && opts.prune_utility
            && is_default_utility(None, first_user_line)
        {
            report.dropped_utility += 1;
            return Ok(None);
        }

        // Determine clean title.
        let eff_parent = s.parent.or(inferred_parent);
        let mut title = s.title;
        let mut rank = s.title_rank;
        if title.as_deref().is_none_or(is_boilerplate_title) {
            if title.is_some() {
                report.titles_fixed += 1;
            }
            if let Some(gt) = group_root_title.filter(|t| !is_boilerplate_title(t)) {
                title = Some(gt.to_owned());
                rank = 1;
            } else if let Some(u) = first_user_line.filter(|u| !u.is_empty() && !is_boilerplate_title(u)) {
                title = Some(u.to_owned());
                rank = 0;
            } else {
                title = None;
                rank = -1;
            }
        }

        let started_ts = kept.iter().find_map(|e| e.ts.as_deref()).map(str::to_owned);
        let updated_ts = kept.iter().rev().find_map(|e| e.ts.as_deref()).map(str::to_owned);

        if let Some(d) = dst.as_mut() {
            let tx = d.transaction()?;
            tx.prepare_cached(
                "INSERT INTO sessions (id, agent, project, title, started, updated, events, parent, model, title_rank)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            )?
            .execute((
                &s.id,
                &s.agent,
                &s.project,
                &title,
                &started_ts,
                &updated_ts,
                kept.len() as i64,
                &eff_parent,
                &s.model,
                rank,
            ))?;
            let mut ins = tx.prepare_cached(
                "INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            for (seq, ev) in kept.iter().enumerate() {
                ins.execute((&s.id, seq as i64, &ev.ts, &ev.kind, &ev.tool, &ev.text))?;
            }
            drop(ins);
            tx.commit()?;
        }

        if let Some(map) = dedup_map {
            for fp in session_fps {
                map.entry(fp).or_insert_with(|| s.id.clone());
            }
        }

        report.kept_sessions += 1;
        report.kept_events += kept.len();
        for ev in &kept {
            if is_fts_eligible(&ev.kind, ev.tool.as_deref()) {
                report.fts_indexed += 1;
            }
        }
        if let Some(t) = &title {
            final_titles.insert(s.id.clone(), t.clone());
        } else if let Some(pid) = eff_parent {
            need_parent_title.push((s.id, pid));
        }
        Ok(title)
    };

    for (_started, mut grp) in claude_groups {
        if grp.len() == 1 {
            let s = grp.pop().unwrap();
            process(s, None, None, &mut dst, &mut report)?;
        } else {
            // Process smallest/oldest prefix session first so promoted forks keep only post-fork events.
            grp.sort_by(|a, b| {
                a.events
                    .cmp(&b.events)
                    .then_with(|| a.updated.cmp(&b.updated))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let mut best_title: Option<String> = grp
                .iter()
                .find_map(|s| s.title.as_deref().filter(|t| !is_boilerplate_title(t)).map(str::to_owned));
            let mut dedup_map: HashMap<Fingerprint, String> = HashMap::new();
            for s in grp {
                let t = process(s, Some(&mut dedup_map), best_title.as_deref(), &mut dst, &mut report)?;
                if best_title.is_none()
                    && let Some(t) = t.filter(|t| !is_boilerplate_title(t))
                {
                    best_title = Some(t);
                }
            }
        }
    }

    for s in others {
        process(s, None, None, &mut dst, &mut report)?;
    }

    // Inherit parent titles onto subagents / promoted forks that had no title.
    for (sid, pid) in need_parent_title {
        if let Some(pt) = final_titles.get(&pid) {
            if let Some(d) = dst.as_ref() {
                d.prepare_cached("UPDATE sessions SET title = ?1, title_rank = 0 WHERE id = ?2 AND title IS NULL")?
                    .execute((pt, &sid))?;
            }
            report.parent_titles_inherited += 1;
        }
    }

    if let Some(d) = dst {
        // 3. Build optimized FTS5 index & secondary indexes.
        d.execute(
            "INSERT INTO events_fts(rowid, text, tool)
             SELECT id, text, tool FROM events
             WHERE kind != 'recall' AND coalesce(tool, '') != 'ToolSearch'",
            [],
        )?;
        d.execute("INSERT INTO events_fts(events_fts) VALUES('optimize')", [])?;
        d.execute_batch(
            "CREATE INDEX sessions_updated ON sessions (updated);
             CREATE INDEX sessions_parent ON sessions (parent);
             CREATE INDEX events_ts ON events (ts);
             CREATE INDEX events_kind ON events (kind);
             PRAGMA journal_mode = wal;
             PRAGMA synchronous = normal;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )?;

        let qc: String = d.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if qc != "ok" {
            return Err(format!("cleaned database failed quick_check: {qc}").into());
        }
        d.execute("INSERT INTO events_fts(events_fts) VALUES('integrity-check')", [])?;
        drop(d);
        drop(src);

        // 4. Swap cleaned DB into place (unlink old -wal/-shm first so fresh WAL never collides).
        for ext in ["-wal", "-shm"] {
            let p = sidecar(&clean_path, ext);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
            let old = sidecar(live_path, ext);
            if old.exists() {
                let _ = fs::remove_file(&old);
            }
        }
        if let Err(e) = fs::rename(&clean_path, live_path) {
            return Err(format!(
                "cleaned database is ready at {}, but could not replace {} ({e}); close running agent processes and move it manually",
                clean_path.display(),
                live_path.display()
            )
            .into());
        }
        report.final_bytes = db_total_bytes(live_path);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::init_schema;

    #[test]
    fn clean_db_dedups_forks_purges_trash_fixes_titles_and_rebuilds_fts() {
        let dir = std::env::temp_dir().join(format!("rawlog-clean-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("rawlog.db");

        {
            let conn = Connection::open(&db).unwrap();
            init_schema(&conn).unwrap();
            // Cache + 1 stale source + 1 live source
            conn.execute("INSERT INTO cache (key, value, refs) VALUES ('k1', 'v1', 'root#0')", []).unwrap();
            conn.execute("INSERT INTO sources (key, sig, cursor) VALUES ('claude:/nonexistent-rawlog-test.jsonl', 1, 10)", []).unwrap();
            conn.execute("INSERT INTO sources (key, sig, cursor) VALUES ('opencode:ses1', 2, 20)", []).unwrap();

            // 1. Claude root session (including 2 identical same-session events to verify NO self-dedup!)
            conn.execute("INSERT INTO sessions (id, agent, project, title, started, updated, events, title_rank) VALUES ('root','claude','/home/u/app','Real Work','2026-12-25 10:00:00','2026-12-25 10:05:00',3,2)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('root',0,'2026-12-25 10:00:00','user',NULL,'build feature')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('root',1,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('root',2,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();

            // 2. Promoted compaction fork (copies root's 3 events + adds 1 genuinely new event)
            conn.execute("INSERT INTO sessions (id, agent, project, title, started, updated, events, title_rank) VALUES ('fork1','claude','/home/u/app','T3 Code (background compaction)','2026-12-25 10:00:00','2026-12-25 10:10:00',4,2)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork1',0,'2026-12-25 10:00:00','user',NULL,'build feature')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork1',1,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork1',2,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork1',3,'2026-12-25 10:10:00','assistant',NULL,'shipped feature')", []).unwrap();

            // 3. Dead compaction stub (copies root + only 1 system compaction summary)
            conn.execute("INSERT INTO sessions (id, agent, project, title, started, updated, events, title_rank) VALUES ('fork_dead','claude','/home/u/app','T3 Code (background compaction)','2026-12-25 10:00:00','2026-12-25 10:06:00',4,2)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork_dead',0,'2026-12-25 10:00:00','user',NULL,'build feature')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork_dead',1,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork_dead',2,'2026-12-25 10:01:00','tool_call','Bash','cargo test')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('fork_dead',3,'2026-12-25 10:06:00','system',NULL,'compact summary')", []).unwrap();

            // 4. Trash sessions: zero-event ghost, /tmp probe, utility title-gen, system-only stub
            conn.execute("INSERT INTO sessions (id, agent, project, events) VALUES ('ghost','antigravity','/home/u/app',0)", []).unwrap();
            conn.execute("INSERT INTO sessions (id, agent, project, title, events) VALUES ('tmp1','claude','/tmp','Reply with: ok',1)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, text) VALUES ('tmp1',0,'2026-12-25 11:00:00','user','Reply with: ok')", []).unwrap();
            conn.execute("INSERT INTO sessions (id, agent, project, title, events) VALUES ('util1','opencode','/home/u/app','T3 Code generateThreadTitle',1)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, text) VALUES ('util1',0,'2026-12-25 11:01:00','user','title')", []).unwrap();
            conn.execute("INSERT INTO sessions (id, agent, events) VALUES ('sys1','claude',1)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, text) VALUES ('sys1',0,'2026-12-25 11:02:00','system','plugin warning')", []).unwrap();

            // 5. Antigravity session with boilerplate title + <t3_code_instructions> + misclassified read_file + ToolSearch + rawlog error
            conn.execute("INSERT INTO sessions (id, agent, project, title, events, title_rank) VALUES ('agy1','antigravity','/home/u/app','Configure T3 Code interaction mode',4,1)", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('agy1',0,'2026-12-26 10:00:00','user',NULL,'<t3_code_instructions>junk</t3_code_instructions><user_request>fix search</user_request>')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('agy1',1,'2026-12-26 10:00:01','recall','read_file','pub const MARK = \"[[rawlog]]\"')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('agy1',2,'2026-12-26 10:00:02','tool_call','ToolSearch','select:mcp__foo')", []).unwrap();
            conn.execute("INSERT INTO events (session_id, seq, ts, kind, tool, text) VALUES ('agy1',3,'2026-12-26 10:00:03','tool_result','mcp__rawlog__sessions_read','[error] session is required')", []).unwrap();

            // Pollute FTS like an old raw rebuild
            conn.execute("INSERT INTO events_fts(events_fts) VALUES('rebuild')", []).unwrap();
        }

        // Dry-run first: leaves DB unchanged
        let dry = clean_db(&db, &Config::default(), CleanOpts { dry_run: true, backup: true, prune_utility: true }).unwrap();
        assert_eq!(dry.kept_sessions, 3); // root, fork1, agy1
        assert_eq!(dry.dropped_zero, 1);
        assert_eq!(dry.dropped_utility, 2);
        assert_eq!(dry.dropped_compaction_stub, 1);
        assert_eq!(dry.dropped_system_only, 1);
        assert_eq!(dry.stale_sources_pruned, 1);
        assert!(dry.backup_path.is_none());

        // Real clean with backup
        let rep = clean_db(&db, &Config::default(), CleanOpts { dry_run: false, backup: true, prune_utility: true }).unwrap();
        assert!(rep.backup_path.as_ref().is_some_and(|p| p.exists()));
        assert_eq!(rep.kept_sessions, 3);
        assert_eq!(rep.kept_events, 8); // root(3) + fork1(1) + agy1(4)
        assert_eq!(rep.recall_false_pos_fixed, 1);
        assert_eq!(rep.recall_err_fixed, 1);

        let conn = Connection::open(&db).unwrap();
        // Verify root kept both identical same-session events (no self-dedup)
        let root_ev: i64 = conn.query_row("SELECT events FROM sessions WHERE id='root'", [], |r| r.get(0)).unwrap();
        assert_eq!(root_ev, 3);
        // Verify fork1 kept post-fork event, got parent='root' (not self!), inherited 'Real Work'
        let (f1_ev, f1_parent, f1_title): (i64, Option<String>, Option<String>) =
            conn.query_row("SELECT events, parent, title FROM sessions WHERE id='fork1'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(f1_ev, 1);
        assert_eq!(f1_parent.as_deref(), Some("root"));
        assert_eq!(f1_title.as_deref(), Some("Real Work"));
        // Verify agy1 title fixed and <t3_code_instructions> stripped
        let agy_title: String = conn.query_row("SELECT title FROM sessions WHERE id='agy1'", [], |r| r.get(0)).unwrap();
        assert_eq!(agy_title, "fix search");
        // Verify 0 recall & 0 ToolSearch in FTS, cache preserved, stale source pruned
        let rec_fts: i64 = conn.query_row("SELECT count(*) FROM events_fts JOIN events e ON e.id=events_fts.rowid WHERE events_fts MATCH 'session' AND e.kind='recall'", [], |r| r.get(0)).unwrap();
        assert_eq!(rec_fts, 0);
        let ts_fts: i64 = conn.query_row("SELECT count(*) FROM events_fts WHERE events_fts MATCH 'tool:ToolSearch'", [], |r| r.get(0)).unwrap();
        assert_eq!(ts_fts, 0);
        let cache_cnt: i64 = conn.query_row("SELECT count(*) FROM cache", [], |r| r.get(0)).unwrap();
        assert_eq!(cache_cnt, 1);
        let src_cnt: i64 = conn.query_row("SELECT count(*) FROM sources", [], |r| r.get(0)).unwrap();
        assert_eq!(src_cnt, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
