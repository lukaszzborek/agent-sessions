use crate::config::{Source, USER_SOURCE};
use crate::db;
use crate::model::*;
use crate::parsers;
use anyhow::Context;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use turso::Connection;
use walkdir::WalkDir;

/// Bump when SessionSummary gains fields so stale DB rows get reparsed from stored raw.
const VERSION: u32 = 16;

// cwd -> `project_of`, kept across builds because it reads `.git` files and the watcher rebuilds
// often. A repo created after its first session shows under the cwd's last segment until restart.
static PROJECTS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

// Summed across builds so the watcher's per-change rebuilds are reported periodically, not one line each.
static FILES_READ: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Session files read from disk and parsed by `build` since the previous call, one entry per read.
pub fn take_files_read() -> Vec<PathBuf> {
    std::mem::take(&mut *FILES_READ.lock().unwrap_or_else(PoisonError::into_inner))
}

// A poisoned lock only means another thread panicked mid-access; the data is still usable.
fn lock(conn: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Data dir was renamed `ai-sessions` -> `agent-sessions`; carry the old sessions.db (archived
/// sessions + tags have no other copy) over on first run after the upgrade.
fn migrate_data_dir(data_root: &Path, new_dir: &Path) {
    let old_dir = data_root.join("ai-sessions");
    if new_dir.exists() || !old_dir.exists() {
        return;
    }
    match std::fs::rename(&old_dir, new_dir) {
        Ok(()) => eprintln!(
            "migrated data dir {} -> {}",
            old_dir.display(),
            new_dir.display()
        ),
        Err(e) => eprintln!(
            "cannot migrate data dir {} -> {}: {} (move it manually or sessions.db will be recreated empty)",
            old_dir.display(),
            new_dir.display(),
            e
        ),
    }
}

#[derive(Debug)]
pub struct Roots {
    /// Built-in `user` source (own home) followed by the enabled `sources` from config.
    pub sources: Vec<Source>,
    /// `ssh` sources as configured (remote `path`) with their local mirror dir, which is their
    /// `path` in `sources`.
    pub remotes: Vec<(Source, PathBuf)>,
    pub db_file: PathBuf,
}

impl Roots {
    /// # Errors
    /// Fails when the OS reports no home directory.
    pub fn default_roots() -> anyhow::Result<Roots> {
        let home = dirs::home_dir().context("no home directory")?;
        let data_root = dirs::data_dir().unwrap_or_else(|| home.join(".local/share"));
        let data = data_root.join("agent-sessions");
        migrate_data_dir(&data_root, &data);
        let mut sources = vec![Source::home(USER_SOURCE, home)];
        let mut remotes = Vec::new();
        for s in &crate::config::get().sources {
            let mut s = s.clone();
            if s.ssh.is_some() {
                let mirror = data.join("remote").join(&s.name);
                remotes.push((s.clone(), mirror.clone()));
                s.path = mirror;
            }
            sources.push(s);
        }
        Ok(Roots {
            sources,
            remotes,
            db_file: data.join("sessions.db"),
        })
    }
    /// Parent dirs of `agent`'s session dirs, each once: where codex keeps `session_index.jsonl`
    /// and agy `conversation_summaries.db`.
    pub fn homes(&self, agent: Agent) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        self.all()
            .into_iter()
            .filter(|(a, _)| *a == agent)
            .filter_map(|(_, p)| p.parent().map(Path::to_path_buf))
            .filter(|p| seen.insert(p.clone()))
            .collect()
    }
    /// (agent, session dir); globs resolved fresh each call so new dirs are picked up by the
    /// watcher
    fn all(&self) -> Vec<(Agent, PathBuf)> {
        let mut out = Vec::new();
        for s in &self.sources {
            for (agent, pat) in [
                (Agent::Claude, &s.claude),
                (Agent::Codex, &s.codex),
                (Agent::Pi, &s.pi),
                (Agent::Agy, &s.agy),
            ] {
                let Some(pat) = pat else { continue };
                // Only `pat` is a glob; the base path may legitimately contain `[`, `*`, `?`.
                let full = format!(
                    "{}/{}",
                    glob::Pattern::escape(&s.path.to_string_lossy()),
                    pat
                );
                match glob::glob(&full) {
                    Ok(dirs) => {
                        out.extend(dirs.flatten().filter(|d| d.is_dir()).map(|d| (agent, d)))
                    }
                    Err(e) => eprintln!("source {}: bad pattern {}: {}", s.name, full, e),
                }
            }
        }
        out
    }
    /// Source owning `path` by location (deepest match); lets files gone from disk follow config
    /// changes.
    /// Matched on the literal part of each pattern, not on `path` alone: the built-in source's
    /// `path` is the whole home dir and would otherwise claim the archived sessions of every
    /// removed source below it.
    fn source_of(&self, path: &Path) -> Option<&Source> {
        let depth = |s: &Source| {
            [&s.claude, &s.codex, &s.pi, &s.agy]
                .into_iter()
                .flatten()
                .map(|pat| s.path.join(literal_prefix(pat)))
                .filter(|base| path.starts_with(base))
                .map(|base| base.as_os_str().len())
                .max()
        };
        self.sources
            .iter()
            .filter_map(|s| depth(s).map(|d| (d, s)))
            .max_by_key(|(d, _)| *d)
            .map(|(_, s)| s)
    }
    /// The source's `meta` file in the nearest ancestor dir of a session file.
    fn meta_of(&self, path: &Path) -> Option<PathBuf> {
        let s = self.source_of(path)?;
        let meta = s.meta.as_ref()?;
        path.ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(&s.path))
            .map(|p| p.join(meta))
            .find(|m| m.is_file())
    }
    /// Dir of the run a session file belongs to (the one holding its meta file), if any.
    pub fn run_dir_of(&self, path: &Path) -> Option<PathBuf> {
        self.meta_of(path)?.parent().map(Path::to_path_buf)
    }
}

