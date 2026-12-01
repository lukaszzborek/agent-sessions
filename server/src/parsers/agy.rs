//! Antigravity CLI (`agy`): one SQLite file per conversation, its rows protobuf blobs with no
//! published schema. Field numbers were read off agy 1.5 conversations.
use crate::model::*;
use rusqlite::{OpenFlags, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const STEP_USER: u64 = 14;
const STEP_MODEL: u64 = 15;
const STEP_MESSAGE: u64 = 101;
const STEP_TOOL: u64 = 132;

const STEP_STATUS_ERROR: u64 = 7;

// Fields of the bytes `extract` writes and `parse` reads.
const RAW_META: u32 = 1;
const RAW_TITLE: u32 = 2;
const RAW_STEP: u32 = 3;
const RAW_MODEL: u32 = 4;

/// Conversation metadata from `conversation_summaries.db` beside the `conversations` dir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SummaryMeta {
    pub title: Option<String>,
    pub parent_id: Option<String>,
    pub agent_type: Option<String>,
}

/// Loads conversation titles and parent links from each agy home's `conversation_summaries.db`.
pub fn load_summaries(agy_homes: &[PathBuf]) -> HashMap<String, SummaryMeta> {
    let mut out: HashMap<String, SummaryMeta> = HashMap::new();
    for home in agy_homes {
        let db = home.join("conversation_summaries.db");
        let Ok(conn) = rusqlite::Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            continue;
        };
        let _ = conn.busy_timeout(Duration::from_secs(2));
        let full = conn.prepare(
            "select conversation_id, title, parent_conversation_id, agent_name from conversation_summaries",
        );
        if let Ok(mut stmt) = full {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(id) = r.get::<_, String>(0) else {
                        continue;
                    };
                    let entry = out.entry(id).or_default();
                    if let Some(t) = r
                        .get::<_, Option<String>>(1)
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                    {
                        entry.title = Some(t);
                    }
                    if let Some(p) = r
                        .get::<_, Option<String>>(2)
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                    {
                        entry.parent_id = Some(p);
                    }
                    if let Some(a) = r
                        .get::<_, Option<String>>(3)
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                    {
                        entry.agent_type = Some(a);
                    }
                }
            }
        } else if let Ok(mut stmt) =
            conn.prepare("select conversation_id, title from conversation_summaries")
        {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(id) = r.get::<_, String>(0) else {
                        continue;
                    };
                    if let Some(title) = r
                        .get::<_, Option<String>>(1)
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                    {
                        out.entry(id).or_default().title = Some(title);
                    }
                }
            }
        }
        if let Ok(mut stmt) =
            conn.prepare("select conversation_id, parent_id from conversation_parents")
        {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let (Ok(id), Ok(parent)) = (r.get::<_, String>(0), r.get::<_, String>(1))
                    else {
                        continue;
                    };
                    if !parent.trim().is_empty() {
                        let entry = out.entry(id).or_default();
                        if entry.parent_id.is_none() {
                            entry.parent_id = Some(parent);
                        }
                    }
                }
            }
        };
    }
    out
}

