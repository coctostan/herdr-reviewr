//! Rex integration: the send, run through the `rex` CLI when reviewr runs in a Rex terminal.
//!
//! Rex (<https://www.superlogical.com/rex>) marks each of its terminals with `REX_BLOCK` and points
//! its CLI at the right server with `REX_SERVER`. Its session stands in for herdr's workspace, its
//! window (a tab in the app) for herdr's tab, and its terminal block for herdr's pane. An agent is
//! a terminal whose foreground program, or the program reporting its status through the Program
//! Status Protocol, is a known coding agent; its lifecycle state comes from that report.
//!
//! herdr wins when both are present: a herdr pane inside a Rex terminal carries
//! `HERDR_SOCKET_PATH`, and then this module stays out of the way.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use serde::Deserialize;

use super::{AgentPane, HerdrError, PaneEntry, PaneIds, PaneList, var, var_os};
use crate::logln;

/// The coding agents reviewr can send to, by program name or reported app.
const AGENTS: &[&str] = &[
    "aider",
    "amp",
    "claude",
    "codex",
    "copilot",
    "crush",
    "cursor-agent",
    "droid",
    "gemini",
    "goose",
    "grok",
    "hermes",
    "kilo",
    "omp",
    "opencode",
    "pi",
    "qwen",
];

/// The block kind of a Rex terminal.
const TERMINAL: &str = "com.superlogical.terminal";

/// Whether reviewr runs in a Rex terminal and not for herdr, which names a pane or a socket.
pub(super) fn active() -> bool {
    var("REX_BLOCK").is_some()
        && var("HERDR_PANE_ID").is_none()
        && var("HERDR_WORKSPACE_ID").is_none()
        && var_os("HERDR_SOCKET_PATH").is_none()
}

/// The `rex` CLI: the one beside the server that started this terminal, else `rex` on `PATH`.
fn rex_bin() -> PathBuf {
    var_os("REX_BIN_DIR")
        .map(|dir| PathBuf::from(dir).join("rex"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("rex"))
}

/// Run a `rex` subcommand: its stdout, or the classified failure, logged in full.
fn call(args: &[&str]) -> Result<String, HerdrError> {
    use crate::proc::RunError;
    let mut cmd = crate::proc::command(rex_bin());
    cmd.args(args);
    let deadline = Instant::now() + super::CALL_BOUND;
    match crate::proc::run_tree(cmd, || Instant::now() >= deadline) {
        Ok(stdout) => Ok(stdout),
        Err(RunError::Failed { stderr }) => {
            logln!("rex {args:?} failed: {}", stderr.trim());
            if stderr.contains("not found") {
                Err(HerdrError::PaneGone)
            } else {
                Err(HerdrError::Refused(None))
            }
        }
        Err(error) => {
            logln!("rex {args:?} could not run: {error:?}");
            Err(HerdrError::Unanswered)
        }
    }
}

/// `rex` JSON as `T`, else [`HerdrError::Unreadable`].
fn parse<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, HerdrError> {
    serde_json::from_str(json).map_err(|error| {
        logln!("rex answer unreadable: {error}");
        HerdrError::Unreadable
    })
}

/// The session this terminal belongs to, asked once.
fn session_id() -> Option<String> {
    static SESSION: OnceLock<Option<String>> = OnceLock::new();
    SESSION
        .get_or_init(|| {
            #[derive(Deserialize)]
            struct Inspect {
                session_id: String,
            }
            let block = var("REX_BLOCK")?;
            let json = call(&["block", "inspect", &block, "--json"]).ok()?;
            parse::<Inspect>(&json).ok().map(|inspect| inspect.session_id)
        })
        .clone()
}

/// This terminal's (session, block) ids, standing in for herdr's (workspace, pane).
pub(super) fn ids() -> PaneIds {
    PaneIds { workspace: session_id(), pane: var("REX_BLOCK") }
}

/// The config directory reviewr reads in Rex: `~/.config/reviewr`, when it exists.
pub(super) fn config_dir() -> Option<String> {
    let base = var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))?;
    let dir = base.join("reviewr");
    dir.is_dir().then(|| dir.to_string_lossy().into_owned())
}

#[derive(Deserialize)]
struct View {
    session_id: String,
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    #[serde(rename = "window_id")]
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(default)]
    blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "block_id")]
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    creator_name: Option<String>,
}

#[derive(Deserialize, Default)]
struct Process {
    #[serde(default)]
    foreground: Option<ProcessEntry>,
}

#[derive(Deserialize, Default)]
struct ProcessEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    argv0: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize, Default)]
struct Statuses {
    #[serde(default)]
    records: Vec<StatusRecord>,
}

#[derive(Deserialize)]
struct StatusRecord {
    state: String,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    effective_app: Option<String>,
}

/// One session read: its agents, its terminals, and its windows' labels.
pub(super) struct Snapshot {
    pub(super) agents: Vec<AgentPane>,
    pub(super) panes: PaneList,
    pub(super) tabs: HashMap<String, String>,
}