/// Repo name for a session cwd: a linked worktree (`app-slot1`, `app/.claude/worktrees/agent-x`)
/// or a subdir (`app/src/web`) maps to its main checkout (`app`). Falls back to the last path segment when no repo is found on this machine (deleted
/// worktree outside the repo, remote/Windows source).
fn project_of(cwd: &str) -> String {
    let norm = cwd.replace('\\', "/");
    let path = Path::new(&norm);
    // Only walk local absolute paths (skip empty, relative, Windows drive paths on Linux, and
    // UNC `//...` paths so we never hit `.git` in the server's own working directory).
    let root = if path.is_absolute() && !norm.starts_with("//") {
        // Walks up from paths that no longer exist too, so a deleted `.claude/worktrees/agent-x`
        // still lands on the repo that held it.
        path.ancestors().find_map(|dir| {
            let git = dir.join(".git");
            if git.is_dir() {
                return Some(dir.to_path_buf());
            }
            let link = std::fs::read_to_string(&git).ok()?;
            let gitdir = link.strip_prefix("gitdir:")?.trim().replace('\\', "/");
            let resolved = resolve_clean(dir, Path::new(&gitdir));
            // Submodules also use a `.git` file; only `<main>/.git/worktrees/<name>` is a worktree.
            // Matched by component, as the joined path has `\` separators on Windows.
            let parts: Vec<_> = resolved.iter().collect();
            let main = parts
                .windows(2)
                .rposition(|w| w[0] == ".git" && w[1] == "worktrees")
                .map(|i| parts[..i].iter().collect::<PathBuf>());
            Some(main.unwrap_or_else(|| dir.to_path_buf()))
        })
    } else {
        None
    };
    if let Some(n) = root.as_deref().and_then(Path::file_name) {
        return n.to_string_lossy().into_owned();
    }
    norm.split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(cwd)
        .to_string()
}

/// Joins `target` onto `base` (when relative) and resolves `.` / `..` lexically without requiring
/// the target path to exist on disk.
fn resolve_clean(base: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = if target.is_absolute() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };
    for c in target.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Leading components of a glob pattern that contain no glob syntax.
pub fn literal_prefix(pat: &str) -> PathBuf {
    Path::new(pat)
        .components()
        .take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
        .collect()
}

/// Tags from the `tags` string array of a meta file, led by the source name so everything it
/// describes shares one tag.
/// None when the file is unreadable or not JSON (still being written), so tags already stored are
/// kept.
fn meta_tags(meta: &Path, source: &str) -> Option<Vec<String>> {
    let m: serde_json::Value = serde_json::from_slice(&std::fs::read(meta).ok()?).ok()?;
    let mut tags = vec![source.to_string()];
    for t in m["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str())
        .map(str::trim)
    {
        if !t.is_empty() && !tags.iter().any(|x| x == t) {
            tags.push(t.to_string());
        }
    }
    Some(tags)
}

#[derive(Debug)]
pub struct Index {
    pub sessions: Vec<SessionSummary>,
    /// (agent, id) -> position
    pub by_key: HashMap<(Agent, String), usize>,
}

fn session_files(agent: Agent, root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return vec![];
    }
    let ext = match agent {
        Agent::Agy => "db",
        _ => "jsonl",
    };
    WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.path().extension().is_some_and(|x| x == ext))
        .map(|e| e.into_path())
        .collect()
}

