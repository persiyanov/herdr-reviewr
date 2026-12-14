//! herdr-core (`hc`) as the host, as in herdr-app: agents, their statuses and the send come from
//! `hc`, shaped like herdr's answers so the herdr paths pick the target and track turns.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::herdr::socket::Line;
use crate::herdr::{self, AgentSample, HerdrError, PaneIds, PaneList, SendError, SendTarget};
use crate::herdr_socket::{Connection, HerdrEvent, Msg, Session};
use crate::logln;
use crate::schedule::Backoff;
use crate::turn::{Status, TurnHost, TurnNews};

/// How long a list request may take.
const ANSWER: Duration = Duration::from_secs(5);
/// How long a send may take: hc types after ~3 s of quiet, and holds it while the user types there.
const SEND_WAIT: Duration = Duration::from_secs(8);
/// A follow that stayed up this long was healthy: its loss starts the backoff over.
const HEALTHY: Duration = Duration::from_mins(1);
/// herdr-app's labels on a terminal: its space (herdr's workspace) and its tab.
const SPACE: &str = "herdr.space";
const TAB: &str = "herdr.tab";

/// Whether reviewr runs in an hc terminal and not in a herdr pane.
pub fn hosted() -> bool {
    herdr::var("HERDR_PANE_ID").is_none() && herdr::var("HC_TERMINAL_ID").is_some()
}

/// This terminal's address, when hosted.
pub fn me() -> Option<String> {
    if hosted() { herdr::var("HC_TERMINAL_ID") } else { None }
}

/// One JSON-RPC request through `hc connect`, answered within `bound` or killed.
fn rpc(method: &str, params: &Value, bound: Duration) -> Result<Value, HerdrError> {
    let mut child = Command::new("hc")
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            logln!("hc connect could not run: {e}");
            HerdrError::Unanswered
        })?;
    let reply = exchange(&mut child, method, params, bound);
    let _ = child.kill();
    let _ = child.wait();
    let reply = reply?;
    if let Some(error) = reply.get("error") {
        logln!("hc {method} refused: {error}");
        let kind = error["data"]["kind"].as_str().map(str::to_string);
        return Err(match kind.as_deref() {
            Some("not_found" | "finished") => HerdrError::PaneGone,
            _ => HerdrError::Refused(kind),
        });
    }
    reply.get("result").cloned().ok_or(HerdrError::Unreadable)
}

/// Write the request and read lines until its answer, within `bound`.
fn exchange(
    child: &mut Child,
    method: &str,
    params: &Value,
    bound: Duration,
) -> Result<Value, HerdrError> {
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(HerdrError::Unanswered);
    };
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    writeln!(stdin, "{request}").map_err(|_| HerdrError::Unanswered)?;
    let (tx, rx) = mpsc::channel();
    // The kill after a timeout ends this read.
    thread::spawn(move || {
        let _stdin = stdin;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Value>(&line) {
                Ok(reply) if reply["id"] == 1 => {
                    let _ = tx.send(Ok(reply));
                    return;
                }
                Ok(_) => {}
                Err(_) => logln!("hc connect: unreadable line"),
            }
        }
        let _ = tx.send(Err(HerdrError::Unanswered));
    });
    rx.recv_timeout(bound).unwrap_or_else(|_| {
        logln!("hc {method} unanswered after {bound:?}");
        Err(HerdrError::Unanswered)
    })
}

/// Every terminal hc knows, by address.
fn terminals() -> Result<HashMap<String, Value>, HerdrError> {
    let list = rpc("terminal.list", &json!({}), ANSWER)?;
    Ok(by_address(&list["terminals"]))
}

fn by_address(list: &Value) -> HashMap<String, Value> {
    let list = list.as_array().map(Vec::as_slice).unwrap_or_default();
    list.iter().filter_map(|t| Some((t["address"].as_str()?.to_string(), t.clone()))).collect()
}

fn label<'a>(t: &'a Value, key: &str) -> &'a str {
    t["labels"][key].as_str().unwrap_or_default()
}

/// The workspace of terminal `me`: its herdr-app space, else the one unlabeled workspace.
fn workspace_of(ts: &HashMap<String, Value>, me: &str) -> String {
    ts.get(me).map(|t| label(t, SPACE)).unwrap_or_default().to_string()
}

