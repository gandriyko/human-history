//! A minimal Model Context Protocol server over stdio (newline-delimited JSON-RPC 2.0).
//! Tool schemas are hand-written next to the argument structs they describe: keep them in sync.

use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{absolute, config_path, load_config, ProjectFilter, Scope, Sort};
use crate::model::Agent;
use crate::search::{self, Filters};
use crate::{db, indexer};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const INSTRUCTIONS: &str = "Search and read the user's past conversations with coding agents (Claude Code, Codex, OpenCode, \
Copilot, pi, Hermes). Only the user's prompts and the agents' visible answers are indexed: tool calls, tool output and \
reasoning are not. Use search_sessions to find sessions, then read_session to read one. Use query for what \
search_sessions cannot express: FTS5 operators (OR, NEAR, prefix*), counts and joins in read-only SQL.";
/// A text cell of a `query` result longer than this many characters is cut.
const CELL_CHARS: usize = 2000;
/// A `query` statement still running after this is interrupted.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

fn args<T: DeserializeOwned>(params: &Value) -> Result<T, String> {
    let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    serde_json::from_value(arguments).map_err(|e| format!("invalid arguments: {e}"))
}

fn in_range(name: &str, value: usize, range: std::ops::RangeInclusive<usize>) -> Result<usize, String> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(format!("invalid arguments: {name} must be between {} and {}", range.start(), range.end()))
    }
}

fn open() -> Result<(Connection, crate::config::Config), String> {
    let config = load_config(&config_path())?;
    let path = config.index.database_path();
    let conn = db::connect(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((conn, config))
}

/// Opens the index and brings it up to date; a failed refresh leaves the existing index usable.
fn open_indexed() -> Result<(Connection, crate::config::Config), String> {
    let (conn, config) = open()?;
    if let Err(e) = indexer::index_all(&conn, &config) {
        eprintln!("human-history mcp: indexing failed, using the existing index: {e}");
    }
    Ok((conn, config))
}

fn tools() -> Value {
    let annotations = |read_only: bool| {
        json!({"readOnlyHint": read_only, "idempotentHint": true, "destructiveHint": false, "openWorldHint": false})
    };
    json!([
        {
            "name": "search_sessions",
            "title": "Search past agent sessions",
            "description": "Full-text search over the user's past coding-agent conversations (prompts and visible answers \
only). Words are ANDed, the last bare word matches as a prefix, \"quoted phrases\" match exactly; case and diacritics \
are ignored. Returns sessions, best match first, with a snippet around the best hit. An empty query lists sessions by \
recency. The index is refreshed before every search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search text; empty lists sessions by recency."},
                    "scope": {"type": "string", "enum": ["both", "user", "assistant", "title"], "default": "both",
                        "description": "Search prompts and answers, only the user's prompts, only agent answers, or session titles (fuzzy)."},
                    "project_dir": {"type": "string", "description": "Absolute path of the project the user is working in; enables project_filter."},
                    "project_filter": {"type": "string", "enum": ["all", "repository", "current-worktree"],
                        "description": "Limit to the git repository (all worktrees) or the worktree of project_dir. Default: repository when project_dir is given, else all."},
                    "agent": {"type": "string", "enum": ["claude", "codex", "opencode", "copilot", "pi", "hermes"], "description": "One agent only."},
                    "branch": {"type": "string", "description": "Sessions recorded on this git branch."},
                    "since": {"type": "string", "description": "ISO date or time, e.g. 2026-10-01; last activity at or after it (UTC)."},
                    "until": {"type": "string", "description": "ISO date or time; last activity before it (UTC)."},
                    "cwd": {"type": "string", "description": "Sessions started in exactly this directory."},
                    "favorites_only": {"type": "boolean", "default": false, "description": "Only sessions marked as favorites."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20, "description": "Maximum sessions returned."}
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": annotations(true)
        },
        {
            "name": "read_session",
            "title": "Read a past agent session",
            "description": "Read the conversation of one session (user prompts and agent answers, oldest first). Conversations \
can be long: read a page at a time and continue with offset = next_offset until it is null.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "Session id or a unique prefix of it, from search_sessions."},
                    "role": {"type": "string", "enum": ["user", "assistant"], "description": "Only messages by this role."},
                    "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Messages to skip (after the role filter)."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "Maximum messages returned."}
                },
                "required": ["session_id"],
                "additionalProperties": false
            },
            "annotations": annotations(true)
        },
        {
            "name": "set_favorite",
            "title": "Star or unstar a session",
            "description": "Mark a session as a favorite (starred, pinned to the top of the user's list) or remove it. \
Change favorites only when the user asks for it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "Session id or a unique prefix of it."},
                    "favorite": {"type": "boolean", "description": "true to add to favorites, false to remove."}
                },
                "required": ["session_id", "favorite"],
                "additionalProperties": false
            },
            "annotations": annotations(false)
        },
        {
            "name": "query",
            "title": "Query the session index with SQL",
            "description": "Run one read-only SQLite SELECT (or WITH ... SELECT) over the index of the user's past \
coding-agent conversations. Use it when search_sessions is not enough: FTS5 operators, counts, grouping, joins. \
The index is refreshed first. Other statements, several statements, ATTACH and PRAGMA are refused; a query stops \
after 10 seconds.\n\
\n\
Tables:\n\
- sessions(key PRIMARY KEY, agent, session_id, path, cwd, worktree, repo, branch, agent_title, title, created_at, \
updated_at, user_count, assistant_count, removed_at). key is '<agent>:<session_id>'. removed_at is set when the \
agent's own logs of the session were deleted; the session and its messages stay in the index. agent is claude, codex, opencode, copilot, \
pi or hermes. repo is the repository's common git dir (e.g. '/src/app/.git', shared by its worktrees), worktree its \
top directory. Times are ISO-8601 UTC text, e.g. '2026-11-03T15:09:43.878+00:00': compare them as strings.\n\
- messages(id INTEGER PRIMARY KEY, session_key -> sessions.key, role 'user'|'assistant', ts, text). Only prompts \
and visible answers; no tool calls, tool output or reasoning.\n\
- messages_fts(text): FTS5 index of messages.text. messages_fts.rowid = messages.id. Tokenizer unicode61 with \
remove_diacritics: case and diacritics are ignored, there is NO stemming.\n\
- favorites(session_key -> sessions.key): sessions the user starred.\n\
\n\
FTS5 MATCH syntax: words are ANDed; OR, NOT, NEAR(a b, 10), \"exact phrase\", prefix* (use prefixes for Ukrainian \
and other inflected word forms: 'міграці*' matches міграція, міграції, міграцію). Rank with bm25(messages_fts) \
(lower is better); show context with snippet(messages_fts, 0, '[', ']', '…', 12).\n\
\n\
Examples:\n\
SELECT s.session_id, s.title, snippet(messages_fts, 0, '[', ']', '…', 12) AS hit FROM messages_fts \
JOIN messages m ON m.id = messages_fts.rowid JOIN sessions s ON s.key = m.session_key \
WHERE messages_fts MATCH 'docker OR podman' ORDER BY bm25(messages_fts) LIMIT 20\n\
SELECT m.session_key, m.ts FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid \
WHERE messages_fts MATCH 'NEAR(celery retry, 8)' AND m.role = 'user'\n\
SELECT DISTINCT m.session_key FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid \
WHERE messages_fts MATCH 'міграці* AND alembic'\n\
SELECT repo, count(*) AS sessions FROM sessions WHERE updated_at >= '2026-11-01' GROUP BY repo ORDER BY sessions DESC\n\
\n\
Result: {columns, rows (arrays in column order), truncated (true when more rows than limit existed)}. Text cells \
longer than 2000 characters are cut and end with '… [cut, N chars in all]'; select snippet() or substr() instead \
of whole texts. A session_id from a row works with read_session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": {"type": "string", "description": "One SELECT or WITH statement."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 100, "description": "Maximum rows returned."}
                },
                "required": ["sql"],
                "additionalProperties": false
            },
            "annotations": annotations(true)
        }
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    scope: Scope,
    project_dir: Option<String>,
    project_filter: Option<ProjectFilter>,
    agent: Option<Agent>,
    branch: Option<String>,
    since: Option<String>,
    until: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    favorites_only: bool,
    limit: Option<usize>,
}