/// Copies what `parse` needs out of the conversation db at `path` (a `.db` whose recent writes
/// sit in its `-wal`) into one self-contained blob, so it can be stored like a jsonl log and
/// reparsed after agy deletes the conversation. Step payloads are kept as agy wrote them; the
/// per-call generator metadata, which repeats the whole prompt, is cut down to model names.
///
/// # Errors
/// Fails when the db cannot be opened or read.
pub fn extract(path: &Path) -> anyhow::Result<Vec<u8>> {
    let conn = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    // One read transaction, so steps and models come from the same snapshot while agy writes.
    let tx = conn.unchecked_transaction()?;
    let mut out = Vec::new();
    let meta: Option<Vec<u8>> = tx
        .query_row("select data from trajectory_metadata_blob", [], |r| {
            r.get(0)
        })
        .optional()?;
    put_bytes(&mut out, RAW_META, &meta.unwrap_or_default());
    if let Some(t) = title(path) {
        put_bytes(&mut out, RAW_TITLE, t.as_bytes());
    }
    let mut needed_models: HashSet<u64> = HashSet::new();
    let mut stmt = tx.prepare(
        "select idx, step_type, status, step_payload, error_details from steps order by idx",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let step_type = r.get::<_, i64>(1)? as u64;
        let payload = r.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default();
        if step_type == STEP_MODEL {
            if let Some(id) = field(&payload, 5).and_then(|m| int(m, 11)) {
                needed_models.insert(id);
            }
        }
        let mut step = Vec::new();
        put_int(&mut step, 1, r.get::<_, i64>(0)? as u64);
        put_int(&mut step, 2, step_type);
        put_int(&mut step, 3, r.get::<_, i64>(2)? as u64);
        put_bytes(&mut step, 4, &payload);
        if let Some(e) = r.get::<_, Option<Vec<u8>>>(4)?.filter(|e| !e.is_empty()) {
            put_bytes(&mut step, 5, &e);
        }
        put_bytes(&mut out, RAW_STEP, &step);
    }
    let mut models: BTreeMap<u64, String> = BTreeMap::new();
    if !needed_models.is_empty() {
        // Earliest rows carry the smallest prompts; stop once every model id used in steps is known.
        let mut stmt = tx.prepare("select data from gen_metadata order by idx")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let Some(data) = r.get::<_, Option<Vec<u8>>>(0)? else {
                continue;
            };
            let Some(g) = field(&data, 1) else { continue };
            if let (Some(n), Some(name)) = (int(g, 3), text(g, 19)) {
                models.insert(n, name);
                if needed_models.iter().all(|id| models.contains_key(id)) {
                    break;
                }
            }
        }
    }
    for (n, name) in models {
        let mut m = Vec::new();
        put_int(&mut m, 1, n);
        put_bytes(&mut m, 2, name.as_bytes());
        put_bytes(&mut out, RAW_MODEL, &m);
    }
    Ok(out)
}