/// Read the session: every terminal, and what runs and reports in each.
pub(super) fn snapshot() -> Result<Snapshot, HerdrError> {
    let session = session_id().ok_or(HerdrError::Unanswered)?;
    let view: View = parse(&call(&["window", "ls", "-s", &session, "--json"])?)?;
    let mut tabs = HashMap::new();
    let mut terminals = Vec::new();
    for window in &view.windows {
        if let Some(label) = window.label.as_ref().filter(|label| !label.is_empty()) {
            tabs.insert(window.id.clone(), label.clone());
        }
        for block in window.layers.iter().flat_map(|layer| &layer.blocks) {
            if block.creator_name.as_deref().is_none_or(|creator| creator == TERMINAL) {
                terminals.push((window.id.as_str(), block));
            }
        }
    }
    // Each terminal costs two calls, so they run side by side.
    let read: Vec<(Process, Statuses)> = std::thread::scope(|scope| {
        let handles: Vec<_> = terminals
            .iter()
            .map(|(_, block)| {
                let id = block.id.as_str();
                scope.spawn(move || {
                    let process = call(&["block", "call", "-b", id, "process"])
                        .ok()
                        .and_then(|json| parse::<Process>(&json).ok())
                        .unwrap_or_default();
                    let statuses = call(&["block", "call", "-b", id, "program_status"])
                        .ok()
                        .and_then(|json| parse::<Statuses>(&json).ok())
                        .unwrap_or_default();
                    (process, statuses)
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().unwrap_or_default()).collect()
    });

    let mut agents = Vec::new();
    let mut panes = Vec::new();
    for ((window, block), (process, statuses)) in terminals.iter().zip(read) {
        let foreground = process.foreground.unwrap_or_default();
        let agent = agent_of(&foreground, &statuses.records);
        // A label the reviewer set names the row; Rex's default `shell` and a label that only
        // repeats the agent's name don't, so the row reads as the agent.
        let label = block.label.clone().filter(|label| {
            !label.is_empty() && label != "shell" && agent.as_deref() != Some(label.as_str())
        });
        panes.push(PaneEntry {
            pane_id: block.id.clone(),
            foreground_cwd: foreground.cwd.clone(),
            cwd: foreground.cwd.clone(),
            tab_id: Some((*window).to_owned()),
            label: label.clone(),
            agent: agent.clone(),
        });
        if let Some(agent) = agent {
            agents.push(AgentPane {
                agent_status: state_of(&statuses.records).to_owned(),
                pane_id: block.id.clone(),
                tab_id: (*window).to_owned(),
                workspace_id: view.session_id.clone(),
                cwd: foreground.cwd,
                name: label,
                agent: Some(agent),
                ..AgentPane::default()
            });
        }
    }
    Ok(Snapshot { agents, panes: PaneList { panes }, tabs })
}

/// The agent a terminal runs: a known program in the foreground, else a known reporting app.
fn agent_of(foreground: &ProcessEntry, records: &[StatusRecord]) -> Option<String> {
    let known = |name: &str| {
        let name = crate::proc::program_name(name);
        AGENTS.contains(&name).then(|| name.to_owned())
    };
    let running = [foreground.argv0.as_deref(), foreground.name.as_deref()];
    let reporting = records.iter().flat_map(|r| [r.effective_app.as_deref(), r.app.as_deref()]);
    running.into_iter().chain(reporting).flatten().find_map(known)
}

/// The herdr spelling of what the terminal's programs report: the most pressing state wins.
fn state_of(records: &[StatusRecord]) -> &'static str {
    let has = |state: &str| records.iter().any(|record| record.state == state);
    if has("blocked") {
        "blocked"
    } else if has("working") {
        "working"
    } else if has("done") {
        "done"
    } else if has("idle") || has("error") {
        "idle"
    } else {
        "unknown"
    }
}

/// Write `data` into terminal `pane` as if typed.
pub(super) fn write(pane: &str, data: &str) -> Result<(), HerdrError> {
    let args = serde_json::json!({ "data": data }).to_string();
    call(&["block", "call", "-b", pane, "write", &args]).map(drop)
}

/// Focus terminal `pane`, showing its window.
pub(super) fn focus(pane: &str) -> Result<(), HerdrError> {
    call(&["focus", pane]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::{ProcessEntry, StatusRecord, agent_of, state_of};

    fn record(state: &str, app: Option<&str>) -> StatusRecord {
        StatusRecord { state: state.into(), app: app.map(Into::into), effective_app: None }
    }

    #[test]
    fn an_agent_is_a_known_foreground_program_or_a_known_reporting_app() {
        let pi = ProcessEntry { name: Some("node".into()), argv0: Some("pi".into()), cwd: None };
        assert_eq!(agent_of(&pi, &[]).as_deref(), Some("pi"));
        let claude = ProcessEntry {
            name: Some("node".into()),
            argv0: Some("/opt/homebrew/bin/claude".into()),
            cwd: None,
        };
        assert_eq!(agent_of(&claude, &[]).as_deref(), Some("claude"));
        let shell =
            ProcessEntry { name: Some("zsh".into()), argv0: Some("-zsh".into()), cwd: None };
        assert_eq!(agent_of(&shell, &[]), None);
        assert_eq!(agent_of(&shell, &[record("working", Some("codex"))]).as_deref(), Some("codex"));
        assert_eq!(agent_of(&shell, &[record("working", Some("brew"))]), None);
    }

    #[test]
    fn the_most_pressing_reported_state_wins() {
        assert_eq!(state_of(&[]), "unknown");
        assert_eq!(state_of(&[record("idle", None)]), "idle");
        assert_eq!(state_of(&[record("error", None)]), "idle");
        assert_eq!(state_of(&[record("done", None), record("working", None)]), "working");
        assert_eq!(state_of(&[record("working", None), record("blocked", None)]), "blocked");
    }
}
