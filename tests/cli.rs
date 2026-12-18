//! End-to-end tests of the `human-history` binary in an isolated environment: its own config,
//! index, PATH and fake `claude` / `herdr` executables (nothing real is ever started).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    /// Indexes the shared fixtures (read-only) plus `root/claude` for sessions a test adds.
    fn new() -> Env {
        let env = Env { dir: tempfile::tempdir().unwrap() };
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for dir in ["bin", "claude", "state"] {
            std::fs::create_dir(env.path(dir)).unwrap();
        }
        let config = format!(
            "[paths]\nclaude = [{:?}, {:?}]\ncodex = [{:?}]\nopencode = []\ncopilot = []\npi = []\n\n[index]\ndatabase = {:?}\n",
            fixtures.join("claude"),
            env.path("claude"),
            fixtures.join("codex/sessions"),
            env.path("index.sqlite3"),
        );
        std::fs::write(env.path("config.toml"), config).unwrap();
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_human-history"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.dir.path())
            .env("PATH", format!("{}:/usr/bin:/bin", self.path("bin").display()))
            .env("HUMAN_HISTORY_CONFIG", self.path("config.toml"))
            .env("LOG", self.path("calls.log"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.path("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A Claude session recorded in `cwd`.
    fn session(&self, id: &str, cwd: &Path, ts: &str, prompt: &str) {
        let dir = self.path("claude").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let line = serde_json::json!({
            "type": "user", "uuid": format!("u-{id}"), "timestamp": ts, "cwd": cwd, "sessionId": id,
            "message": {"role": "user", "content": prompt},
        });
        std::fs::write(dir.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("calls.log")).unwrap_or_default().lines().map(str::to_string).collect()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn index_then_search_as_table_and_json() {
    let env = Env::new();
    assert!(env.ok(&["index"]).starts_with("scanned 3 files, parsed 3, +"));
    assert!(env.ok(&["index"]).starts_with("scanned 3 files, parsed 0, +0"));

    let rows: Vec<Value> = serde_json::from_str(&env.ok(&["search", "approval", "--json"])).unwrap();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        let snippet = row["snippet"].as_str().unwrap();
        assert!(snippet.to_lowercase().contains("approval") && !snippet.contains(['\x02', '\x03']));
        assert!(row["hits"].as_u64().unwrap() >= 1 && row["session_id"].is_string());
    }
    let codex: Vec<Value> = serde_json::from_str(&env.ok(&["search", "approval", "--agent", "codex", "--json"])).unwrap();
    assert!(codex.iter().all(|r| r["agent"] == "codex") && !codex.is_empty());
    let user_only: Vec<Value> = serde_json::from_str(&env.ok(&["search", "joinedload", "-s", "user", "--json"])).unwrap();
    assert!(user_only.is_empty());
    let titles: Vec<Value> = serde_json::from_str(&env.ok(&["search", "aprvl wrkflw", "-s", "title", "--json"])).unwrap();
    assert_eq!(titles[0]["title"], "Approval workflow");
    assert_eq!(env.ok(&["search", "zzzqqq", "--json"]).trim(), "[]");

    let table = env.ok(&["search", "approval"]);
    assert!(table.contains("Approval workflow") && table.contains("Approvals perf"), "{table}");
    assert!(!table.contains('\x1b'), "no colours when piped");
    assert!(!table.contains('★'));
    let favorite = |args: &[&str]| -> bool {
        let rows: Vec<Value> = serde_json::from_str(&env.ok(args)).unwrap();
        rows.iter().find(|r| r["title"] == "Approvals perf").unwrap()["favorite"].as_bool().unwrap()
    };
    for _ in 0..2 {
        // Idempotent: running it twice keeps the session a favorite.
        assert!(env.ok(&["favorite", "1111"]).starts_with("★ favorite 1111"));
    }
    assert!(favorite(&["search", "approval", "--json"]));
    let table = env.ok(&["search", "approval"]);
    assert!(table.contains("★ Approvals perf") && !table.contains("★ Approval workflow"), "{table}");
    for _ in 0..2 {
        assert!(env.ok(&["unfavorite", "1111"]).starts_with("not a favorite 1111"));
    }
    assert!(!favorite(&["search", "approval", "--json"]));
    assert!(stderr(&env.run(&["favorite", "nope"])).contains("no session matching"));
    assert!(env.ok(&["search", "zzzqqq"]).contains("no matches"));

    let bad = env.run(&["search", "x", "-s", "everything"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(env.ok(&["index", "--rebuild"]).starts_with("scanned 3 files, parsed 3"));
}

#[test]
fn show_prints_only_the_human_conversation() {
    let env = Env::new();
    env.ok(&["index"]);
    let out = env.ok(&["show", "1111"]);
    assert!(out.starts_with("Approvals perf"), "{out}");
    assert!(out.contains("USER") && out.contains("CLAUDE") && out.contains("N+1 problem"));
    for marker in ["TOOLSECRET", "REASONINGSECRET", "SYSTEMSECRET", "HOOKSECRET", "SIDECHAINSECRET", "\x1b"] {
        assert!(!out.contains(marker), "{marker}");
    }
    let json: Value = serde_json::from_str(&env.ok(&["show", "1111", "--json"])).unwrap();
    assert_eq!(json["session"]["title"], "Approvals perf");
    let messages = json["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "user");
    assert!(messages.iter().any(|m| m["text"].as_str().unwrap().contains("N+1 problem")));
    assert!(!json.to_string().contains("TOOLSECRET"));
    let missing = env.run(&["show", "nope"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("no session matching"));
    assert!(stderr(&env.run(&["show", ""])).contains("ambiguous"));
}

#[test]
fn config_init_validate_and_report() {
    let env = Env::new();
    let fresh = env.path("fresh/config.toml");
    let init = |force: bool| {
        let mut args = vec!["config", "--init"];
        if force {
            args.push("--force");
        }
        env.command(&args).env("HUMAN_HISTORY_CONFIG", &fresh).output().unwrap()
    };
    assert!(init(false).status.success());
    assert!(std::fs::read_to_string(&fresh).unwrap().contains("[remembered]"));
    let again = init(false);
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr(&again).contains("already exists"));
    assert!(init(true).status.success());

    let out = env.ok(&["config"]);
    assert!(out.contains("(found)") && out.contains("index.sqlite3"));
    let json: Value = serde_json::from_str(&out[out.find('{').unwrap()..]).unwrap();
    assert_eq!(json["search"]["limit"], 200);
    assert_eq!(json["paths"]["opencode"], serde_json::json!([]));

    std::fs::write(env.path("config.toml"), "[search]\nlimit = 3\n[ui]\nnope = 1\n").unwrap();
    for args in [&["config"][..], &["index"], &["search", "x"]] {
        let bad = env.run(args);
        assert_eq!(bad.status.code(), Some(2), "{args:?}");
        assert!(stderr(&bad).contains("invalid configuration"), "{}", stderr(&bad));
    }
}

#[test]
fn invalid_filter_from_herdr_is_rejected_before_the_tui_starts() {
    let env = Env::new();
    let out = env.command(&["tui"]).env("HH_FILTER", "everywhere").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("invalid filter"));
}

#[test]
fn resume_last_runs_the_agent_in_the_sessions_own_directory() {
    let env = Env::new();
    let project = env.path("project");
    let other = env.path("other");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    std::fs::create_dir(&other).unwrap();
    env.session("older-here", &project.join("sub"), "2026-10-01T10:00:00Z", "older");
    env.session("latest-here", &project, "2026-10-02T10:00:00Z", "latest");
    env.session("elsewhere", &other, "2026-10-03T10:00:00Z", "newest but another project");
    env.script("claude", r#"{ pwd; echo "$@"; } >> "$LOG""#);

    let out = env.command(&["resume-last"]).env("HH_CWD", &project).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let real = std::fs::canonicalize(&project).unwrap();
    assert_eq!(env.calls(), [real.to_string_lossy().as_ref(), "--resume latest-here"]);

    let none = env.command(&["resume-last"]).env("HH_CWD", env.path("bin")).output().unwrap();
    assert_eq!(none.status.code(), Some(1));
    assert!(stderr(&none).contains("no sessions recorded"));
}

/// A fake herdr: logs every call; `pane list` answers with $PANES.
const HERDR: &str = r#"echo "$*" >> "$LOG"
case "$1 $2 $3" in
  "pane list "*) echo "{\"result\":{\"panes\":${PANES:-[]}}}" ;;
  "tab create "*) echo '{"result":{"root_pane":{"pane_id":"p9"}}}' ;;
  "plugin pane open") echo '{"result":{"plugin_pane":{"pane":{"pane_id":"hp1"}}}}' ;;
  *) echo '{}' ;;
esac"#;

#[test]
fn resume_last_inside_herdr_opens_a_tab_or_focuses_the_running_pane() {
    let env = Env::new();
    let project = env.path("my project");
    std::fs::create_dir(&project).unwrap();
    env.session("sess-1", &project, "2026-10-02T10:00:00Z", "Fix the it's-broken bug");
    env.script("claude", "exit 0");
    env.script("herdr", HERDR);
    let herdr = |panes: &str| {
        env.command(&["resume-last"])
            .env("HH_CWD", &project)
            .env("HERDR_ENV", "1")
            .env("HERDR_BIN_PATH", env.path("bin/herdr"))
            .env("HERDR_WORKSPACE_ID", "w1")
            .env("PANES", panes)
            .output()
            .unwrap()
    };

    let out = herdr("[]");
    assert!(out.status.success(), "{}", stderr(&out));
    let real = std::fs::canonicalize(&project).unwrap();
    assert_eq!(
        env.calls(),
        [
            "pane list".to_string(),
            format!("tab create --cwd {} --label Fix the it's-broken bug --focus --workspace w1", real.display()),
            "pane run p9 claude --resume sess-1".to_string(),
        ]
    );

    std::fs::remove_file(env.path("calls.log")).unwrap();
    let running = r#"[{"pane_id":"p3","agent":"claude","agent_session":{"agent":"claude","value":"sess-1"}}]"#;
    assert!(herdr(running).status.success());
    assert_eq!(env.calls(), ["pane list", "agent focus p3"]);
}

#[test]
fn herdr_actions_open_and_toggle_the_history_pane() {
    let env = Env::new();
    env.script("herdr", HERDR);
    let action = |name: &str| {
        env.command(&["herdr-action", name])
            .env("HERDR_BIN_PATH", env.path("bin/herdr"))
            .env("HERDR_PLUGIN_STATE_DIR", env.path("state"))
            .env(
                "HERDR_PLUGIN_CONTEXT_JSON",
                r#"{"focused_pane_cwd":"/repo/x","workspace_id":"w1","focused_pane_id":"p1"}"#,
            )
            .output()
            .unwrap()
    };

    assert!(action("recent-here").status.success());
    assert_eq!(
        env.calls(),
        ["plugin pane open --plugin human-history --entrypoint browser --placement overlay --cwd /repo/x \
          --env HH_CWD=/repo/x --env HH_WORKSPACE=w1 --env HH_TARGET_PANE=p1 --env HH_FILTER=repository --focus"]
    );
    let pane_file = env.path("state/browser-pane");
    assert_eq!(std::fs::read_to_string(&pane_file).unwrap(), "hp1");

    // the same key again closes it
    assert!(action("search").status.success());
    assert_eq!(env.calls().last().unwrap(), "plugin pane close hp1");
    assert!(!pane_file.exists());

    assert!(action("refresh-index").status.success());
    assert!(env.calls().last().unwrap().starts_with("notification show human-history --body Indexed 3 changed files"));
    assert_eq!(action("bogus").status.code(), Some(2));
}

#[test]
fn mcp_server_speaks_json_rpc_over_stdio() {
    use std::io::Write;
    use std::process::Stdio;

    let env = Env::new();
    // A session whose log the agent deleted after it was indexed: the index keeps it, marked.
    env.session("9999", env.dir.path(), "2026-10-05T10:00:00Z", "Approval of the deleted log");
    env.ok(&["index"]);
    std::fs::remove_dir_all(env.path("claude").join("9999")).unwrap();
    let call = |id: u64, name: &str, arguments: Value| {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}})
            .to_string()
    };
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#.to_string(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#.to_string(),
        call(4, "search_sessions", serde_json::json!({"query": "approval"})),
        call(5, "search_sessions", serde_json::json!({"query": "aprvl wrkflw", "scope": "title"})),
        call(6, "read_session", serde_json::json!({"session_id": "1111", "limit": 1})),
        call(7, "read_session", serde_json::json!({"session_id": "1111", "role": "assistant"})),
        call(8, "set_favorite", serde_json::json!({"session_id": "1111", "favorite": true})),
        call(9, "search_sessions", serde_json::json!({"query": "approval", "favorites_only": true})),
        call(10, "read_session", serde_json::json!({"session_id": "nope"})),
        call(11, "no_such_tool", serde_json::json!({})),
        call(12, "search_sessions", serde_json::json!({"query": "x", "project_filter": "repository"})),
        r#"{"jsonrpc":"2.0","id":13,"method":"nope"}"#.to_string(),
        "this is not json".to_string(),
        call(15, "search_sessions", serde_json::json!({"query": "x", "scope": "everything"})),
        call(16, "query", serde_json::json!({"sql": "SELECT s.session_id, snippet(messages_fts, 0, '[', ']', '…', 8) \
            FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid JOIN sessions s ON s.key = m.session_key \
            WHERE messages_fts MATCH 'approv* OR zzzqqq' ORDER BY bm25(messages_fts)"})),
        call(17, "query", serde_json::json!({"sql": "SELECT key FROM sessions ORDER BY key", "limit": 2})),
        call(18, "query", serde_json::json!({"sql": "DELETE FROM favorites"})),
        call(19, "query", serde_json::json!({"sql": "WITH x AS (SELECT 1) DELETE FROM favorites"})),
        call(20, "query", serde_json::json!({"sql": "SELECT 1; DELETE FROM favorites"})),
        call(21, "query", serde_json::json!({"sql": "/* hi */ ATTACH ':memory:' AS x"})),
        call(22, "query", serde_json::json!({"sql": "-- count\nSELECT count(*) AS n, hex(zeroblob(1500)) AS long FROM favorites;"})),
        call(23, "query", serde_json::json!({"sql": "SELECT 1", "limit": 501})),
        call(24, "read_session", serde_json::json!({"session_id": "9999"})),
    ];
    let mut child = env.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{}\n", requests.join("\n")).as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let lines: Vec<Value> =
        String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).expect(l)).collect();
    assert_eq!(lines.len(), requests.len() - 1, "one response per request, none for the notification");
    let by_id = |id: u64| lines.iter().find(|l| l["id"] == id).unwrap_or_else(|| panic!("no response for {id}"));

    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "human-history");
    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["search_sessions", "read_session", "set_favorite", "query"]);
    assert_eq!(tools[3]["annotations"]["readOnlyHint"], true);
    assert_eq!(by_id(3)["result"], serde_json::json!({}));

    let sessions = &by_id(4)["result"]["structuredContent"]["sessions"];
    let removed: Vec<_> = sessions.as_array().unwrap().iter().map(|s| (s["session_id"].as_str().unwrap(), s["removed_at"].is_string())).collect();
    assert_eq!(removed.len(), 3, "{sessions}");
    assert!(removed.iter().all(|&(id, gone)| gone == (id == "9999")), "{removed:?}");
    let deleted = &by_id(24)["result"]["structuredContent"];
    assert!(deleted["session"]["removed_at"].is_string(), "{deleted}");
    assert_eq!(deleted["messages"][0]["text"], "Approval of the deleted log");
    let text: Value = serde_json::from_str(by_id(4)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text["sessions"], sessions);
    assert!(!sessions.to_string().contains("\\u0002"));
    assert_eq!(by_id(5)["result"]["structuredContent"]["sessions"][0]["title"], "Approval workflow");

    let page = &by_id(6)["result"]["structuredContent"];
    assert_eq!(page["session"]["title"], "Approvals perf");
    assert_eq!((page["messages"].as_array().unwrap().len(), &page["next_offset"]), (1, &Value::from(1)));
    assert_eq!(page["messages"][0]["index"], 0);
    let assistant = &by_id(7)["result"]["structuredContent"];
    assert!(assistant["messages"].as_array().unwrap().iter().all(|m| m["role"] == "assistant"));
    assert_eq!(assistant["total_messages"], assistant["messages"].as_array().unwrap().len());
    assert_eq!(assistant["next_offset"], Value::Null);

    assert_eq!(by_id(8)["result"]["structuredContent"]["favorite"], true);
    let favorites = by_id(9)["result"]["structuredContent"]["sessions"].as_array().unwrap();
    assert_eq!(favorites.len(), 1);
    assert_eq!(favorites[0]["title"], "Approvals perf");

    assert_eq!(by_id(10)["result"]["isError"], true);
    assert!(by_id(10)["result"]["content"][0]["text"].as_str().unwrap().contains("no session matching"));
    assert_eq!(by_id(11)["error"]["code"], -32602);
    for id in [12, 15] {
        let result = &by_id(id)["result"];
        assert_eq!(result["isError"], true);
        assert!(result["content"][0]["text"].as_str().unwrap().contains("invalid arguments"));
    }
    assert_eq!(by_id(13)["error"]["code"], -32601);
    let garbage = lines.iter().find(|l| l["id"].is_null()).unwrap();
    assert_eq!(garbage["error"]["code"], -32700);

    let hits = &by_id(16)["result"]["structuredContent"];
    assert_eq!(hits["columns"][0], "session_id");
    let rows = hits["rows"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|r| r[1].as_str().unwrap().to_lowercase().contains("[approv")), "{hits}");
    let capped = &by_id(17)["result"]["structuredContent"];
    assert_eq!((capped["rows"].as_array().unwrap().len(), &capped["truncated"]), (2, &Value::Bool(true)));
    for id in [18, 19, 20, 21] {
        let result = &by_id(id)["result"];
        assert_eq!(result["isError"], true, "{id}: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("only one read-only") || text.contains("Multiple statements"), "{id}: {text}");
    }
    let count = &by_id(22)["result"]["structuredContent"];
    assert_eq!((&count["rows"][0][0], &count["truncated"]), (&Value::from(1), &Value::Bool(false)), "the DELETEs did nothing");
    let long = count["rows"][0][1].as_str().unwrap();
    assert!(long.starts_with(&"0".repeat(2000)) && long.ends_with("… [cut, 3000 chars in all]"), "{long}");
    assert!(by_id(23)["result"]["content"][0]["text"].as_str().unwrap().contains("invalid arguments"));
}