/// Title agy generated for the conversation, kept in `conversation_summaries.db` beside the
/// `conversations` dir. Stored inside the extracted blob so archived sessions keep their title.
fn title(path: &Path) -> Option<String> {
    let id = path.file_stem()?.to_str()?;
    let db = path.parent()?.parent()?.join("conversation_summaries.db");
    let conn = rusqlite::Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.busy_timeout(Duration::from_secs(2)).ok()?;
    conn.query_row(
        "select title from conversation_summaries where conversation_id = ?1",
        [id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .filter(|t| !t.trim().is_empty())
}

/// Parses the blob `extract` made.
///
/// # Errors
/// Never fails today; the signature matches the other parsers.
pub fn parse(
    path: &Path,
    data: &[u8],
    summaries: &HashMap<String, SummaryMeta>,
) -> anyhow::Result<Parsed> {
    let sid = path
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_string();
    let sum_meta = summaries.get(&sid);
    let meta = field(data, RAW_META).unwrap_or_default();
    let workspace = field(meta, 1).unwrap_or_default();
    let cwd_raw = text(workspace, 1)
        .filter(|s| !s.is_empty())
        .or_else(|| text(meta, 7))
        .unwrap_or_default();
    let cwd = file_uri_to_path(&cwd_raw);
    let models: HashMap<u64, String> = fields(data, RAW_MODEL)
        .filter_map(|m| Some((int(m, 1)?, text(m, 2)?)))
        .collect();
    let mut title = sum_meta
        .and_then(|s| s.title.clone())
        .or_else(|| text(data, RAW_TITLE));
    let mut events: Vec<Event> = Vec::new();
    let mut last_model: Option<String> = None;
    let mut next_id = 0u32;
    let mut id = || {
        next_id += 1;
        next_id
    };

    for step in fields(data, RAW_STEP) {
        let payload = field(step, 4).unwrap_or_default();
        let m = field(payload, 5).unwrap_or_default();
        let created_ts = field(m, 1).and_then(timestamp);
        // Field 8 is `completed_at` (present on finished model/tool/message steps).
        let completed_ts = field(m, 8)
            .and_then(timestamp)
            .or_else(|| created_ts.clone());
        match int(step, 2).unwrap_or(0) {
            STEP_USER => {
                let t = field(payload, 19)
                    .and_then(|u| text(u, 2))
                    .unwrap_or_default();
                let t = t.trim();
                if t.is_empty() {
                    continue;
                }
                if title.is_none() {
                    title = Some(first_line_title(t));
                }
                let mut e = Event::new(id(), EventKind::User);
                e.ts = created_ts;
                e.text = Some(t.to_string());
                events.push(e);
            }
            STEP_MODEL => {
                let body = field(payload, 20).unwrap_or_default();
                let model = int(m, 11).and_then(|n| models.get(&n).cloned());
                if let Some(cur) = &model {
                    if last_model.as_deref().is_some_and(|prev| prev != cur) {
                        let mut mc = Event::new(id(), EventKind::ModelChange);
                        mc.ts = completed_ts.clone();
                        mc.model = Some(cur.clone());
                        mc.text = Some(format!("switched to {cur}"));
                        events.push(mc);
                    }
                    last_model = Some(cur.clone());
                }
                let usage = field(m, 9)
                    .map(|u| Usage {
                        input: int(u, 2).unwrap_or(0),
                        // Includes the thinking tokens (field 9).
                        output: int(u, 3).unwrap_or(0),
                        cache_read: int(u, 5).unwrap_or(0),
                        reasoning: int(u, 9).unwrap_or(0),
                        ..Usage::default()
                    })
                    .filter(|u| !u.is_zero());
                let start = events.len();
                for (kind, f) in [(EventKind::Thinking, 3), (EventKind::Assistant, 1)] {
                    if let Some(t) = text(body, f).filter(|t| !t.trim().is_empty()) {
                        let mut e = Event::new(id(), kind);
                        e.text = Some(t);
                        events.push(e);
                    }
                }
                for call in fields(body, 7) {
                    let name = text(call, 2);
                    let is_subagent = name.as_deref() == Some("invoke_subagent");
                    let mut e = Event::new(
                        id(),
                        if is_subagent {
                            EventKind::Subagent
                        } else {
                            EventKind::ToolCall
                        },
                    );
                    e.tool_call_id = text(call, 1);
                    e.tool_name = name;
                    if let Some(raw_args) = text(call, 3) {
                        match serde_json::from_str::<serde_json::Value>(&raw_args) {
                            Ok(v) => {
                                if is_subagent {
                                    let mut meta = serde_json::Map::new();
                                    if let Some(t) = v.get("TypeName").and_then(|x| x.as_str()) {
                                        meta.insert("agent_type".into(), t.into());
                                    }
                                    if let Some(r) = v.get("Role").and_then(|x| x.as_str()) {
                                        meta.insert("description".into(), r.into());
                                    }
                                    if let Some(mm) = v
                                        .get("Model")
                                        .and_then(|x| x.as_str())
                                        .filter(|x| *x != "inherit")
                                    {
                                        meta.insert("model".into(), mm.into());
                                    }
                                    if !meta.is_empty() {
                                        e.meta = Some(serde_json::Value::Object(meta));
                                    }
                                }
                                e.text = Some(json_text(&v));
                            }
                            Err(_) => e.text = Some(raw_args),
                        }
                    }
                    events.push(e);
                }
                if events.len() == start && usage.is_some() {
                    // A call with no text or tool call (cancelled turn) still cost tokens.
                    let mut e = Event::new(id(), EventKind::Assistant);
                    e.text = Some(String::new());
                    events.push(e);
                }
                if let Some(e) = events.get_mut(start) {
                    e.usage = usage;
                }
                for e in &mut events[start..] {
                    e.ts = completed_ts.clone();
                    e.model = model.clone();
                }
            }
            STEP_TOOL => {
                let call = field(m, 4).unwrap_or_default();
                let tool_name = text(call, 2);
                let mut out = field(payload, 140)
                    .and_then(|r| field(r, 2))
                    .and_then(|r| text(r, 1))
                    .unwrap_or_default();
                let err_msg = field(step, 5).and_then(|err| {
                    text(err, 2)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| text(err, 3).filter(|s| !s.trim().is_empty()))
                });
                if let Some(err) = err_msg {
                    if out.trim().is_empty() {
                        out = err;
                    } else if !out.contains(&err) {
                        out.push('\n');
                        out.push_str(&err);
                    }
                }
                let status = int(step, 3).unwrap_or(0);
                let mut e = Event::new(id(), EventKind::ToolResult);
                e.ts = completed_ts;
                e.tool_call_id = text(call, 1);
                e.is_error = field(step, 5).is_some()
                    || status == STEP_STATUS_ERROR
                    || (tool_name.as_deref() == Some("run_command") && failed_command(&out));
                e.tool_name = tool_name;
                e.text = Some(out);
                events.push(e);
            }
            STEP_MESSAGE => {
                let body = field(payload, 114).unwrap_or_default();
                let heading = field(body, 2)
                    .and_then(|s| text(s, 1))
                    .filter(|s| !s.trim().is_empty());
                let detail = field(body, 4)
                    .and_then(|d| text(d, 4))
                    .filter(|s| !s.trim().is_empty());
                let msg = match (heading, detail) {
                    (Some(h), Some(d)) => format!("{h}\n{d}"),
                    (None, Some(d)) => d,
                    (Some(h), None) => h,
                    (None, None) => text(body, 1).unwrap_or_default(),
                };
                if !msg.trim().is_empty() {
                    let mut e = Event::new(id(), EventKind::System);
                    e.ts = completed_ts;
                    e.text = Some(msg);
                    if let Some(sub) = text(body, 3).filter(|s| !s.is_empty()) {
                        e.meta = Some(serde_json::json!({ "subtype": sub }));
                    }
                    events.push(e);
                }
            }
            _ => {}
        }
    }

    let mut summary = SessionSummary {
        agent: Agent::Agy,
        id: sid,
        path: path.to_path_buf(),
        cwd,
        project: String::new(),
        title: title.unwrap_or_else(|| "(untitled)".into()),
        started: None,
        ended: None,
        models: vec![],
        user_msgs: 0,
        assistant_msgs: 0,
        tool_calls: 0,
        tools: vec![],
        usage: Usage::default(),
        cost: None,
        parent_id: sum_meta.and_then(|s| s.parent_id.clone()),
        children: vec![],
        git_branch: text(workspace, 4),
        version: None,
        spawn_tool_call_id: None,
        archived: false,
        hooks: vec![],
        skills: vec![],
        cmds: vec![],
        subagents: vec![],
        agent_type: sum_meta.and_then(|s| s.agent_type.clone()),
        tags: vec![],
        source: String::new(),
        max_context: 0,
        buckets: vec![],
        request_ids: vec![],
        dup_request_ids: vec![],
        context_window: None,
        week_reset: None,
    };
    for e in events.iter_mut() {
        let Some(u) = &e.usage else { continue };
        summary.usage.add(u);
        e.cost = e.model.as_deref().and_then(|m| crate::pricing::cost(m, u));
        if let Some(c) = e.cost {
            *summary.cost.get_or_insert(0.0) += c;
        }
    }
    summarize_from_events(&mut summary, &mut events);
    if summary.started.is_none() {
        summary.started = field(meta, 2).and_then(timestamp);
    }
    Ok(Parsed { summary, events })
}

/// agy prefixes `run_command` output with `Command exited with code N.` (after an optional 3-line
/// truncation banner and Created/Completed lines, before `Command output:`).
fn failed_command(out: &str) -> bool {
    out.lines()
        .take_while(|l| *l != "Command output:")
        .take(10)
        .filter_map(|l| l.strip_prefix("Command exited with code "))
        .any(|c| c.trim_end_matches('.') != "0")
}

/// `google.protobuf.Timestamp` -> `yyyy-mm-ddThh:mm:ss.mmmZ`.
fn timestamp(t: &[u8]) -> Option<String> {
    let secs = i64::try_from(int(t, 1)?).ok()?;
    let millis = int(t, 2).unwrap_or(0) / 1_000_000;
    // Civil from days (Howard Hinnant).
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    Some(format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    ))
}