/// A live terminal as a `herdr agent list` entry: an agent only while it reports a status.
fn agent_entry(t: &Value) -> Option<Value> {
    if t["state"] != "live" {
        return None;
    }
    // An `error` ends the turn as `done` does.
    let status = match t["status"]["state"].as_str() {
        Some("error") => "done",
        Some(state) => state,
        None => "unknown",
    };
    Some(json!({
        "agent": t["status"]["app"],
        "agent_status": status,
        "pane_id": t["address"],
        "tab_id": label(t, TAB),
        "workspace_id": label(t, SPACE),
        "cwd": t["foreground"]["cwd"].as_str().or(t["cwd"].as_str()),
        "name": t["title"],
        "display_agent": t["status"]["app"],
    }))
}

fn agent_entries(ts: &HashMap<String, Value>) -> Value {
    let mut entries: Vec<&Value> = ts.values().collect();
    // hc's own order: addresses are base-36 counters.
    entries.sort_by_key(|t| {
        let address = t["address"].as_str().unwrap_or_default();
        (address.len(), address.to_string())
    });
    Value::Array(entries.into_iter().filter_map(agent_entry).collect())
}

/// The send target among `ts`, by herdr's rule: herdr-app's space is the workspace.
fn target_in(ts: &HashMap<String, Value>, me: &str, choose: bool) -> Result<SendTarget, SendError> {
    let reply = json!({ "result": { "agents": agent_entries(ts) } }).to_string();
    let agents = herdr::parse_agents(&reply)?;
    let ws = workspace_of(ts, me);
    let picked = herdr::candidates(&agents, Some(&ws), Some(me));
    if picked.is_empty() {
        return Err(SendError::NoAgent);
    }
    let panes: Vec<Value> = ts
        .values()
        .map(|t| json!({ "pane_id": t["address"], "tab_id": label(t, TAB), "cwd": t["cwd"] }))
        .collect();
    let panes: Option<PaneList> = serde_json::from_value(json!({ "panes": panes })).ok();
    // A row's tab reads as herdr-app's `where` label, "space / tab".
    let tabs: HashMap<String, String> = ts
        .values()
        .filter(|t| !label(t, TAB).is_empty())
        .map(|t| (label(t, TAB).to_string(), label(t, "where").to_string()))
        .collect();
    Ok(herdr::target_among(&picked, &tabs, panes.as_ref(), Some(me), choose))
}

/// `Send`'s target, read fresh from hc.
pub fn send_target(choose: bool) -> Result<SendTarget, SendError> {
    let me = me().unwrap_or_default();
    target_in(&terminals()?, &me, choose)
}

/// Paste the review into the agent and submit it, as one message; hc refuses an agent at a prompt.
pub fn send_text(terminal: &str, text: &str) -> Result<(), SendError> {
    let params = json!({ "terminal": terminal, "text": text, "caller": me() });
    match rpc("terminal.send", &params, SEND_WAIT) {
        Ok(_) => Ok(()),
        // Killed unanswered, it may still have landed: the comments stay, a resend may repeat it.
        Err(HerdrError::Refused(Some(kind))) if kind == "blocked" => Err(SendError::AtPrompt),
        Err(e) => Err(e.into()),
    }
}

/// Show the agent in herdr-app, which owns focus; with bare hc there is nothing to focus.
pub fn focus(terminal: &str) -> Result<(), HerdrError> {
    if !crate::proc::on_path("herdr-app") {
        return Ok(());
    }
    let terminal = app_address(terminal, herdr::var("HC_SESSION").as_deref());
    let mut cmd = crate::proc::command("herdr-app");
    cmd.args(["do", "agent.focus", "--terminal", &terminal]);
    let deadline = Instant::now() + ANSWER;
    crate::proc::run_tree(cmd, || Instant::now() >= deadline).map(drop).map_err(|e| {
        logln!("herdr-app agent.focus {terminal} failed: {e:?}");
        match e {
            crate::proc::RunError::Failed { .. } => HerdrError::Refused(None),
            _ => HerdrError::Unanswered,
        }
    })
}

/// How herdr-app names `terminal`: one of another core session is `<session>/<address>`.
fn app_address(terminal: &str, session: Option<&str>) -> String {
    match session.filter(|s| *s != "default") {
        Some(session) if !terminal.contains('/') => format!("{session}/{terminal}"),
        _ => terminal.to_string(),
    }
}

/// Follow hc's events for this terminal's session and the turns of the agents in `repo`.
pub fn connect(
    me: String,
    repo: PathBuf,
    tx: crate::wake::Sender<HerdrEvent>,
) -> std::io::Result<Connection> {
    let (queue, rx) = mpsc::channel();
    let lines = queue.clone();
    let session = crate::git::lease_session(&repo);
    thread::Builder::new().name("hc".into()).spawn(move || {
        let _session = session;
        let mut follow = Follow {
            me,
            host: TurnHost::open(repo),
            terminals: HashMap::new(),
            members: Vec::new(),
            statuses: None,
            session: None,
            tx,
            rx,
            lines,
            tag: 0,
        };
        follow.run();
    })?;
    Ok(Connection::over(queue))
}