/// `(mtime, size)` of a session file, compared only for equality to spot changes. For an agy `.db`
/// the second value is not a size but a fingerprint of the db and its `-wal`, and the mtime is
/// the later of the two.
pub fn stat(p: &Path) -> (u64, u64) {
    let one = |p: &Path| {
        let m = std::fs::metadata(p).ok();
        let dur = m
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let secs = dur.map(|d| d.as_secs()).unwrap_or(0);
        let nanos = dur.map(|d| d.subsec_nanos()).unwrap_or(0);
        (secs, nanos, m.map(|m| m.len()).unwrap_or(0))
    };
    let (mtime, nanos, size) = one(p);
    if p.extension().is_none_or(|x| x != "db") {
        return (mtime, size);
    }
    // A SQLite db in WAL mode takes new writes in `<db>-wal`; after a non-truncating checkpoint
    // SQLite reuses WAL frames without changing file size, so include sub-second mtimes in a
    // deterministic 63-bit fingerprint (fits in SQLite signed INTEGER).
    let mut wal = p.as_os_str().to_owned();
    wal.push("-wal");
    let (wal_mtime, wal_nanos, wal_size) = one(Path::new(&wal));
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for v in [
        mtime,
        size,
        u64::from(nanos),
        wal_size,
        wal_mtime,
        u64::from(wal_nanos),
    ] {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    (mtime.max(wal_mtime), h & 0x7fff_ffff_ffff_ffff)
}

/// Session content as its parser takes it: the file itself, or for agy a snapshot of its db.
fn read_file(agent: Agent, path: &Path) -> anyhow::Result<Vec<u8>> {
    match agent {
        Agent::Agy => parsers::agy::extract(path),
        _ => Ok(std::fs::read(path)?),
    }
}

/// path -> [`stat`] of every session file on disk; cheap change detection for the watcher
pub fn snapshot(roots: &Roots) -> HashMap<PathBuf, (u64, u64)> {
    let files: Vec<PathBuf> = roots
        .all()
        .into_iter()
        .flat_map(|(agent, r)| session_files(agent, &r))
        .collect();
    // The meta file lands after the session files are copied out, so its arrival must trigger a
    // re-tag.
    let metas: Vec<PathBuf> = files.iter().filter_map(|p| roots.meta_of(p)).collect();
    // agy generates titles and parent links asynchronously in `conversation_summaries.db`.
    let agy_dbs: Vec<PathBuf> = roots
        .homes(Agent::Agy)
        .into_iter()
        .map(|h| h.join("conversation_summaries.db"))
        .filter(|p| p.exists())
        .collect();
    files
        .into_iter()
        .chain(metas)
        .chain(agy_dbs)
        .map(|p| {
            let m = stat(&p);
            (p, m)
        })
        .collect()
}

/// `skip`: Claude request ids whose usage another file counts (`SessionSummary::dup_request_ids`).
pub fn parse_bytes(
    agent: Agent,
    path: &Path,
    data: &[u8],
    titles: &HashMap<String, String>,
    skip: &HashSet<String>,
) -> anyhow::Result<Parsed> {
    match agent {
        Agent::Claude => parsers::claude::parse(path, data, skip),
        Agent::Codex => parsers::codex::parse(path, data, titles),
        Agent::Pi => parsers::pi::parse(path, data),
        Agent::Agy => parsers::agy::parse(path, data),
    }
}

/// Session file content: the file on disk, else the copy stored in the db.
pub fn read_source(agent: Agent, path: &Path, conn: &Mutex<Connection>) -> Option<Vec<u8>> {
    read_file(agent, path)
        .ok()
        .or_else(|| db::raw(&lock(conn), path))
}

/// Forked/continued Claude sessions copy earlier lines (same requestId + usage) into a new file, so
/// each request is counted only in the file that started first; the others list it as a duplicate.
fn mark_duplicate_requests(sessions: &mut [SessionSummary]) {
    let mut order: Vec<usize> = (0..sessions.len()).collect();
    // Total order, so ties (copied files, forks replaying old timestamps) pick the same owner on
    // every build.
    order.sort_by(|&a, &b| {
        let (x, y) = (&sessions[a], &sessions[b]);
        (&x.started, &x.ended, &x.path).cmp(&(&y.started, &y.ended, &y.path))
    });
    let mut seen: HashSet<String> = HashSet::new();
    for i in order {
        let ids = std::mem::take(&mut sessions[i].request_ids);
        let (dups, fresh): (Vec<String>, Vec<String>) =
            ids.into_iter().partition(|id| seen.contains(id));
        seen.extend(fresh);
        sessions[i].dup_request_ids = dups;
    }
}

/// Result of reparsing a session with its duplicated requests skipped.
#[derive(Debug, Clone)]
struct Deduped {
    /// (mtime, size) of the file when parsed
    stat: (u64, u64),
    dup_request_ids: Vec<String>,
    usage: Usage,
    cost: Option<f64>,
    buckets: Vec<Bucket>,
    max_context: u64,
}

/// Per session path; only touched by `build`, which is serialized.
static DEDUPED: Mutex<BTreeMap<PathBuf, Deduped>> = Mutex::new(BTreeMap::new());

/// Seconds since its last write during which a Claude session file is live: parsed incrementally
/// and kept in memory, not written to the db. A build that finds it idle stores it whole.
const LIVE_FOR: u64 = 10 * 60;
/// Bytes kept from before the parsed offset, to tell an appended file from a rewritten one.
const TAIL: usize = 256;

static LIVE: Mutex<BTreeMap<PathBuf, Arc<Mutex<Live>>>> = Mutex::new(BTreeMap::new());

/// Live Claude session file, parsed up to `offset`.
#[derive(Debug)]
struct Live {
    parser: parsers::claude::Claude,
    offset: u64,
    tail: Vec<u8>,
    /// Unskipped summary, reused until more lines arrive.
    summary: Option<SessionSummary>,
}

impl Live {
    fn new(path: &Path) -> Self {
        Live {
            parser: parsers::claude::Claude::new(path),
            offset: 0,
            tail: Vec::new(),
            summary: None,
        }
    }

    /// Feeds the lines appended since the last call; starts over when the file was rewritten.
    fn catch_up(&mut self, path: &Path) -> std::io::Result<()> {
        let mut f = File::open(path)?;
        let mut buf = Vec::new();
        if f.metadata()?.len() >= self.offset {
            f.seek(SeekFrom::Start(self.offset - self.tail.len() as u64))?;
            f.read_to_end(&mut buf)?;
        }
        if !buf.starts_with(&self.tail) {
            *self = Live::new(path);
            f.seek(SeekFrom::Start(0))?;
            buf.clear();
            f.read_to_end(&mut buf)?;
        }
        let start = self.tail.len();
        let used = self.parser.feed(&buf[start..]);
        if used > 0 {
            let end = start + used;
            self.offset += used as u64;
            self.tail = buf[end.saturating_sub(TAIL)..end].to_vec();
            self.summary = None;
            FILES_READ
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(path.to_path_buf());
        }
        Ok(())
    }
}

fn is_live(mtime: u64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_sub(mtime) < LIVE_FOR
}

/// Runs `f` on the live parse of a Claude session file, caught up with the file. None when the
/// file is not live or cannot be read.
fn with_live<T>(path: &Path, f: impl FnOnce(&mut Live) -> T) -> Option<T> {
    if !is_live(stat(path).0) {
        return None;
    }
    let entry = LIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(Live::new(path))))
        .clone();
    let mut live = entry.lock().unwrap_or_else(PoisonError::into_inner);
    live.catch_up(path).ok()?;
    Some(f(&mut live))
}