fn search_sessions(params: &Value) -> Result<Value, String> {
    let a: SearchArgs = args(params)?;
    let limit = in_range("limit", a.limit.unwrap_or(20), 1..=100)?;
    let project = match (a.project_filter, &a.project_dir) {
        (Some(ProjectFilter::All) | None, None) => ProjectFilter::All,
        (None, Some(_)) => ProjectFilter::Repository,
        (Some(filter), Some(_)) => filter,
        (Some(_), None) => return Err("invalid arguments: project_filter needs project_dir".into()),
    };
    let abs = |p: &str| absolute(Path::new(p)).to_string_lossy().into_owned();
    let filters = Filters {
        project,
        cwd: a.project_dir.as_deref().map(abs),
        exact_cwd: a.cwd.as_deref().map(abs),
        agent: a.agent.map(|x| x.as_str().to_string()),
        branch: a.branch,
        since: a.since,
        until: a.until,
        favorites_only: a.favorites_only,
        hide_removed: false,
    };
    let (conn, _) = open_indexed()?;
    let rows = search::search(&conn, &a.query, a.scope, &filters, Sort::LastActivityDesc, limit).map_err(|e| e.to_string())?;
    Ok(json!({ "sessions": rows }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    session_id: String,
    role: Option<Role>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Assistant,
}

fn read_session(params: &Value) -> Result<Value, String> {
    let a: ReadArgs = args(params)?;
    let limit = in_range("limit", a.limit.unwrap_or(50), 1..=200)?;
    let (conn, _) = open()?;
    let row = search::find_session(&conn, &a.session_id)?;
    let wanted = a.role.map(|r| if r == Role::User { "user" } else { "assistant" });
    let all = search::messages(&conn, &row.key).map_err(|e| e.to_string())?;
    let selected: Vec<_> = all.iter().enumerate().filter(|(_, m)| wanted.is_none_or(|w| m.role == w)).collect();
    let page: Vec<Value> = selected
        .iter()
        .skip(a.offset)
        .take(limit)
        .map(|(i, m)| json!({"index": i, "role": m.role, "ts": m.ts, "text": m.text}))
        .collect();
    let next = a.offset + page.len();
    Ok(json!({
        "session": row,
        "total_messages": selected.len(),
        "offset": a.offset,
        "messages": page,
        "next_offset": (next < selected.len()).then_some(next),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FavoriteArgs {
    session_id: String,
    favorite: bool,
}

fn set_favorite(params: &Value) -> Result<Value, String> {
    let a: FavoriteArgs = args(params)?;
    let (conn, _) = open()?;
    let row = search::find_session(&conn, &a.session_id)?;
    search::set_favorite(&conn, &row.key, a.favorite).map_err(|e| e.to_string())?;
    Ok(json!({"session_id": row.session_id, "title": row.title, "favorite": a.favorite}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    sql: String,
    limit: Option<usize>,
}

/// The first keyword of `sql`, lowercased, after whitespace and comments.
fn first_keyword(mut sql: &str) -> String {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = rest.split_once('\n').map_or("", |(_, r)| r);
        } else if let Some(rest) = sql.strip_prefix("/*") {
            sql = rest.split_once("*/").map_or("", |(_, r)| r);
        } else {
            return sql.chars().take_while(char::is_ascii_alphabetic).collect::<String>().to_ascii_lowercase();
        }
    }
}

fn cell(value: ValueRef) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => i.into(),
        ValueRef::Real(f) => f.into(),
        ValueRef::Text(t) => {
            let text = String::from_utf8_lossy(t);
            match text.char_indices().nth(CELL_CHARS) {
                Some((end, _)) => format!("{}… [cut, {} chars in all]", &text[..end], text.chars().count()).into(),
                None => text.into(),
            }
        }
        ValueRef::Blob(b) => format!("[blob, {} bytes]", b.len()).into(),
    }
}

fn query(params: &Value) -> Result<Value, String> {
    let a: QueryArgs = args(params)?;
    let limit = in_range("limit", a.limit.unwrap_or(100), 1..=500)?;
    let refused = || Err("only one read-only SELECT or WITH statement is allowed".to_string());
    if !matches!(first_keyword(&a.sql).as_str(), "select" | "with") {
        return refused();
    }
    // The writer stays open while we read: it keeps the WAL files a read-only connection needs.
    let (_writer, config) = open_indexed()?;
    let path = config.index.database_path();
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare(&a.sql).map_err(|e| e.to_string())?;
    if !stmt.readonly() {
        return refused();
    }
    let columns: Vec<String> = stmt.column_names().map(String::from).collect();

    let (_done, timer) = mpsc::channel::<()>();
    let interrupt = conn.get_interrupt_handle();
    std::thread::spawn(move || {
        if timer.recv_timeout(QUERY_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout) {
            interrupt.interrupt();
        }
    });
    let failed = |e: rusqlite::Error| match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::OperationInterrupted) => format!("query stopped after {} s", QUERY_TIMEOUT.as_secs()),
        _ => e.to_string(),
    };
    let mut rows = stmt.query([]).map_err(failed)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(failed)? {
        if out.len() == limit {
            return Ok(json!({"columns": columns, "rows": out, "truncated": true}));
        }
        out.push((0..columns.len()).map(|i| row.get_ref(i).map(cell)).collect::<Result<Vec<_>, _>>().map_err(failed)?);
    }
    Ok(json!({"columns": columns, "rows": out, "truncated": false}))
}

fn call_tool(params: &Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
    let result = match name {
        "search_sessions" => search_sessions(params),
        "read_session" => read_session(params),
        "set_favorite" => set_favorite(params),
        "query" => query(params),
        _ => return Err((-32602, format!("unknown tool {name:?}"))),
    };
    match result {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_default();
            Ok(json!({"content": [{"type": "text", "text": text}], "structuredContent": value}))
        }
        Err(message) => Ok(json!({"content": [{"type": "text", "text": message}], "isError": true})),
    }
}

/// The response to one line, or `None` for notifications.
fn handle(line: &str) -> Option<Value> {
    let reply = |id: &Value, result: Result<Value, (i64, String)>| {
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        })
    };
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return reply(&Value::Null, Err((-32700, "parse error".into())));
    };
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return reply(&request.get("id").cloned().unwrap_or(Value::Null), Err((-32600, "invalid request".into())));
    };
    let id = request.get("id")?;
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "human-history", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => call_tool(&params),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    reply(id, result)
}

/// Serves MCP on stdin/stdout until stdin closes.
pub fn serve() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle(&line)
            && writeln!(out, "{response}").and_then(|_| out.flush()).is_err()
        {
            break;
        }
    }
}