#[derive(Debug, Clone, Copy)]
enum Value<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// Top-level fields of a protobuf message; stops at the first malformed byte.
fn decode(mut b: &[u8]) -> impl Iterator<Item = (u32, Value<'_>)> {
    std::iter::from_fn(move || {
        let key = varint(&mut b)?;
        let value = match key & 7 {
            0 => Value::Int(varint(&mut b)?),
            1 => Value::Int(u64::from_le_bytes(take(&mut b, 8)?.try_into().ok()?)),
            2 => {
                let n = usize::try_from(varint(&mut b)?).ok()?;
                Value::Bytes(take(&mut b, n)?)
            }
            5 => Value::Int(u32::from_le_bytes(take(&mut b, 4)?.try_into().ok()?).into()),
            _ => return None,
        };
        Some((u32::try_from(key >> 3).ok()?, value))
    })
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let (&x, rest) = b.split_first()?;
        *b = rest;
        v |= u64::from(x & 0x7f) << shift;
        if x < 0x80 {
            return Some(v);
        }
    }
    None
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if b.len() < n {
        return None;
    }
    let (head, rest) = b.split_at(n);
    *b = rest;
    Some(head)
}

fn fields(msg: &[u8], f: u32) -> impl Iterator<Item = &[u8]> {
    decode(msg).filter_map(move |(n, v)| match v {
        Value::Bytes(b) if n == f => Some(b),
        _ => None,
    })
}