/// The child `hc events`, ended with its follow.
struct Events(Child);

impl Drop for Events {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Follow {
    me: String,
    host: TurnHost,
    terminals: HashMap<String, Value>,
    /// The member terminals, sorted.
    members: Vec<String>,
    /// The members' statuses last folded; `None` before the first.
    statuses: Option<Vec<Status>>,
    session: Option<Session>,
    tx: crate::wake::Sender<HerdrEvent>,
    rx: mpsc::Receiver<Msg>,
    lines: mpsc::Sender<Msg>,
    tag: u64,
}

impl Follow {
    /// Follow, and after each loss back off and follow again.
    fn run(&mut self) {
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            match self.follow() {
                Ok(()) => return,
                Err(reason) => {
                    logln!("hc events lost: {reason}");
                    self.host.gap();
                    self.statuses = None;
                    if self.tx.send(HerdrEvent::Lost).is_err() {
                        return;
                    }
                }
            }
            if started.elapsed() >= HEALTHY {
                backoff = Backoff::default();
            }
            let until = Instant::now() + backoff.next_wait();
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match self.rx.recv_timeout(left) {
                    Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Ok(Msg::News(news)) => self.news(news),
                    Ok(Msg::Line(..)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                }
            }
        }
    }

    /// One `hc events` stretch: `Ok` when reviewr stops, `Err` when the stream is lost.
    fn follow(&mut self) -> Result<(), String> {
        let mut child = Command::new("hc")
            .args(["events", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("hc events: {e}"))?;
        let stdout = child.stdout.take().ok_or("hc events: no stdout")?;
        let _events = Events(child);
        self.tag += 1;
        let (tag, queue) = (self.tag, self.lines.clone());
        thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                if queue.send(Msg::Line(tag, Line::Text(line), Instant::now())).is_err() {
                    return;
                }
            }
            let _ =
                queue.send(Msg::Line(tag, Line::Closed("hc events ended".into()), Instant::now()));
        });
        loop {
            match self.rx.recv() {
                Err(_) | Ok(Msg::Stop) => return Ok(()),
                Ok(Msg::News(news)) => self.news(news),
                Ok(Msg::Line(from, _, _)) if from != tag => {}
                Ok(Msg::Line(_, Line::Closed(reason), _)) => return Err(reason),
                Ok(Msg::Line(_, Line::Text(line), at)) => {
                    let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                        logln!("hc events: unreadable line");
                        continue;
                    };
                    self.line(&value, at)?;
                }
            }
        }
    }

    /// Fold one line: a snapshot, a fact change, or a loss notice.
    fn line(&mut self, value: &Value, at: Instant) -> Result<(), String> {
        if value["terminals"].is_array() {
            self.terminals = by_address(&value["terminals"]);
            self.refresh(at);
            return Ok(());
        }
        let params = &value["params"];
        match value["method"].as_str() {
            Some("event") => {}
            // Events were dropped: nobody saw what they held, and a fresh snapshot follows.
            Some("missed") => {
                self.host.gap();
                return Ok(());
            }
            _ => return Ok(()),
        }
        let terminal = params["terminal"].as_str().unwrap_or_default();
        match params["type"].as_str() {
            Some("status") if self.terminals.contains_key(terminal) => {
                self.terminals.get_mut(terminal).expect("checked")["status"] =
                    params["data"]["status"].clone();
                self.refresh(at);
            }
            // A terminal came, went or moved, or one unknown reported: read them all again.
            Some(
                "status" | "created" | "removed" | "finished" | "lost" | "restarted" | "labels",
            ) => {
                self.terminals = terminals().map_err(|e| format!("terminal.list: {e}"))?;
                self.refresh(at);
            }
            _ => {}
        }
        Ok(())
    }

    fn news(&mut self, news: TurnNews) {
        match news {
            TurnNews::Wrote(wrote) => {
                if self.host.on_worktree_change(&wrote) {
                    let _ = self.tx.send(HerdrEvent::Turn(self.host.status()));
                }
            }
            TurnNews::WatcherDown(down) => self.host.watcher_down(down),
        }
    }

    /// Report the session and fold the members' statuses, each only when it changed: a status
    /// message or another worktree's agent wakes nothing.
    fn refresh(&mut self, at: Instant) {
        let workspace = workspace_of(&self.terminals, &self.me);
        // hc knows no focus: the pane counts as on screen, as while herdr is lost.
        let me = self
            .terminals
            .contains_key(&self.me)
            .then(|| PaneIds { workspace: Some(workspace.clone()), pane: Some(self.me.clone()) });
        let session = Session { me, visible: true };
        if self.session.as_ref() != Some(&session) {
            self.session = Some(session.clone());
            let _ = self.tx.send(HerdrEvent::Session(session));
        }
        let entries = agent_entries(&self.terminals);
        let Some(sampled) = herdr::samples_of(&entries, Some(&self.me)) else { return };
        let agents: Vec<(&str, &AgentSample)> =
            sampled.agents.iter().map(|(pane, a)| (pane.as_str(), a)).collect();
        let Some(members) = self.host.members(&agents, &sampled.odd, Some(&workspace)) else {
            // A member's directory did not resolve: hold, and fold at the next change.
            self.host.gap();
            return;
        };
        let mut members: Vec<String> = members.into_iter().map(str::to_string).collect();
        members.sort();
        // A member first seen mid-turn may have written before anyone watched.
        if members.iter().any(|m| !self.members.contains(m)) {
            self.host.gap();
        }
        let status_of = |m: &String| agents.iter().find(|(p, _)| p == m).map(|(_, a)| a.status);
        let statuses: Vec<Status> = members.iter().filter_map(status_of).collect();
        if self.members == members && self.statuses.as_ref() == Some(&statuses) {
            return;
        }
        self.members = members;
        let report = self.host.observe_statuses(Some(&statuses), at);
        self.statuses = Some(statuses);
        let _ = self.tx.send(HerdrEvent::Turn(report));
    }
}