fn live_summary(path: &Path) -> Option<SessionSummary> {
    with_live(path, |l| {
        l.summary
            .get_or_insert_with(|| l.parser.finish(&HashSet::new()).summary)
            .clone()
    })
}

/// Parse of a Claude session file written to in the last few minutes, reading only what was
/// appended since the previous call. None when the file is not live.
pub fn parse_live(path: &Path, skip: &HashSet<String>) -> Option<Parsed> {
    with_live(path, |l| l.parser.finish(skip))
}

#[derive(Debug)]
enum Outcome {
    /// unchanged, reuse DB row
    Keep(SessionSummary),
    /// new/changed on disk: row + zstd blob of the raw file
    Store(db::Row, Vec<u8>),
    /// live Claude file, parsed incrementally; its db row is left stale until it goes idle
    Live(SessionSummary),
    /// on-disk file gone, stale version: reparsed from stored raw
    Resummarize(db::Row),
}

/// `rows` mirrors the db's `sessions` table (load it once with `db::load_all`); it is updated in
/// place so later builds skip re-reading every summary.
/// Locks `conn` only for the final write loop; walk, parse, compression and meta-file reads run
/// without holding it, so handlers needing the db are not blocked by a full reparse.
pub fn build(
    roots: &Roots,
    conn: &Mutex<Connection>,
    rows: &mut HashMap<PathBuf, db::Row>,
) -> Index {
    // Price change must recompute stored costs, same as a parser change.
    let version = VERSION ^ crate::pricing::fingerprint();
    let prev = &*rows;
    let titles = parsers::codex::load_titles(&roots.homes(Agent::Codex));
    let agy_summaries = parsers::agy::load_summaries(&roots.homes(Agent::Agy));
    // agy writes titles and parent links to `conversation_summaries.db` after the conversation db
    // itself stops changing, so they are applied here to every agy row, not only reparsed ones.
    let apply_agy = |s: &mut SessionSummary| {
        s.agent == Agent::Agy && agy_summaries.get(&s.id).is_some_and(|m| m.apply(s))
    };
    // Dropping an idle file from the live set makes this build read and store it whole.
    LIVE.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|p, _| is_live(stat(p).0));

    // Patterns can match nested dirs and sources can overlap, so one file may be reached several
    // times; keyed by path so it is indexed once.
    let mut found: HashMap<PathBuf, Agent> = HashMap::new();
    for (agent, root) in roots.all() {
        for p in session_files(agent, &root) {
            found.insert(p, agent);
        }
    }
    let mut work: Vec<(Agent, PathBuf, bool)> = found
        .into_iter()
        .map(|(p, agent)| (agent, p, true))
        .collect();
    for (p, r) in prev {
        // A row whose path no longer matches any configured source (source removed/disabled,
        // glob changed) is dropped rather than surfaced as archived, matching the file-still-on-
        // disk-but-unreached case above (also silently skipped).
        if !p.exists() && roots.source_of(p).is_some() {
            work.push((r.agent, p.clone(), false));
        }
    }

    let results: Vec<(PathBuf, Outcome)> = work
        .into_par_iter()
        .filter_map(|(agent, path, present)| {
            let row = prev.get(&path);
            if !present {
                let mut s = row?.summary.clone();
                s.archived = true;
                if row?.version == version {
                    return Some((path, Outcome::Keep(s)));
                }
                // Stale summary: reparse from the stored copy.
                let fresh = db::raw(&lock(conn), &path)
                    .and_then(|raw| parse_bytes(agent, &path, &raw, &titles, &HashSet::new()).ok())
                    .map(|p| p.summary);
                // Unparseable: keep the stale summary (and its old version) for the next build.
                let Some(mut summary) = fresh else {
                    return Some((path, Outcome::Keep(s)));
                };
                summary.tags = std::mem::take(&mut s.tags);
                summary.source = std::mem::take(&mut s.source);
                // Metadata kept outside the session file is not in the stored blob, and its source may
                // be gone: agy's `conversation_summaries.db` drops conversations (fields it still
                // has are applied again below), and a Claude subagent's `.meta.json` is deleted
                // together with its session.
                let metadata_gone = match agent {
                    Agent::Agy => true,
                    Agent::Claude => summary.agent_type.is_none() && s.agent_type.is_some(),
                    Agent::Codex | Agent::Pi => false,
                };
                if metadata_gone {
                    summary.title = std::mem::take(&mut s.title);
                    summary.parent_id = s.parent_id.take();
                    summary.agent_type = s.agent_type.take();
                    summary.spawn_tool_call_id = s.spawn_tool_call_id.take();
                }
                summary.archived = true;
                return Some((
                    path,
                    Outcome::Resummarize(db::Row {
                        agent,
                        mtime: row?.mtime,
                        size: row?.size,
                        version,
                        summary,
                    }),
                ));
            }
            let (mtime, size) = stat(&path);
            if let Some(r) = row {
                if r.mtime == mtime && r.size == size && r.version == version {
                    let mut s = r.summary.clone();
                    // File is back on disk: a stored `archived=true` (e.g. mount came back) is stale.
                    s.archived = false;
                    return Some((path, Outcome::Keep(s)));
                }
            }
            if agent == Agent::Claude {
                if let Some(s) = live_summary(&path) {
                    return Some((path, Outcome::Live(s)));
                }
            }
            let data = match read_file(agent, &path) {
                Ok(d) => d,
                Err(e) => {
                    // Present but unreadable (locked, permissions): the stored copy beats losing
                    // the session.
                    eprintln!("cannot read {}: {}", path.display(), e);
                    let mut s = row?.summary.clone();
                    s.archived = false;
                    return Some((path, Outcome::Keep(s)));
                }
            };
            match parse_bytes(agent, &path, &data, &titles, &HashSet::new()) {
                Ok(p) => Some((
                    path,
                    Outcome::Store(
                        db::Row {
                            agent,
                            mtime,
                            size,
                            version,
                            summary: p.summary,
                        },
                        db::compress(&data),
                    ),
                )),
                Err(e) => {
                    eprintln!("parse error {}: {}", path.display(), e);
                    None
                }
            }
        })
        .collect();

    let mut sessions: Vec<SessionSummary> = Vec::with_capacity(results.len());
    // Meta tags are persisted in the summary so archived sessions keep them after the source dir is
    // cleaned. Read before taking the lock: it is file I/O.
    let mut tag_cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    let results: Vec<_> = results
        .into_iter()
        .map(|(path, o)| {
            let source = roots.source_of(&path).map(|s| s.name.as_str());
            let auto = roots.meta_of(&path).and_then(|m| {
                tag_cache
                    .entry(m.clone())
                    .or_insert_with(|| meta_tags(&m, source.unwrap_or(USER_SOURCE)))
                    .clone()
            });
            (path, o, source, auto)
        })
        .collect();
    let guard = lock(conn);
    let tx: &Connection = &guard;
    db::begin(tx);
    for (path, o, source, auto) in results {
        match o {
            Outcome::Keep(mut s) => {
                // The stored copy of a non-UTF-8 path is lossy.
                s.path = path.clone();
                let mut dirty = rows
                    .get(&path)
                    .is_some_and(|r| r.summary.archived != s.archived);
                if let Some(t) = auto.filter(|t| *t != s.tags) {
                    s.tags = t;
                    dirty = true;
                }
                // Path moved under another source in config (renamed, or a new overlapping entry).
                if let Some(src) = source.filter(|src| *src != s.source) {
                    s.source = src.to_string();
                    dirty = true;
                }
                dirty |= apply_agy(&mut s);
                if dirty {
                    // Keeps the row's own version: an unreadable file falls back to a stale row.
                    if let Some(r) = rows.get_mut(&path) {
                        db::update_summary(tx, &path, r.version, &s);
                        r.summary = s.clone();
                    }
                }
                sessions.push(s);
            }
            Outcome::Store(mut row, blob) => {
                // meta_tags() returns None when the meta file is unreadable (still being
                // written); keep whatever tags were stored for this path rather than wiping them.
                row.summary.tags = auto
                    .or_else(|| rows.get(&path).map(|r| r.summary.tags.clone()))
                    .unwrap_or_default();
                row.summary.source = source.unwrap_or(USER_SOURCE).to_string();
                apply_agy(&mut row.summary);
                let saved = db::upsert(tx, &path, &row, &blob);
                FILES_READ
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(path.clone());
                sessions.push(row.summary.clone());
                // Left out of the mirror on failure, so the next build parses and stores it again.
                if saved {
                    rows.insert(path, row);
                }
            }
            Outcome::Live(mut s) => {
                s.tags = auto
                    .or_else(|| rows.get(&path).map(|r| r.summary.tags.clone()))
                    .unwrap_or_default();
                s.source = source.unwrap_or(USER_SOURCE).to_string();
                sessions.push(s);
            }
            Outcome::Resummarize(mut row) => {
                if let Some(t) = auto {
                    row.summary.tags = t;
                }
                if let Some(src) = source {
                    row.summary.source = src.to_string();
                }
                apply_agy(&mut row.summary);
                db::update_summary(tx, &path, version, &row.summary);
                sessions.push(row.summary.clone());
                rows.insert(path, row);
            }
        }
    }
    db::commit(tx);
    let manual = db::load_tags(tx);
    drop(guard);
    let mut projects = PROJECTS.lock().unwrap_or_else(PoisonError::into_inner);
    for s in sessions.iter_mut() {
        s.project = projects
            .entry(s.cwd.clone())
            .or_insert_with(|| project_of(&s.cwd))
            .clone();
        if let Some(t) = manual.get(&(s.agent, s.id.clone())) {
            for x in t {
                if !s.tags.contains(x) {
                    s.tags.push(x.clone());
                }
            }
        }
    }
    drop(projects);

    // Drop empty sessions (no user and no assistant messages).
    sessions.retain(|s| s.user_msgs + s.assistant_msgs > 0 || s.parent_id.is_some());
    // Same (agent, id) can exist under two paths (Claude moves the file into a worktree project
    // dir; old path stays in DB as archived) - keep one: live over archived, then most recent.
    sessions.sort_by(|a, b| a.archived.cmp(&b.archived).then(b.ended.cmp(&a.ended)));
    let mut seen: HashSet<(Agent, String)> = HashSet::new();
    sessions.retain(|s| seen.insert((s.agent, s.id.clone())));
    // After the (agent, id) dedupe above, so a dropped path's copy can't take a request from the
    // file that stays.
    mark_duplicate_requests(&mut sessions);
    // Reparsing without the duplicated requests is the expensive part, so it is reused until the
    // file or its duplicate set changes.
    let prior = std::mem::take(&mut *DEDUPED.lock().unwrap_or_else(PoisonError::into_inner));
    let deduped: Vec<(PathBuf, Deduped)> = sessions
        .par_iter_mut()
        .filter(|s| !s.dup_request_ids.is_empty())
        .filter_map(|s| {
            let stat = stat(&s.path);
            let d = match prior
                .get(&s.path)
                .filter(|d| d.stat == stat && d.dup_request_ids == s.dup_request_ids)
            {
                Some(d) => d.clone(),
                None => {
                    let skip: HashSet<String> = s.dup_request_ids.iter().cloned().collect();
                    let live = match s.agent {
                        Agent::Claude => parse_live(&s.path, &skip),
                        _ => None,
                    };
                    let p = match live {
                        Some(p) => p,
                        None => read_source(s.agent, &s.path, conn).and_then(|data| {
                            parse_bytes(s.agent, &s.path, &data, &titles, &skip).ok()
                        })?,
                    }
                    .summary;
                    Deduped {
                        stat,
                        dup_request_ids: s.dup_request_ids.clone(),
                        usage: p.usage,
                        cost: p.cost,
                        buckets: p.buckets,
                        max_context: p.max_context,
                    }
                }
            };
            (s.usage, s.cost, s.buckets, s.max_context) =
                (d.usage.clone(), d.cost, d.buckets.clone(), d.max_context);
            Some((s.path.clone(), d))
        })
        .collect();
    *DEDUPED.lock().unwrap_or_else(PoisonError::into_inner) = deduped.into_iter().collect();
    // Link children in chronological order (oldest started first), so fallback subagent matching
    // aligns with spawn order in the parent session.
    let mut by_key: HashMap<(Agent, String), usize> = HashMap::new();
    for (i, s) in sessions.iter().enumerate() {
        by_key.insert((s.agent, s.id.clone()), i);
    }
    let mut links: Vec<(usize, Option<String>, String)> = sessions
        .iter()
        .filter_map(|s| {
            s.parent_id.as_ref().and_then(|p| {
                by_key
                    .get(&(s.agent, p.clone()))
                    .map(|&pi| (pi, s.started.clone(), s.id.clone()))
            })
        })
        .collect();
    // Undated children last, so they cannot take the first spawn event of a dated sibling.
    links.sort_by(|a, b| (a.1.is_none(), &a.1, &a.2).cmp(&(b.1.is_none(), &b.1, &b.2)));
    for (pi, _, cid) in links {
        if !sessions[pi].children.contains(&cid) {
            sessions[pi].children.push(cid);
        }
    }
    sessions.sort_by(|a, b| b.started.cmp(&a.started));
    let by_key = sessions
        .iter()
        .enumerate()
        .map(|(i, s)| ((s.agent, s.id.clone()), i))
        .collect();
    Index { sessions, by_key }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_and_subdirs_map_to_main_repo() {
        let base = std::env::temp_dir().join(format!("agent-sessions-proj-{}", std::process::id()));
        let main = base.join("Repo");
        let slot = base.join("Repo-slot1");
        let rel_wt = main.join(".claude/worktrees/agent-rel");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::create_dir_all(main.join("src/web")).unwrap();
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::create_dir_all(&rel_wt).unwrap();
        let link = format!("gitdir: {}/.git/worktrees/Repo-slot1\n", main.display());
        std::fs::write(slot.join(".git"), link).unwrap();
        std::fs::write(
            rel_wt.join(".git"),
            "gitdir: ../../../.git/worktrees/agent-rel\n",
        )
        .unwrap();
        let p = |rel: &str| project_of(&base.join(rel).to_string_lossy());

        assert_eq!(p("Repo"), "Repo");
        assert_eq!(p("Repo/src/web"), "Repo");
        assert_eq!(p("Repo-slot1"), "Repo");
        assert_eq!(p("Repo-slot1/src/android"), "Repo");
        // Linked worktree using a relative gitdir (Git 2.48+ worktree.useRelativePaths).
        assert_eq!(p("Repo/.claude/worktrees/agent-rel"), "Repo");
        // Agent worktree already removed from disk.
        assert_eq!(p("Repo/.claude/worktrees/agent-a1"), "Repo");
        assert_eq!(project_of("/nowhere/elsewhere"), "elsewhere");
        // Windows paths (WSL / Windows-side CLIs) and UNC paths.
        assert_eq!(project_of(r"C:\Users\me\src\app"), "app");
        assert_eq!(project_of(r"C:\Users\me\src\app\"), "app");
        assert_eq!(
            project_of(r"\\wsl.localhost\ubuntu-24.04\home\u\dazzling-mclaren-8fd947"),
            "dazzling-mclaren-8fd947"
        );
        assert_eq!(project_of(""), "");
        assert_eq!(project_of("/"), "/");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn db_stat_changes_with_wal_edits_of_the_same_size() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("agent-sessions-stat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("c.db");
        let wal = dir.join("c.db-wal");
        std::fs::write(&db, b"db").unwrap();
        std::fs::write(&wal, b"frame-a").unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_796_124_435);
        let touch = |p: &Path, t: SystemTime| {
            File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap()
        };
        touch(&db, t0);
        touch(&wal, t0);
        let a = stat(&db);
        // A checkpoint reuses WAL frames: same size, mtime moves by less than a second.
        std::fs::write(&wal, b"frame-b").unwrap();
        touch(&wal, t0 + Duration::from_millis(300));
        let b = stat(&db);
        let txt = dir.join("s.jsonl");
        std::fs::write(&txt, b"12345").unwrap();
        let plain = stat(&txt);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!((a.0, b.0), (1_796_124_435, 1_796_124_435));
        assert_ne!(a.1, b.1);
        // Stored in a signed SQLite INTEGER.
        assert!(i64::try_from(a.1).is_ok() && i64::try_from(b.1).is_ok());
        assert_eq!(plain.1, 5);
    }

    fn fixture(ts: &str, requests: &[&str]) -> String {
        requests
            .iter()
            .map(|r| {
                format!(
                    r#"{{"type":"assistant","timestamp":"{ts}","requestId":"{r}","message":{{"model":"claude-sonnet-5","content":[{{"type":"text","text":"hi"}}],"usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
                ) + "\n"
            })
            .collect()
    }

    #[test]
    fn forked_session_does_not_double_count_shared_requests() {
        let none = HashSet::new();
        let titles = HashMap::new();
        let parse = |p: &str, data: &str, skip: &HashSet<String>| {
            parse_bytes(Agent::Claude, Path::new(p), data.as_bytes(), &titles, skip)
                .unwrap()
                .summary
        };
        let orig = parse(
            "/p/a.jsonl",
            &fixture("2026-09-01T10:00:00.000Z", &["r1", "r2"]),
            &none,
        );
        // The fork replays r1/r2 (same ids, same old timestamps) and adds r3.
        let fork_data = fixture("2026-09-01T10:00:00.000Z", &["r1", "r2"])
            + &fixture("2026-09-02T10:00:00.000Z", &["r3"]);
        let fork = parse("/p/b.jsonl", &fork_data, &none);
        assert_eq!(fork.usage.output, 15);

        // Fork listed first: the earlier-started file still owns the shared requests.
        let mut sessions = vec![fork, orig];
        sessions[0].started = Some("2026-09-01T10:00:00.000Z".into());
        sessions[1].started = Some("2026-08-31T10:00:00.000Z".into());
        mark_duplicate_requests(&mut sessions);
        assert_eq!(sessions[0].dup_request_ids, ["r1", "r2"]);
        assert!(sessions[1].dup_request_ids.is_empty());

        let skip: HashSet<String> = sessions[0].dup_request_ids.iter().cloned().collect();
        let deduped = parse("/p/b.jsonl", &fork_data, &skip);
        assert_eq!(deduped.usage.output, 5);
    }

    #[test]
    fn archived_subagent_keeps_its_metadata_when_reparsed() {
        let dir =
            std::env::temp_dir().join(format!("agent-sessions-archived-{}", std::process::id()));
        let subagents = dir.join(".claude/projects/p/S1/subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        let path = subagents.join("agent-x.jsonl");
        std::fs::write(&path, fixture("2026-09-01T10:00:00.000Z", &["r1"])).unwrap();
        std::fs::write(
            subagents.join("agent-x.meta.json"),
            r#"{"agentType":"reviewer","description":"check it","toolUseId":"t1"}"#,
        )
        .unwrap();
        // A file written just now counts as live and is not stored.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_796_124_435))
            .unwrap();
        let roots = Roots {
            sources: vec![Source::home(USER_SOURCE, dir.clone())],
            remotes: vec![],
            db_file: dir.join("sessions.db"),
        };
        let conn = Mutex::new(db::open(&roots.db_file).unwrap());
        let mut rows = HashMap::new();
        build(&roots, &conn, &mut rows);

        std::fs::remove_dir_all(dir.join(".claude")).unwrap();
        // As after a price or parser change.
        let row = rows.get_mut(&path).unwrap();
        row.version = row.version.wrapping_add(1);
        let index = build(&roots, &conn, &mut rows);
        std::fs::remove_dir_all(&dir).unwrap();

        let s = &index.sessions[0];
        assert!(s.archived);
        assert_eq!(s.usage.output, 5);
        assert_eq!(s.title, "[reviewer] check it");
        assert_eq!(s.agent_type.as_deref(), Some("reviewer"));
        assert_eq!(s.spawn_tool_call_id.as_deref(), Some("t1"));
        assert_eq!(s.parent_id.as_deref(), Some("S1"));
    }

    #[test]
    fn live_file_is_read_incrementally_and_from_scratch_when_rewritten() {
        let dir = std::env::temp_dir().join(format!("agent-sessions-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("S1.jsonl");
        let lines = fixture("2026-09-01T10:00:00.000Z", &["r1", "r2"]);
        let r1_end = lines.find('\n').unwrap() + 1;
        // r2 is still being written.
        std::fs::write(&path, &lines[..r1_end + 20]).unwrap();
        assert_eq!(live_summary(&path).unwrap().usage.output, 5);
        std::fs::write(&path, &lines).unwrap();
        assert_eq!(live_summary(&path).unwrap().usage.output, 10);

        std::fs::write(&path, fixture("2026-09-01T10:00:00.000Z", &["r3"])).unwrap();
        let s = live_summary(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((s.usage.output, s.request_ids), (5, vec!["r3".to_string()]));
    }

    #[test]
    fn tied_started_is_owned_by_the_same_file_regardless_of_order() {
        let none = HashSet::new();
        let titles = HashMap::new();
        let parse = |p: &str| {
            parse_bytes(
                Agent::Claude,
                Path::new(p),
                fixture("2026-09-01T10:00:00.000Z", &["r1"]).as_bytes(),
                &titles,
                &none,
            )
            .unwrap()
            .summary
        };
        for paths in [["/p/a.jsonl", "/p/b.jsonl"], ["/p/b.jsonl", "/p/a.jsonl"]] {
            let mut sessions: Vec<_> = paths.iter().map(|p| parse(p)).collect();
            assert_eq!(sessions[0].started, sessions[1].started);
            mark_duplicate_requests(&mut sessions);
            let owner: Vec<_> = sessions
                .iter()
                .filter(|s| s.dup_request_ids.is_empty())
                .map(|s| s.path.clone())
                .collect();
            assert_eq!(owner, [PathBuf::from("/p/a.jsonl")]);
        }
    }
}