fn field(msg: &[u8], f: u32) -> Option<&[u8]> {
    fields(msg, f).next()
}

fn int(msg: &[u8], f: u32) -> Option<u64> {
    decode(msg).find_map(|(n, v)| match v {
        Value::Int(x) if n == f => Some(x),
        _ => None,
    })
}

fn text(msg: &[u8], f: u32) -> Option<String> {
    field(msg, f).map(|b| String::from_utf8_lossy(b).into_owned())
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_int(out: &mut Vec<u8>, f: u32, v: u64) {
    put_varint(out, u64::from(f) << 3);
    put_varint(out, v);
}

fn put_bytes(out: &mut Vec<u8>, f: u32, b: &[u8]) {
    put_varint(out, u64::from(f) << 3 | 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Convert a `file://` URI to a local filesystem path, decoding `%XX` escapes and stripping the
/// leading slash before a Windows drive letter (`/C:/...` -> `C:/...`). Non-URIs pass through.
fn file_uri_to_path(s: &str) -> String {
    let Some(rest) = s.strip_prefix("file://") else {
        return s.to_string();
    };
    let rest = rest
        .strip_prefix("localhost")
        .filter(|r| r.starts_with('/'))
        .unwrap_or(rest);
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let raw = rest.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex(raw[i + 1]), hex(raw[i + 2])) {
                bytes.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&bytes);
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        decoded[1..].to_string()
    } else {
        decoded.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: u64) -> Vec<u8> {
        let mut t = Vec::new();
        put_int(&mut t, 1, secs);
        put_int(&mut t, 2, 821_000_000);
        t
    }

    fn step(idx: u64, ty: u64, payload: &[u8]) -> Vec<u8> {
        step_full(idx, ty, 3, payload, None)
    }

    fn step_full(idx: u64, ty: u64, status: u64, payload: &[u8], err: Option<&[u8]>) -> Vec<u8> {
        let mut s = Vec::new();
        put_int(&mut s, 1, idx);
        put_int(&mut s, 2, ty);
        put_int(&mut s, 3, status);
        put_bytes(&mut s, 4, payload);
        if let Some(e) = err {
            put_bytes(&mut s, 5, e);
        }
        s
    }

    #[test]
    fn file_uri_decoding() {
        assert_eq!(
            file_uri_to_path("file:///home/u/My%20Repo"),
            "/home/u/My Repo"
        );
        assert_eq!(
            file_uri_to_path("file://localhost/home/u/repo"),
            "/home/u/repo"
        );
        assert_eq!(file_uri_to_path("file:///home/u/caf%C3%A9"), "/home/u/café");
        assert_eq!(
            file_uri_to_path("file:///C:/Users/me/repo"),
            "C:/Users/me/repo"
        );
        assert_eq!(file_uri_to_path("/plain/path"), "/plain/path");
    }

    #[test]
    fn timestamp_is_utc_iso() {
        assert_eq!(
            timestamp(&ts(1796124435)).as_deref(),
            Some("2026-12-01T11:27:15.821Z")
        );
    }

    #[test]
    fn parses_prompt_reply_tool_call_and_result() {
        let mut raw = Vec::new();
        let mut ws = Vec::new();
        put_bytes(&mut ws, 1, b"file:///home/u/my%20repo");
        put_bytes(&mut ws, 4, b"main");
        let mut meta = Vec::new();
        put_bytes(&mut meta, 1, &ws);
        put_bytes(&mut raw, RAW_META, &meta);

        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124435));
        let mut user = Vec::new();
        put_bytes(&mut user, 2, b"check the branch");
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 19, &user);
        put_bytes(&mut raw, RAW_STEP, &step(0, STEP_USER, &p));

        let mut usage = Vec::new();
        put_int(&mut usage, 2, 100);
        put_int(&mut usage, 3, 30);
        put_int(&mut usage, 5, 900);
        put_int(&mut usage, 9, 20);
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124436));
        put_bytes(&mut m, 8, &ts(1796124440));
        put_bytes(&mut m, 9, &usage);
        put_int(&mut m, 11, 1532);
        let mut call = Vec::new();
        put_bytes(&mut call, 1, b"call_1");
        put_bytes(&mut call, 2, b"run_command");
        put_bytes(&mut call, 3, br#"{"CommandLine":"git status"}"#);
        let mut body = Vec::new();
        put_bytes(&mut body, 3, b"thinking about it");
        put_bytes(&mut body, 7, &call);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 20, &body);
        put_bytes(&mut raw, RAW_STEP, &step(1, STEP_MODEL, &p));

        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124440));
        put_bytes(&mut m, 8, &ts(1796124445));
        put_bytes(&mut m, 4, &call);
        let mut res = Vec::new();
        put_bytes(
            &mut res,
            1,
            b"The tool's output was truncated.\n\nPreview:\nCreated At: x\nCompleted At: y\nCommand exited with code 4.\n\nCommand output:\nnope",
        );
        let mut r = Vec::new();
        put_bytes(&mut r, 2, &res);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 140, &r);
        put_bytes(&mut raw, RAW_STEP, &step(2, STEP_TOOL, &p));

        let mut model = Vec::new();
        put_int(&mut model, 1, 1532);
        put_bytes(&mut model, 2, b"gemini-4-neon");
        put_bytes(&mut raw, RAW_MODEL, &model);

        let p = parse(Path::new("/x/conversations/abc.db"), &raw, &HashMap::new()).unwrap();
        let s = &p.summary;
        assert_eq!(s.id, "abc");
        assert_eq!(s.cwd, "/home/u/my repo");
        assert_eq!(s.git_branch.as_deref(), Some("main"));
        assert_eq!(s.title, "check the branch");
        assert_eq!(s.models, ["gemini-4-neon"]);
        assert_eq!((s.user_msgs, s.tool_calls), (1, 1));
        assert_eq!(
            (s.usage.input, s.usage.output, s.usage.cache_read),
            (100, 30, 900)
        );
        // 100 x $3 + 900 x $0.15 + 30 x $15 per 1M tokens.
        let cost = s.cost.expect("gemini-4-neon is priced");
        assert!((cost - 0.000885).abs() < 1e-12);
        assert_eq!(s.cmds, [("git status".to_string(), 1)]);
        let kinds: Vec<_> = p.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                EventKind::User,
                EventKind::Thinking,
                EventKind::ToolCall,
                EventKind::ToolResult,
            ]
        );
        assert!(p.events[3].is_error);
        assert_eq!(p.events[3].tool_call_id.as_deref(), Some("call_1"));
        // ToolCall uses model completed_at (1796124440), ToolResult uses tool completed_at (1796124445).
        assert_eq!(p.events[2].ts.as_deref(), Some("2026-12-01T11:27:20.821Z"));
        assert_eq!(p.events[3].ts.as_deref(), Some("2026-12-01T11:27:25.821Z"));
    }

    #[test]
    fn error_details_read_file_false_positive_and_task_notification() {
        let mut raw = Vec::new();

        // 1) read_file with error_details (blank field 2, message in field 3) -> surfaces field 3.
        let mut call_err = Vec::new();
        put_bytes(&mut call_err, 1, b"c_err");
        put_bytes(&mut call_err, 2, b"read_file");
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124440));
        put_bytes(&mut m, 4, &call_err);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        let mut err = Vec::new();
        put_bytes(&mut err, 2, b"  ");
        put_bytes(&mut err, 3, b"file does not exist");
        put_bytes(
            &mut raw,
            RAW_STEP,
            &step_full(0, STEP_TOOL, STEP_STATUS_ERROR, &p, Some(&err)),
        );

        // 2) read_file whose content contains "Command exited with code 1." -> NOT an error.
        let mut call_ok = Vec::new();
        put_bytes(&mut call_ok, 1, b"c_ok");
        put_bytes(&mut call_ok, 2, b"read_file");
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124441));
        put_bytes(&mut m, 4, &call_ok);
        let mut res = Vec::new();
        put_bytes(&mut res, 1, b"Command exited with code 1.\nsome log");
        let mut r = Vec::new();
        put_bytes(&mut r, 2, &res);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 140, &r);
        put_bytes(&mut raw, RAW_STEP, &step(1, STEP_TOOL, &p));

        // 3) STEP_MESSAGE (101) background task notification -> System event.
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124442));
        let mut heading = Vec::new();
        put_bytes(&mut heading, 1, b"Tests finished");
        let mut detail = Vec::new();
        put_bytes(
            &mut detail,
            4,
            b"Task id \"t1\" finished with result:\nfailed",
        );
        let mut msg = Vec::new();
        put_bytes(&mut msg, 2, &heading);
        put_bytes(&mut msg, 3, b"task_notification");
        put_bytes(&mut msg, 4, &detail);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 114, &msg);
        put_bytes(&mut raw, RAW_STEP, &step(2, STEP_MESSAGE, &p));

        let mut summaries = HashMap::new();
        summaries.insert(
            "child".into(),
            SummaryMeta {
                title: Some("Updated async title".into()),
                parent_id: Some("parent-1".into()),
                agent_type: Some("research".into()),
            },
        );
        let parsed = parse(Path::new("/x/conversations/child.db"), &raw, &summaries).unwrap();
        assert_eq!(parsed.summary.title, "Updated async title");
        assert_eq!(parsed.summary.parent_id.as_deref(), Some("parent-1"));
        assert_eq!(parsed.summary.agent_type.as_deref(), Some("research"));
        assert!(parsed.events[0].is_error);
        assert_eq!(
            parsed.events[0].text.as_deref(),
            Some("file does not exist")
        );
        assert!(!parsed.events[1].is_error);
        assert_eq!(parsed.events[2].kind, EventKind::System);
        assert!(parsed.events[2]
            .text
            .as_deref()
            .unwrap()
            .contains("Tests finished"));
    }

    #[test]
    fn model_switch_and_subagent_call_and_zero_usage() {
        let mut raw = Vec::new();

        // Model 1: invoke_subagent
        let mut usage1 = Vec::new();
        put_int(&mut usage1, 2, 10);
        put_int(&mut usage1, 3, 5);
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124435));
        put_bytes(&mut m, 9, &usage1);
        put_int(&mut m, 11, 1);
        let mut call = Vec::new();
        put_bytes(&mut call, 1, b"sub_1");
        put_bytes(&mut call, 2, b"invoke_subagent");
        put_bytes(
            &mut call,
            3,
            br#"{"TypeName":"research","Role":"Codebase Researcher","Model":"flash","Prompt":"hi"}"#,
        );
        let mut body = Vec::new();
        put_bytes(&mut body, 7, &call);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 20, &body);
        put_bytes(&mut raw, RAW_STEP, &step(0, STEP_MODEL, &p));

        // Model 2: switched model, empty text with zero usage -> ModelChange only, no blank Assistant.
        let mut usage0 = Vec::new();
        put_int(&mut usage0, 2, 0);
        let mut m = Vec::new();
        put_bytes(&mut m, 1, &ts(1796124440));
        put_bytes(&mut m, 9, &usage0);
        put_int(&mut m, 11, 2);
        let mut p = Vec::new();
        put_bytes(&mut p, 5, &m);
        put_bytes(&mut p, 20, &[]);
        put_bytes(&mut raw, RAW_STEP, &step(1, STEP_MODEL, &p));

        for (id, name) in [(1u64, "gemini-4-neon"), (2, "gemini-4-hydrogen")] {
            let mut mm = Vec::new();
            put_int(&mut mm, 1, id);
            put_bytes(&mut mm, 2, name.as_bytes());
            put_bytes(&mut raw, RAW_MODEL, &mm);
        }

        let parsed = parse(Path::new("/x/conversations/s.db"), &raw, &HashMap::new()).unwrap();
        assert_eq!(parsed.events.len(), 2);
        assert_eq!(parsed.events[0].kind, EventKind::Subagent);
        assert_eq!(
            parsed.events[0].meta.as_ref().unwrap()["agent_type"],
            "research"
        );
        assert_eq!(parsed.events[1].kind, EventKind::ModelChange);
        assert_eq!(
            parsed.events[1].text.as_deref(),
            Some("switched to gemini-4-hydrogen")
        );
    }
}