#[cfg(test)]
mod tests {
    use super::{SendTarget, agent_entry, app_address, by_address, target_in};
    use crate::herdr::SendError;
    use serde_json::{Value, json};

    fn terminal(address: &str, app: Option<&str>, space: &str, tab: &str) -> Value {
        json!({
            "address": address,
            "state": "live",
            "cwd": "/repo",
            "title": format!("{address} title"),
            "labels": { "herdr.space": space, "herdr.tab": tab, "where": format!("{space} / 1") },
            "status": app.map(|app| json!({ "app": app, "state": "idle" })),
        })
    }

    #[test]
    fn the_lone_agent_in_reviewrs_herdr_app_space_is_the_target() {
        let ts = by_address(&json!([
            terminal("t1", None, "sp1", "tb1"),
            terminal("t2", Some("claude-code"), "sp1", "tb1"),
            terminal("t3", Some("codex"), "sp2", "tb2"),
        ]));
        let Ok(SendTarget::One(agent)) = target_in(&ts, "t1", false) else { panic!() };
        assert_eq!(agent.pane_id, "t2");
        assert_eq!(agent.name, "t2 title");
    }

    #[test]
    fn an_error_ends_the_turn_as_done_and_a_finished_terminal_is_no_agent() {
        let mut t = terminal("t2", Some("claude-code"), "sp1", "tb1");
        t["status"]["state"] = json!("error");
        assert_eq!(agent_entry(&t).unwrap()["agent_status"], "done");
        t["state"] = json!("finished");
        assert_eq!(agent_entry(&t), None);
    }

    #[test]
    fn herdr_app_names_a_terminal_of_another_core_session_by_that_session() {
        assert_eq!(app_address("t15", Some("personal")), "personal/t15");
        assert_eq!(app_address("t15", None), "t15");
        assert_eq!(app_address("t15", Some("default")), "t15");
        assert_eq!(app_address("personal/t15", Some("personal")), "personal/t15");
    }

    #[test]
    fn a_terminal_reporting_no_status_is_no_agent() {
        let ts = by_address(&json!([
            terminal("t1", None, "sp1", "tb1"),
            terminal("t2", None, "sp1", "tb1"),
        ]));
        assert!(matches!(target_in(&ts, "t1", false), Err(SendError::NoAgent)));
    }

    #[test]
    fn two_agents_in_the_space_open_the_picker_with_their_where_label() {
        let ts = by_address(&json!([
            terminal("t1", None, "sp1", "tb1"),
            terminal("t2", Some("claude-code"), "sp1", "tb2"),
            terminal("t3", Some("codex"), "sp1", "tb3"),
        ]));
        let Ok(SendTarget::Many(rows)) = target_in(&ts, "t1", false) else { panic!() };
        let rows: Vec<(&str, &str)> =
            rows.iter().map(|r| (r.pane_id.as_str(), r.tab.as_str())).collect();
        assert_eq!(rows, [("t2", "sp1 / 1"), ("t3", "sp1 / 1")]);
    }
}
