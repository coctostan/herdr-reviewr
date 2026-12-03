//! The Rex connection: turn tracking from the member agents' statuses, followed through
//! `rex events` and reported on the herdr connection's [`HerdrEvent`] channel.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Connection, HerdrEvent, Msg, Session};
use crate::herdr::rex;
use crate::herdr::socket::Line;
use crate::herdr::{AgentSample, PaneIds};
use crate::logln;
use crate::schedule::Backoff;
use crate::turn::{Status, TurnHost, TurnNews, TurnReport, Wrote};

/// A stream that stayed up this long was healthy: its loss starts the backoff over.
const HEALTHY: Duration = Duration::from_mins(1);

/// The session events after which the session is read again.
const SESSION_EVENTS: &[&str] =
    &["block_created", "block_closed", "window_created", "window_closed", "session_view_changed"];

impl Connection {
    /// Follow the Rex session of terminal `block` through the `rex` CLI, tracking the turns of
    /// the agents working in `repo`, and report to `tx`.
    pub fn start_rex(
        block: String,
        repo: PathBuf,
        tx: crate::wake::Sender<HerdrEvent>,
    ) -> std::io::Result<Self> {
        let (me, rx) = mpsc::channel();
        let queue = me.clone();
        // Turn snapshots run git on `repo`, even after a switch let go of it.
        let session = crate::git::lease_session(&repo);
        std::thread::Builder::new().name("rex".into()).spawn(move || {
            let _session = session;
            let mut thread = Thread {
                block,
                host: TurnHost::open(repo),
                agents: HashMap::new(),
                members: Vec::new(),
                membership_retry: None,
                tx,
                rx,
                me: queue,
                tag: 0,
            };
            thread.run();
        })?;
        Ok(Self { tx: me })
    }
}

/// The `rex events` process for one connected stretch; dropping it ends the process.
struct Stream {
    child: Child,
    tag: u64,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum Outcome {
    Lost(String),
    /// Stopped, or the loop's receiver is gone: reviewr is exiting.
    Gone,
}

struct Thread {
    /// This terminal.
    block: String,
    host: TurnHost,
    /// Every agent terminal but this one, by block.
    agents: HashMap<String, AgentSample>,
    /// The member terminals, sorted.
    members: Vec<String>,
    /// When to resolve the members again, after a member's directory would not resolve.
    membership_retry: Option<(Instant, Backoff)>,
    tx: crate::wake::Sender<HerdrEvent>,
    rx: mpsc::Receiver<Msg>,
    /// Where the stream's reader queues its lines.
    me: mpsc::Sender<Msg>,
    tag: u64,
}

impl Thread {
    /// Connect, and after each loss back off and connect again.
    fn run(&mut self) {
        let mut backoff = Backoff::default();
        let mut wait = false;
        loop {
            if wait && self.wait_out(backoff.next_wait()) {
                return;
            }
            let started = Instant::now();
            match self.connected() {
                Outcome::Gone => return,
                Outcome::Lost(reason) => {
                    logln!("rex connection lost: {reason}");
                    self.host.gap();
                    self.agents.clear();
                    if self.tx.send(HerdrEvent::Lost).is_err() {
                        return;
                    }
                }
            }
            if started.elapsed() >= HEALTHY {
                backoff = Backoff::default();
            }
            wait = true;
        }
    }

    /// Let `wait` pass, still taking the watcher's news; whether the thread should stop.
    fn wait_out(&mut self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.rx.recv_timeout(left) {
                Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
                Ok(Msg::News(news)) => self.news(news),
                Ok(Msg::Line(..)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => return false,
            }
        }
    }

    fn news(&mut self, news: TurnNews) {
        match news {
            TurnNews::Wrote(wrote) => {
                if self.host.on_worktree_change(&wrote) {
                    self.report_turn(self.host.status());
                }
            }
            TurnNews::WatcherDown(down) => self.host.watcher_down(down),
        }
    }

    /// Start `rex events` for the session, its lines queued on this thread's channel.
    fn open_stream(&mut self, session: &str) -> Result<Stream, Outcome> {
        let mut child = Command::new(rex::rex_bin())
            .args(["events", "-s", session, "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Outcome::Lost(format!("rex events did not start: {e}")))?;
        let stdout = child.stdout.take().ok_or(Outcome::Lost("rex events has no stdout".into()))?;
        self.tag += 1;
        let tag = self.tag;
        let queue = self.me.clone();
        std::thread::Builder::new()
            .name("rex-events".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = Vec::new();
                let ended = loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) => break "rex events ended".to_owned(),
                        Ok(_) => {
                            if line.last() == Some(&b'\n') {
                                line.pop();
                            }
                            let text = Line::Text(std::mem::take(&mut line));
                            if queue.send(Msg::Line(tag, text, Instant::now())).is_err() {
                                return;
                            }
                        }
                        Err(e) => break e.to_string(),
                    }
                };
                let _ = queue.send(Msg::Line(tag, Line::Closed(ended), Instant::now()));
            })
            .map_err(|e| Outcome::Lost(e.to_string()))?;
        Ok(Stream { child, tag })
    }

    /// One connected stretch: start the stream, report the session, then follow events until
    /// something ends it.
    fn connected(&mut self) -> Outcome {
        let Some(session) = rex::session_id() else {
            return Outcome::Lost("this terminal's Rex session is unknown".into());
        };
        let stream = match self.open_stream(&session) {
            Ok(stream) => stream,
            Err(outcome) => return outcome,
        };
        if let Err(outcome) = self.read_and_report() {
            return outcome;
        }
        logln!("rex connected to {session}");
        loop {
            let first = match self.membership_retry.map(|(at, _)| at) {
                Some(at) => {
                    match self.rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(msg) => Some(msg),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Outcome::Gone,
                    }
                }
                None => match self.rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => return Outcome::Gone,
                },
            };
            // A retry deadline that passed asks for the session again.
            let mut session_changed = first.is_none();
            // What arrived together folds in order, and its writes are checked once.
            let mut burst: Vec<Msg> = first.into_iter().collect();
            burst.extend(std::iter::from_fn(|| self.rx.try_recv().ok()));
            let mut writes: Option<Wrote> = None;
            for msg in burst {
                if let Msg::News(TurnNews::Wrote(wrote)) = msg {
                    match writes.as_mut() {
                        Some(writes) => writes.absorb(wrote),
                        None => writes = Some(wrote),
                    }
                    continue;
                }
                if let Some(writes) = writes.take() {
                    self.news(TurnNews::Wrote(writes));
                }
                match msg {
                    Msg::Line(from, line, at) if from == stream.tag => match line {
                        Line::Text(text) => session_changed |= self.fold_line(&text, at),
                        Line::Closed(reason) => return Outcome::Lost(reason),
                    },
                    Msg::Line(..) => {}
                    Msg::News(news) => self.news(news),
                    Msg::Stop => return Outcome::Gone,
                }
            }
            if let Some(writes) = writes {
                self.news(TurnNews::Wrote(writes));
            }
            if session_changed && let Err(outcome) = self.read_and_report() {
                return outcome;
            }
        }
    }

    /// Fold one event line, arrived `at`; whether the session must be read again.
    fn fold_line(&mut self, line: &[u8], at: Instant) -> bool {
        let Ok(value) = serde_json::from_slice::<Value>(line) else { return false };
        let event = &value["payload"]["event"];
        let kind = event["type"].as_str().unwrap_or_default();
        if kind != "block_event" {
            return SESSION_EVENTS.contains(&kind);
        }
        let block_event = &event["payload"];
        let Some(block) = block_event["block_id"].as_str() else { return false };
        if block == self.block {
            return false;
        }
        let known = self.agents.contains_key(block);
        match block_event["name"].as_str().unwrap_or_default() {
            "program_status_changed" | "program_status_removed" => {
                if !known {
                    // A program that names an agent may have just started reporting.
                    return true;
                }
                if let Some(status) = rex::status_of(block) {
                    self.observe_status(block, status, at);
                }
                false
            }
            // An agent started or exited in the foreground.
            "process_changed" => {
                let foreground = &block_event["payload"]["foreground"];
                let names = ["argv0", "name", "path"].map(|key| foreground[key].as_str());
                known || names.into_iter().flatten().any(rex::is_agent)
            }
            "child_exited" => known,
            _ => false,
        }
    }

    /// Read the session, report it, and fold the agents' statuses.
    fn read_and_report(&mut self) -> Result<(), Outcome> {
        let snapshot = rex::snapshot().map_err(|e| Outcome::Lost(format!("session read: {e}")))?;
        // Always shown: several Rex apps, a Mac and a phone, can each show a different window.
        let session = Session { me: Some(PaneIds::from_env()), visible: true };
        self.tx.send(HerdrEvent::Session(session)).map_err(|_| Outcome::Gone)?;
        self.agents = snapshot.samples(&self.block).into_iter().collect();
        let panes: Vec<(&str, &AgentSample)> =
            self.agents.iter().map(|(block, sample)| (block.as_str(), sample)).collect();
        let Some(members) = self.host.members(&panes, &[], Some(&snapshot.session)) else {
            self.hold_membership();
            return Ok(());
        };
        let mut members: Vec<String> = members.into_iter().map(str::to_string).collect();
        members.sort();
        // A member first seen mid-turn may have written before anyone watched: a gap, like any.
        if members.iter().any(|block| !self.members.contains(block)) {
            self.host.gap();
        }
        self.members = members;
        self.membership_retry = None;
        self.fold(Instant::now());
        Ok(())
    }

    /// The members are unknown for now: a gap, retried on a backoff.
    fn hold_membership(&mut self) {
        self.host.gap();
        let mut backoff = self.membership_retry.map(|(_, b)| b).unwrap_or_default();
        self.membership_retry = Some((Instant::now() + backoff.next_wait(), backoff));
        let report = self.host.observe_statuses(None, Instant::now());
        self.report_turn(report);
    }

    /// One agent's status changed, heard `at`: fold the worktree's state again.
    fn observe_status(&mut self, block: &str, status: &str, at: Instant) {
        if let Some(sample) = self.agents.get_mut(block) {
            sample.status = Status::from_wire(status);
            self.fold(at);
        }
    }

    /// Fold the members' statuses, as they stood `at`, into turn tracking.
    fn fold(&mut self, at: Instant) {
        let statuses: Vec<Status> = self
            .members
            .iter()
            .filter_map(|block| self.agents.get(block))
            .map(|sample| sample.status)
            .collect();
        let report = self.host.observe_statuses(Some(&statuses), at);
        self.report_turn(report);
    }

    fn report_turn(&self, report: TurnReport) {
        let _ = self.tx.send(HerdrEvent::Turn(report));
    }
}
