//! Tracks the status of CLI coding agents (e.g. Claude Code) running inside
//! agent panel terminals.
//!
//! Zed does not guess the agent state from terminal output. Instead, every
//! agent panel terminal gets two environment variables:
//!
//! - [`TERMINAL_ID_ENV_VAR`]: the id of the terminal in the agent panel.
//! - [`AGENT_CLI_ENV_VAR`]: the path of Zed's CLI binary.
//!
//! - [`SOCKET_ENV_VAR`]: the socket this Zed instance listens on for hooks.
//!
//! The agent's lifecycle hooks run `"$ZED_AGENT_CLI" --agent-hook`, which
//! forwards the hook's JSON payload to Zed over that socket.
//! [`TerminalAgentState::apply_hook_payload`] turns that payload into a
//! status transition.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use util::ResultExt as _;

pub const TERMINAL_ID_ENV_VAR: &str = "ZED_AGENT_TERMINAL_ID";
pub const AGENT_CLI_ENV_VAR: &str = "ZED_AGENT_CLI";
pub const SOCKET_ENV_VAR: &str = "ZED_AGENT_SOCKET";

/// The largest hook message Zed reads. Tool payloads can be big, but Zed only
/// needs a few small fields from them.
const MAX_HOOK_MESSAGE_LEN: u64 = 4 * 1024 * 1024;

/// The socket the agent hooks of this Zed instance write to. It lives in the
/// data directory, so instances with different data directories (e.g. a fork
/// started with `--user-data-dir`) never receive each other's events.
pub fn hook_socket_path() -> std::path::PathBuf {
    paths::data_dir().join(format!(
        "agent-hooks-{}.sock",
        *release_channel::RELEASE_CHANNEL_NAME
    ))
}

/// Set by the Codex hook command, so Zed knows which agent sent a hook.
/// Claude Code's hook command doesn't set it.
pub const AGENT_KIND_ENV_VAR: &str = "ZED_AGENT_KIND";

/// The CLI agent that reports through the hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TerminalAgentKind {
    ClaudeCode,
    Codex,
}

impl TerminalAgentKind {
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// An agent conversation that can be continued in a new shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSession {
    pub kind: TerminalAgentKind,
    pub session_id: String,
}

impl AgentSession {
    /// Returns `None` for ids that aren't safe to type into a shell.
    pub fn new(kind: TerminalAgentKind, session_id: &str) -> Option<Self> {
        let is_safe = !session_id.is_empty()
            && session_id.len() <= 128
            && session_id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character));
        is_safe.then(|| Self {
            kind,
            session_id: session_id.to_string(),
        })
    }

    pub fn resume_command(&self) -> String {
        match self.kind {
            TerminalAgentKind::ClaudeCode => format!("claude --resume {}", self.session_id),
            TerminalAgentKind::Codex => format!("codex resume {}", self.session_id),
        }
    }
}

/// A hook event received on the socket: the terminal id, the agent that sent
/// it and the raw payload.
pub struct HookMessage {
    pub terminal_id: String,
    pub agent_kind: TerminalAgentKind,
    pub payload: String,
}

fn parse_hook_message(message: &[u8]) -> Option<HookMessage> {
    let message = std::str::from_utf8(message).ok()?;
    let (header, payload) = message.split_once('\n')?;
    let mut header = header.split_whitespace();
    let terminal_id = header.next()?.to_string();
    let agent_kind = header
        .next()
        .and_then(TerminalAgentKind::from_key)
        .unwrap_or(TerminalAgentKind::ClaudeCode);
    Some(HookMessage {
        terminal_id,
        agent_kind,
        payload: payload.to_string(),
    })
}

/// Listens for agent hook messages and delivers them on the returned channel.
/// Returns `None` if the socket can't be created; agent status is then simply
/// not reported.
#[cfg(unix)]
pub fn listen_for_hook_messages(
    socket_path: &std::path::Path,
) -> Option<futures::channel::mpsc::UnboundedReceiver<HookMessage>> {
    use std::{io::Read as _, os::unix::net::UnixListener};

    // A socket file left behind by a crashed instance blocks `bind`.
    if std::os::unix::net::UnixStream::connect(socket_path).is_err() {
        std::fs::remove_file(socket_path).ok();
    }
    let listener = match UnixListener::bind(socket_path) {
        Ok(listener) => listener,
        Err(error) => {
            log::warn!(
                "failed to listen for agent hooks on {}: {error}",
                socket_path.display()
            );
            return None;
        }
    };
    let (tx, rx) = futures::channel::mpsc::unbounded();
    std::thread::Builder::new()
        .name("AgentHookListener".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .ok();
                let mut message = Vec::new();
                if stream
                    .take(MAX_HOOK_MESSAGE_LEN)
                    .read_to_end(&mut message)
                    .is_err()
                {
                    continue;
                }
                if let Some(message) = parse_hook_message(&message)
                    && tx.unbounded_send(message).is_err()
                {
                    break;
                }
            }
        })
        .log_err()?;
    Some(rx)
}

/// The status of the agent running in a terminal, as reported by its hooks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TerminalAgentStatus {
    /// No agent turn is in progress (or no agent has reported anything).
    #[default]
    Idle,
    /// The agent is working on a turn.
    Working,
    /// The agent is blocked on the user: a permission prompt or a question.
    WaitingForInput,
    /// The agent finished its turn.
    Done,
    /// The agent's turn ended with an error.
    Error,
}

impl TerminalAgentStatus {
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::WaitingForInput | Self::Done | Self::Error)
    }
}

/// The subset of a Claude Code hook payload that Zed cares about.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AgentHookPayload {
    #[serde(default)]
    pub hook_event_name: String,
    #[serde(default)]
    pub session_id: Option<String>,
    /// Present when the hook fires inside a subagent.
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub notification_type: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub error: Option<Value>,
    /// The conversation's transcript. `Some(None)` means the agent sent
    /// `null`: Codex does that for internal sessions (e.g. memory
    /// consolidation) that aren't the conversation in the terminal.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub transcript_path: Option<Option<String>>,
    /// Why a `SessionEnd` fired.
    #[serde(default)]
    pub reason: Option<String>,
    /// How a `SessionStart` started: `startup`, `resume`, `clear` or
    /// `compact`.
    #[serde(default)]
    pub source: Option<String>,
    /// Pairs a `PreToolUse` with its `PostToolUse`.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub tool_input: Option<Value>,
    /// The prompt of a `UserPromptSubmit`.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The agent's last message, on `Stop`.
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    /// Background work still running when a turn stops (Claude Code).
    #[serde(default)]
    pub background_tasks: Option<Vec<Value>>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl AgentHookPayload {
    /// Whether the event comes from an agent session that has no transcript,
    /// which never is the conversation the user is looking at.
    pub fn is_from_internal_session(&self) -> bool {
        matches!(self.transcript_path, Some(None))
    }

    pub fn parse(payload: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(payload)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalAgentState {
    pub status: TerminalAgentStatus,
    pub changed_at: DateTime<Utc>,
    /// A short, human readable reason for the current status, e.g. the
    /// permission prompt text.
    pub message: Option<String>,
    /// The top-level agent session that owns this terminal. Hooks from other
    /// sessions (e.g. a nested `claude -p` started by a tool call) are ignored
    /// while this session is busy.
    pub session_id: Option<String>,
    /// When the agent last reported anything, even without a status change.
    pub last_event_at: DateTime<Utc>,
    /// The conversation to continue after Zed restarts.
    pub resumable_session: Option<AgentSession>,
    /// Tool calls that started and haven't finished yet, oldest first.
    pub tools_in_flight: Vec<ToolCall>,
    /// Subagents and workflows still running after the turn stopped. The
    /// agent counts as working until they finish.
    pub background_tasks: usize,
    /// The user's last prompt, shortened for display.
    pub last_prompt: Option<String>,
    /// The agent's last message, shortened for display.
    pub last_reply: Option<String>,
    /// The finished turn ended with a question to the user.
    pub asked_question: bool,
    /// Waiting for a permission decision (as opposed to an answer), which
    /// can be given from the sidebar.
    pub awaiting_permission: bool,
    /// Advances with every change of the status or its message, so a
    /// decision about one state (e.g. "not now") doesn't carry over to the
    /// next request.
    pub generation: u64,
    /// Whether the terminal title showed a busy glyph during the current turn.
    saw_busy_title: bool,
}

/// A tool call in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: Option<String>,
    /// e.g. "Bash: cargo test -p agent_ui".
    pub label: String,
    pub started_at: DateTime<Utc>,
}

/// After this long a single tool call is called out as long-running.
pub const LONG_RUNNING_TOOL_AFTER: chrono::Duration = chrono::Duration::minutes(30);

/// How long display text from the agent (prompts, replies, tool input) may
/// get.
const MAX_DISPLAY_TEXT_LEN: usize = 200;

/// Collapses whitespace, drops markdown decoration and shortens `text` for
/// a tooltip or a one-line preview.
pub fn display_text(text: &str, max_len: usize) -> Option<String> {
    let mut output = String::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|character| matches!(character, '*' | '`' | '_' | '#' | '>'));
        if word.is_empty() {
            continue;
        }
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(word);
    }
    if output.is_empty() {
        return None;
    }
    if output.chars().count() > max_len {
        let mut shortened: String = output.chars().take(max_len.saturating_sub(1)).collect();
        // Cut at a word boundary when there is one.
        if let Some(last_space) = shortened.rfind(' ') {
            shortened.truncate(last_space);
        }
        shortened = shortened.trim_end().to_string();
        shortened.push('\u{2026}');
        return Some(shortened);
    }
    Some(output)
}

/// Shortens tool input (a command, a path) for display without changing
/// its characters: unlike prose, a command must read exactly as it runs.
fn tool_input_text(text: &str, max_len: usize) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first_line = lines.next()?;
    let more_lines = lines.count();
    let mut output: String = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if output.chars().count() > max_len {
        output = output.chars().take(max_len.saturating_sub(1)).collect();
        output.push('\u{2026}');
    }
    if more_lines > 0 {
        output.push_str(&format!(" (+{more_lines} more lines)"));
    }
    Some(output)
}

fn tool_label(tool_name: Option<&str>, tool_input: Option<&Value>) -> String {
    const MAX_DETAIL_LEN: usize = 80;
    let tool_name = tool_name.unwrap_or("Tool");
    let detail = tool_input.and_then(|input| {
        ["command", "file_path", "path", "pattern", "url", "description", "prompt"]
            .iter()
            .find_map(|key| input.get(*key).and_then(Value::as_str))
            .and_then(|detail| {
                // Paths are long; their file name says enough.
                if detail.starts_with('/') && !detail.contains(char::is_whitespace) {
                    Some(detail.rsplit('/').next().unwrap_or(detail).to_string())
                } else {
                    tool_input_text(detail, MAX_DETAIL_LEN)
                }
            })
    });
    match detail {
        Some(detail) => format!("{tool_name}: {detail}"),
        None => tool_name.to_string(),
    }
}

/// Counts background subagents and workflows that still run. Background
/// shells are left out: a dev server would keep the agent "working" forever.
fn running_background_tasks(tasks: Option<&Vec<Value>>) -> usize {
    tasks.map_or(0, |tasks| {
        tasks
            .iter()
            .filter(|task| {
                let status = task.get("status").and_then(Value::as_str);
                let kind = task.get("type").and_then(Value::as_str);
                matches!(status, Some("running") | Some("pending"))
                    && !matches!(kind, Some("shell") | Some("bash"))
            })
            .count()
    })
}

/// Tools whose prompt isn't a plain yes/no, so pressing Enter for the user
/// could pick an answer they didn't mean.
fn has_yes_no_prompt(tool_name: Option<&str>) -> bool {
    !matches!(tool_name, Some("AskUserQuestion") | Some("ExitPlanMode"))
}

/// Whether a reply ends by asking the user something.
fn ends_with_question(reply: &str) -> bool {
    reply
        .trim_end()
        .trim_end_matches(|character: char| matches!(character, '*' | '_' | '`' | ')' | '"'))
        .ends_with('?')
}

/// The glyph Claude Code puts in front of the terminal title while idle.
/// During a turn it animates a spinner there instead.
const CLAUDE_CODE_IDLE_TITLE_GLYPH: &str = "\u{2733}";

/// How long the agent may stay silent while working before the sidebar
/// flags it: a hung tool, a lost hook, or an interrupt we missed.
pub const STALLED_AFTER: chrono::Duration = chrono::Duration::minutes(5);

impl Default for TerminalAgentState {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            status: TerminalAgentStatus::Idle,
            changed_at: now,
            message: None,
            session_id: None,
            last_event_at: now,
            resumable_session: None,
            tools_in_flight: Vec::new(),
            background_tasks: 0,
            last_prompt: None,
            last_reply: None,
            asked_question: false,
            awaiting_permission: false,
            generation: 0,
            saw_busy_title: false,
        }
    }
}

impl TerminalAgentState {
    /// Applies a hook payload. Returns `true` if the status (or its message)
    /// changed.
    pub fn apply_hook_payload(&mut self, payload: &AgentHookPayload, now: DateTime<Utc>) -> bool {
        // Subagents report through the same hooks; their lifecycle must not
        // override the status of the main agent.
        if payload.agent_id.is_some() || payload.is_from_internal_session() {
            return false;
        }

        let is_busy = matches!(
            self.status,
            TerminalAgentStatus::Working | TerminalAgentStatus::WaitingForInput
        );
        let from_other_session = match (&self.session_id, &payload.session_id) {
            (Some(current), Some(incoming)) => current != incoming,
            _ => false,
        };
        if from_other_session {
            if is_busy {
                // A nested agent inherited this terminal's environment.
                return false;
            }
            self.session_id = payload.session_id.clone();
        } else if self.session_id.is_none() {
            self.session_id = payload.session_id.clone();
        }

        let mut awaiting_permission = false;
        let (status, message) = match payload.hook_event_name.as_str() {
            "UserPromptSubmit" => {
                if let Some(prompt) = payload.prompt.as_deref() {
                    self.last_prompt = display_text(prompt, MAX_DISPLAY_TEXT_LEN);
                }
                self.last_reply = None;
                self.asked_question = false;
                // A prompt queued during a turn doesn't stop running tools.
                if self.status != TerminalAgentStatus::Working {
                    self.tools_in_flight.clear();
                    self.background_tasks = 0;
                }
                (TerminalAgentStatus::Working, None)
            }
            "PreToolUse" if payload.tool_name.as_deref() == Some("AskUserQuestion") => (
                TerminalAgentStatus::WaitingForInput,
                Some("Asked you a question".to_string()),
            ),
            "PreToolUse" => {
                self.tools_in_flight.push(ToolCall {
                    id: payload.tool_use_id.clone(),
                    label: tool_label(payload.tool_name.as_deref(), payload.tool_input.as_ref()),
                    started_at: now,
                });
                (TerminalAgentStatus::Working, None)
            }
            "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => {
                self.finish_tool_call(payload);
                (TerminalAgentStatus::Working, None)
            }
            "PermissionRequest" if !has_yes_no_prompt(payload.tool_name.as_deref()) => (
                TerminalAgentStatus::WaitingForInput,
                Some(if payload.tool_name.as_deref() == Some("ExitPlanMode") {
                    "Waiting for you to review the plan".to_string()
                } else {
                    "Asked you a question".to_string()
                }),
            ),
            "PermissionRequest" => {
                awaiting_permission = true;
                (
                    TerminalAgentStatus::WaitingForInput,
                    Some(match &payload.tool_name {
                        Some(tool_name) => format!(
                            "Permission requested: {}",
                            tool_label(Some(tool_name), payload.tool_input.as_ref())
                        ),
                        None => "Permission requested".to_string(),
                    }),
                )
            }
            "Notification" => match payload.notification_type.as_deref() {
                Some("permission_prompt")
                | Some("elicitation_dialog")
                | Some("elicitation_url_dialog")
                | Some("agent_needs_input") => {
                    // `PermissionRequest` usually fires first; keep its more
                    // specific message.
                    if self.status == TerminalAgentStatus::WaitingForInput {
                        self.last_event_at = now;
                        return false;
                    }
                    awaiting_permission =
                        payload.notification_type.as_deref() == Some("permission_prompt");
                    (
                        TerminalAgentStatus::WaitingForInput,
                        payload.message.clone(),
                    )
                }
                _ => return false,
            },
            "Stop" => {
                self.tools_in_flight.clear();
                if let Some(reply) = payload.last_assistant_message.as_deref() {
                    self.last_reply = display_text(reply, MAX_DISPLAY_TEXT_LEN);
                    self.asked_question = ends_with_question(reply);
                }
                self.background_tasks = running_background_tasks(payload.background_tasks.as_ref());
                if self.background_tasks > 0 {
                    let tasks = if self.background_tasks == 1 {
                        "1 background task".to_string()
                    } else {
                        format!("{} background tasks", self.background_tasks)
                    };
                    (
                        TerminalAgentStatus::Working,
                        Some(format!("Turn ended, {tasks} still running")),
                    )
                } else {
                    (TerminalAgentStatus::Done, None)
                }
            }
            "StopFailure" => {
                self.tools_in_flight.clear();
                self.background_tasks = 0;
                (
                    TerminalAgentStatus::Error,
                    payload.error.as_ref().map(|error| match error {
                        Value::String(error) => error.clone(),
                        other => other.to_string(),
                    }),
                )
            }
            "SessionStart" | "SessionEnd" => {
                self.tools_in_flight.clear();
                self.background_tasks = 0;
                (TerminalAgentStatus::Idle, None)
            }
            _ => return false,
        };
        self.awaiting_permission = awaiting_permission;

        self.last_event_at = now;
        if self.status == status && self.message == message {
            return false;
        }
        if self.status != status {
            self.changed_at = now;
            self.saw_busy_title = false;
        }
        self.status = status;
        self.message = message;
        self.generation += 1;
        true
    }
}

impl TerminalAgentState {
    fn finish_tool_call(&mut self, payload: &AgentHookPayload) {
        let position = match payload.tool_use_id.as_deref() {
            Some(id) => self
                .tools_in_flight
                .iter()
                .position(|call| call.id.as_deref() == Some(id)),
            None => {
                let label = tool_label(payload.tool_name.as_deref(), payload.tool_input.as_ref());
                self.tools_in_flight
                    .iter()
                    .position(|call| call.label == label)
            }
        };
        if let Some(position) = position {
            self.tools_in_flight.remove(position);
        }
    }

    /// Ends a turn because the agent process is gone. Returns `true` if the
    /// status changed.
    pub fn mark_exited(&mut self, now: DateTime<Utc>) -> bool {
        if !matches!(
            self.status,
            TerminalAgentStatus::Working | TerminalAgentStatus::WaitingForInput
        ) {
            return false;
        }
        self.status = TerminalAgentStatus::Error;
        self.message = Some("The agent exited in the middle of a turn".to_string());
        self.changed_at = now;
        self.generation += 1;
        self.tools_in_flight.clear();
        self.background_tasks = 0;
        self.awaiting_permission = false;
        self.saw_busy_title = false;
        true
    }

    /// Changes whenever something shown about the agent changes, including
    /// what doesn't change its status (a tool starting or ending).
    pub fn display_key(&self) -> (usize, Option<String>, Option<String>, Option<String>, usize) {
        (
            self.tools_in_flight.len(),
            self.tools_in_flight.first().map(|call| call.label.clone()),
            self.last_prompt.clone(),
            self.last_reply.clone(),
            self.background_tasks,
        )
    }

    /// What the agent is doing right now, e.g. "Bash: cargo test · 8m".
    pub fn activity(&self, now: DateTime<Utc>) -> Option<String> {
        if self.status != TerminalAgentStatus::Working {
            return None;
        }
        let call = self.tools_in_flight.first()?;
        let minutes = (now - call.started_at).num_minutes();
        let mut activity = call.label.clone();
        if minutes > 0 {
            activity.push_str(&format!(" \u{00b7} {minutes}m"));
        }
        match self.tools_in_flight.len() {
            0 | 1 => {}
            2 => activity.push_str(", and 1 other tool"),
            count => activity.push_str(&format!(", and {} other tools", count - 1)),
        }
        if now - call.started_at > LONG_RUNNING_TOOL_AFTER {
            activity.push_str(", running for a long time");
        }
        Some(activity)
    }

    /// Remembers which conversation runs in the terminal, so it can be
    /// continued after a restart. Call after [`Self::apply_hook_payload`]:
    /// only the session that owns the terminal counts. Returns `true` if the
    /// remembered conversation changed.
    pub fn record_session(&mut self, kind: TerminalAgentKind, payload: &AgentHookPayload) -> bool {
        if payload.agent_id.is_some() {
            return false;
        }
        let Some(session_id) = payload.session_id.as_deref() else {
            return false;
        };
        if self.session_id.as_deref() != Some(session_id) {
            return false;
        }

        if payload.hook_event_name == "SessionEnd" {
            // Only a deliberate exit ends the conversation. Other reasons
            // include the terminal going away when Zed quits.
            let user_exited = matches!(
                payload.reason.as_deref(),
                Some("prompt_input_exit") | Some("logout")
            );
            let is_current = self
                .resumable_session
                .as_ref()
                .is_some_and(|session| session.session_id == session_id);
            if user_exited && is_current {
                self.resumable_session = None;
                return true;
            }
            return false;
        }

        if payload
            .transcript_path
            .as_ref()
            .and_then(|path| path.as_deref())
            .is_none_or(|path| path.is_empty())
        {
            return false;
        }
        // A new or cleared session has nothing to continue yet: until the
        // user sends it a prompt, the conversation before it stays the one
        // to resume. Starting `claude` just to open `/resume` is common.
        if payload.hook_event_name == "SessionStart" && payload.source.as_deref() != Some("resume")
        {
            return false;
        }
        let session = AgentSession::new(kind, session_id);
        if session.is_none() || self.resumable_session == session {
            return false;
        }
        self.resumable_session = session;
        true
    }
}

/// Claude Code hook events that Zed listens to.
pub const CLAUDE_CODE_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "PermissionDenied",
    "Notification",
    "Stop",
    "StopFailure",
    "SessionEnd",
];

/// The hook command. It does nothing outside of Zed's agent panel terminals,
/// never prints anything (so it can't make a hook decision) and never fails.
pub fn claude_code_hook_command() -> String {
    format!(
        r#"[ -n "${SOCKET_ENV_VAR}" ] && [ -x "${AGENT_CLI_ENV_VAR}" ] && "${AGENT_CLI_ENV_VAR}" --agent-hook >/dev/null 2>&1; exit 0"#
    )
}

/// Codex lifecycle events that Zed listens to.
pub const CODEX_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
];

/// The Codex hook command: the same as Claude Code's, but it tells Zed that
/// the hook came from Codex.
pub fn codex_hook_command() -> String {
    format!(
        r#"[ -n "${SOCKET_ENV_VAR}" ] && [ -x "${AGENT_CLI_ENV_VAR}" ] && {AGENT_KIND_ENV_VAR}=codex "${AGENT_CLI_ENV_VAR}" --agent-hook >/dev/null 2>&1; exit 0"#
    )
}

const CODEX_HOOKS_BLOCK_START: &str = "# >>> zeda agent status >>>";
const CODEX_HOOKS_BLOCK_END: &str = "# <<< zeda agent status <<<";

/// Adds Zed's hooks to the contents of a Codex `config.toml`.
///
/// Returns `None` when they are already installed. The file is only
/// appended to, so the user's comments and layout stay as they are. A config
/// that already has its own `hooks` is refused: adding tables next to them
/// could break it.
pub fn add_codex_hooks(config_toml: &str) -> anyhow::Result<Option<String>> {
    use anyhow::Context as _;

    if config_toml.contains(CODEX_HOOKS_BLOCK_START) || is_zed_hook_command(config_toml) {
        return Ok(None);
    }
    let config: toml::Table = toml::from_str(config_toml).context("Codex config is not valid TOML")?;
    if config.contains_key("hooks") {
        anyhow::bail!(
            "Codex config already defines `hooks`; add Zed's hooks there by hand (command: {})",
            codex_hook_command()
        );
    }

    let command = toml_basic_string(&codex_hook_command());
    let mut block = String::new();
    block.push_str(CODEX_HOOKS_BLOCK_START);
    block.push('\n');
    for event in CODEX_HOOK_EVENTS {
        block.push_str(&format!(
            "[[hooks.{event}]]\n[[hooks.{event}.hooks]]\ntype = \"command\"\ncommand = {command}\ntimeout = 10\n\n"
        ));
    }
    block.push_str(CODEX_HOOKS_BLOCK_END);
    block.push('\n');

    let mut output = config_toml.to_string();
    if !output.is_empty() {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push('\n');
    }
    output.push_str(&block);
    Ok(Some(output))
}

fn toml_basic_string(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                output.push_str(&format!("\\u{:04X}", character as u32))
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn is_zed_hook_command(command: &str) -> bool {
    command.contains(AGENT_CLI_ENV_VAR) && command.contains("--agent-hook")
}

/// Adds Zed's status hooks to the contents of a Claude Code `settings.json`.
///
/// Returns `None` when every hook is already installed. Existing hooks and
/// settings are kept as they are.
pub fn add_claude_code_hooks(settings_json: &str) -> anyhow::Result<Option<String>> {
    use anyhow::Context as _;

    let mut settings: Value = if settings_json.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(settings_json).context("Claude Code settings are not valid JSON")?
    };
    let settings_object = settings
        .as_object_mut()
        .context("Claude Code settings must be a JSON object")?;
    let hooks = settings_object
        .entry("hooks")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .context("`hooks` in Claude Code settings must be a JSON object")?;

    let command = claude_code_hook_command();
    let mut changed = false;
    for event in CLAUDE_CODE_HOOK_EVENTS {
        let matchers = hooks
            .entry(event.to_string())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .with_context(|| format!("`hooks.{event}` in Claude Code settings must be an array"))?;
        let already_installed = matchers.iter().any(|matcher| {
            matcher
                .get("hooks")
                .and_then(Value::as_array)
                .is_some_and(|hooks| {
                    hooks.iter().any(|hook| {
                        hook.get("command")
                            .and_then(Value::as_str)
                            .is_some_and(is_zed_hook_command)
                    })
                })
        });
        if already_installed {
            continue;
        }
        matchers.push(serde_json::json!({
            "hooks": [{ "type": "command", "command": command, "timeout": 10 }]
        }));
        changed = true;
    }

    if !changed {
        return Ok(None);
    }
    let mut output = serde_json::to_string_pretty(&settings)?;
    output.push('\n');
    Ok(Some(output))
}

impl TerminalAgentState {
    /// Tracks the terminal title's leading glyph. Returns `true` when the
    /// title went back to Claude Code's idle glyph during a turn, which is
    /// how an interrupted turn (Esc) looks: Claude Code fires no hook for it.
    pub fn observe_title_prefix(&mut self, prefix: Option<&str>) -> bool {
        // Between turns with background work, the title legitimately shows
        // the idle glyph.
        if self.status != TerminalAgentStatus::Working || self.background_tasks > 0 {
            return false;
        }
        let is_idle_glyph =
            prefix.is_some_and(|prefix| prefix.trim() == CLAUDE_CODE_IDLE_TITLE_GLYPH);
        if is_idle_glyph {
            self.saw_busy_title
        } else {
            if prefix.is_some() {
                self.saw_busy_title = true;
            }
            false
        }
    }

    /// Ends a turn that stopped without a `Stop` hook. Returns `true` if the
    /// status changed.
    pub fn mark_interrupted(&mut self, now: DateTime<Utc>) -> bool {
        if self.status != TerminalAgentStatus::Working {
            return false;
        }
        self.status = TerminalAgentStatus::Idle;
        self.message = None;
        self.changed_at = now;
        self.generation += 1;
        self.tools_in_flight.clear();
        self.saw_busy_title = false;
        true
    }

    /// Whether the agent is supposedly working but has been silent for long.
    /// A running tool (a long build or test run) isn't silence, unless it
    /// runs for so long that its end was probably never reported. Quiet
    /// background work counts as stalled too: it may have finished without
    /// a hook.
    pub fn is_stalled(&self, now: DateTime<Utc>) -> bool {
        let tool_running = self
            .tools_in_flight
            .first()
            .is_some_and(|call| now - call.started_at < LONG_RUNNING_TOOL_AFTER);
        self.status == TerminalAgentStatus::Working
            && !tool_running
            && now - self.last_event_at > STALLED_AFTER
    }
}

/// Finds the Claude Code conversation a terminal ran before Zed remembered
/// session ids, by the title Claude gave it: Claude puts that title in the
/// terminal title and writes it into the conversation's transcript, at
/// `<claude_dir>/projects/<working directory>/<session id>.jsonl`.
///
/// Reads files: call it off the main thread.
pub fn find_claude_session_by_title(
    claude_dir: &std::path::Path,
    working_directories: &[std::path::PathBuf],
    title: &str,
) -> Option<AgentSession> {
    use std::io::BufRead as _;

    let title = title.trim();
    if title.is_empty() {
        return None;
    }
    for working_directory in working_directories {
        let project_dir = claude_dir
            .join("projects")
            .join(claude_project_dir_name(working_directory));
        let Ok(entries) = std::fs::read_dir(&project_dir) else {
            continue;
        };
        let mut transcripts = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .filter_map(|entry| {
                let modified = entry.metadata().ok()?.modified().ok()?;
                Some((modified, entry.path()))
            })
            .collect::<Vec<_>>();
        // The newest conversation with this title is the one the terminal
        // showed last.
        transcripts.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        for (_, path) in transcripts {
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            let has_title = std::io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .any(|line| transcript_line_has_title(&line, title));
            if has_title
                && let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str())
                && let Some(session) = AgentSession::new(TerminalAgentKind::ClaudeCode, session_id)
            {
                return Some(session);
            }
        }
    }
    None
}

/// The title Claude Code gave a conversation (the last one, if it was
/// renamed), from its transcript in any project folder.
///
/// Reads files: call it off the main thread.
pub fn find_claude_session_title(
    claude_dir: &std::path::Path,
    session_id: &str,
) -> Option<String> {
    use std::io::BufRead as _;

    let file_name = format!("{session_id}.jsonl");
    let transcript = std::fs::read_dir(claude_dir.join("projects"))
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(&file_name))
        .find(|path| path.is_file())?;
    let file = std::fs::File::open(transcript).ok()?;
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| transcript_line_title(&line))
        .last()
}

/// Claude Code names a project's folder after its working directory, with
/// every character other than an ASCII letter or digit replaced by `-`.
fn claude_project_dir_name(working_directory: &std::path::Path) -> String {
    working_directory
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn transcript_line_has_title(line: &str, title: &str) -> bool {
    transcript_line_title(line).is_some_and(|entry_title| entry_title == title)
}

fn transcript_line_title(line: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct TitleEntry {
        #[serde(rename = "type")]
        kind: String,
        ai_title: Option<String>,
        custom_title: Option<String>,
    }

    // Cheap check first: most lines are long messages.
    if !line.contains("-title\"") {
        return None;
    }
    let entry = serde_json::from_str::<TitleEntry>(line).ok()?;
    let entry_title = match entry.kind.as_str() {
        "ai-title" => entry.ai_title,
        "custom-title" => entry.custom_title,
        _ => None,
    }?;
    let entry_title = entry_title.trim();
    (!entry_title.is_empty()).then(|| entry_title.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_interrupt_detection_from_title() {
        let mut state = TerminalAgentState::default();
        // Titles before the turn starts don't matter.
        assert!(!state.observe_title_prefix(Some("\u{2733}")));
        apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#,
        );
        // The idle glyph alone, without a spinner first, is not an interrupt.
        assert!(!state.observe_title_prefix(Some("\u{2733}")));
        assert!(!state.observe_title_prefix(Some("\u{2810}")));
        assert!(state.observe_title_prefix(Some("\u{2733}")));
        assert!(state.mark_interrupted(Utc::now()));
        assert_eq!(state.status, TerminalAgentStatus::Idle);
        assert!(!state.mark_interrupted(Utc::now()));
    }

    #[test]
    fn test_parse_hook_message() {
        let message = parse_hook_message(b"abc-123\n{\"hook_event_name\":\"Stop\"}").unwrap();
        assert_eq!(message.terminal_id, "abc-123");
        assert_eq!(message.payload, r#"{"hook_event_name":"Stop"}"#);
        assert!(parse_hook_message(b"no newline").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn test_parse_hook_message_with_agent_kind() {
        let message = parse_hook_message(b"terminal-1 codex\n{}").unwrap();
        assert_eq!(message.terminal_id, "terminal-1");
        assert_eq!(message.agent_kind, TerminalAgentKind::Codex);

        let message = parse_hook_message(b"terminal-1\n{}").unwrap();
        assert_eq!(message.agent_kind, TerminalAgentKind::ClaudeCode);
    }

    #[test]
    fn test_find_claude_session_by_title() {
        let claude_dir = tempfile::tempdir().unwrap();
        let working_directory = std::path::PathBuf::from("/Users/me/projects/my.app");
        let project_dir = claude_dir
            .path()
            .join("projects")
            .join("-Users-me-projects-my-app");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("11111111-aaaa.jsonl"),
            concat!(
                r#"{"type":"user","message":{"content":"Name it \"ai-title\" please"}}"#,
                "\n",
                r#"{"type":"ai-title","aiTitle":"Fix login","sessionId":"11111111-aaaa"}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            project_dir.join("22222222-bbbb.jsonl"),
            r#"{"type":"custom-title","customTitle":"Renamed one","sessionId":"22222222-bbbb"}"#,
        )
        .unwrap();

        let find = |title: &str| {
            find_claude_session_by_title(
                claude_dir.path(),
                &[std::path::PathBuf::from("/elsewhere"), working_directory.clone()],
                title,
            )
            .map(|session| session.session_id)
        };
        assert_eq!(find("Fix login").as_deref(), Some("11111111-aaaa"));
        assert_eq!(find("Renamed one").as_deref(), Some("22222222-bbbb"));
        assert_eq!(find("Fix"), None);
        assert_eq!(find(""), None);
    }

    fn record(state: &mut TerminalAgentState, kind: TerminalAgentKind, json: &str) -> bool {
        let payload = payload(json);
        state.apply_hook_payload(&payload, Utc::now());
        state.record_session(kind, &payload)
    }

    #[test]
    fn test_record_session_lifecycle() {
        let mut state = TerminalAgentState::default();
        let claude = TerminalAgentKind::ClaudeCode;
        assert!(
            !record(
                &mut state,
                claude,
                r#"{"hook_event_name":"SessionStart","source":"startup","session_id":"a","transcript_path":"/t/a.jsonl"}"#
            ),
            "a new session has nothing to resume yet"
        );
        assert!(record(
            &mut state,
            claude,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","transcript_path":"/t/a.jsonl"}"#
        ));
        assert_eq!(
            state.resumable_session,
            AgentSession::new(claude, "a"),
            "a session with a transcript can be resumed"
        );
        assert_eq!(
            state.resumable_session.as_ref().unwrap().resume_command(),
            "claude --resume a"
        );
        assert!(!record(
            &mut state,
            claude,
            r#"{"hook_event_name":"Stop","session_id":"a","transcript_path":"/t/a.jsonl"}"#
        ));

        // A nested agent started by a tool call doesn't take over.
        assert!(!record(
            &mut state,
            claude,
            r#"{"hook_event_name":"SessionStart","session_id":"nested","transcript_path":"/t/n.jsonl"}"#
        ));
        assert_eq!(state.resumable_session, AgentSession::new(claude, "a"));

        // Quitting Zed ends the session with another reason; it stays resumable.
        assert!(!record(
            &mut state,
            claude,
            r#"{"hook_event_name":"SessionEnd","session_id":"a","reason":"other"}"#
        ));
        assert!(state.resumable_session.is_some());

        assert!(record(
            &mut state,
            claude,
            r#"{"hook_event_name":"SessionEnd","session_id":"a","reason":"prompt_input_exit"}"#
        ));
        assert_eq!(state.resumable_session, None);
    }

    #[test]
    fn test_empty_session_keeps_the_previous_conversation() {
        let mut state = TerminalAgentState::default();
        let claude = TerminalAgentKind::ClaudeCode;
        record(
            &mut state,
            claude,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"old","transcript_path":"/t/old.jsonl"}"#,
        );
        record(
            &mut state,
            claude,
            r#"{"hook_event_name":"Stop","session_id":"old","transcript_path":"/t/old.jsonl"}"#,
        );
        // `/clear`, or a new `claude` only used to open `/resume`.
        assert!(!record(
            &mut state,
            claude,
            r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"new","transcript_path":"/t/new.jsonl"}"#
        ));
        assert_eq!(state.resumable_session, AgentSession::new(claude, "old"));
        // Resuming a conversation counts right away.
        assert!(record(
            &mut state,
            claude,
            r#"{"hook_event_name":"SessionStart","source":"resume","session_id":"other","transcript_path":"/t/other.jsonl"}"#
        ));
        assert_eq!(state.resumable_session, AgentSession::new(claude, "other"));
    }

    #[test]
    fn test_find_claude_session_title() {
        let claude_dir = tempfile::tempdir().unwrap();
        let project_dir = claude_dir.path().join("projects").join("-p");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("abc.jsonl"),
            concat!(
                r#"{"type":"ai-title","aiTitle":"First","sessionId":"abc"}"#,
                "\n",
                r#"{"type":"user","message":"hi"}"#,
                "\n",
                r#"{"type":"custom-title","customTitle":"Renamed","sessionId":"abc"}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(
            find_claude_session_title(claude_dir.path(), "abc").as_deref(),
            Some("Renamed")
        );
        assert_eq!(find_claude_session_title(claude_dir.path(), "missing"), None);
    }

    #[test]
    fn test_record_session_skips_codex_sessions_without_a_transcript() {
        let mut state = TerminalAgentState::default();
        let codex = TerminalAgentKind::Codex;
        assert!(!record(
            &mut state,
            codex,
            r#"{"hook_event_name":"SessionStart","session_id":"memory","transcript_path":null}"#
        ));
        assert_eq!(state.resumable_session, None);

        let mut state = TerminalAgentState::default();
        assert!(record(
            &mut state,
            codex,
            r#"{"hook_event_name":"SessionStart","source":"resume","session_id":"0199a213-81c0","transcript_path":"/c/rollout.jsonl"}"#
        ));
        assert_eq!(
            state.resumable_session.as_ref().unwrap().resume_command(),
            "codex resume 0199a213-81c0"
        );
    }

    #[test]
    fn test_internal_codex_session_does_not_take_over() {
        let mut state = TerminalAgentState::default();
        let codex = TerminalAgentKind::Codex;
        record(
            &mut state,
            codex,
            r#"{"hook_event_name":"SessionStart","source":"resume","session_id":"main","transcript_path":"/c/r.jsonl"}"#,
        );
        record(
            &mut state,
            codex,
            r#"{"hook_event_name":"Stop","session_id":"main","transcript_path":"/c/r.jsonl"}"#,
        );
        assert_eq!(state.status, TerminalAgentStatus::Done);

        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"SessionStart","session_id":"memory","transcript_path":null}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Done);
        assert_eq!(state.session_id.as_deref(), Some("main"));
        assert_eq!(state.resumable_session, AgentSession::new(codex, "main"));
    }

    #[test]
    fn test_agent_session_rejects_unsafe_ids() {
        let claude = TerminalAgentKind::ClaudeCode;
        assert!(AgentSession::new(claude, "abc-123_DEF").is_some());
        assert!(AgentSession::new(claude, "").is_none());
        assert!(AgentSession::new(claude, "a; rm -rf ~").is_none());
        assert!(AgentSession::new(claude, "$(whoami)").is_none());
    }

    #[test]
    fn test_add_codex_hooks() {
        let existing = "model = \"gpt-5\"\n\n[projects.\"/tmp\"]\ntrust_level = \"trusted\"";
        let updated = add_codex_hooks(existing).unwrap().unwrap();
        assert!(updated.starts_with(existing), "the user's config is kept as is");

        let parsed: toml::Table = toml::from_str(&updated).unwrap();
        let hooks = parsed["hooks"].as_table().unwrap();
        for event in CODEX_HOOK_EVENTS {
            let command = hooks[*event][0]["hooks"][0]["command"].as_str().unwrap();
            assert_eq!(command, codex_hook_command());
        }
        assert!(codex_hook_command().contains("ZED_AGENT_KIND=codex"));

        assert_eq!(add_codex_hooks(&updated).unwrap(), None);
        assert!(add_codex_hooks("").unwrap().is_some());
        assert!(add_codex_hooks("not = [valid").is_err());
        assert!(
            add_codex_hooks("[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"x\"\n")
                .is_err(),
            "a config with its own hooks is left for a manual merge"
        );
    }

    #[test]
    fn test_background_tasks_keep_the_agent_working() {
        let mut state = TerminalAgentState::default();
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"a","background_tasks":[
                {"type":"subagent","status":"running"},
                {"type":"shell","status":"running"},
                {"type":"workflow","status":"completed"}
            ]}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);
        assert_eq!(state.background_tasks, 1, "shells and finished tasks don't count");
        assert_eq!(
            state.message.as_deref(),
            Some("Turn ended, 1 background task still running")
        );

        // The idle glyph between turns isn't an interrupt now.
        assert!(!state.observe_title_prefix(Some("\u{2802}")));
        assert!(!state.observe_title_prefix(Some("\u{2733}")));

        // Sitting at the prompt is normal while background work runs.
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"Notification","session_id":"a","notification_type":"idle_prompt"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);
        // If nothing reports for long, the row says the work may be over.
        assert!(state.is_stalled(state.last_event_at + chrono::Duration::minutes(6)));

        // The next turn's end reports what is left.
        apply(&mut state, r#"{"hook_event_name":"Stop","session_id":"a","background_tasks":[]}"#);
        assert_eq!(state.status, TerminalAgentStatus::Done);
        assert_eq!(state.background_tasks, 0);
    }

    #[test]
    fn test_tool_activity_and_stalls() {
        let mut state = TerminalAgentState::default();
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        apply(
            &mut state,
            r#"{"hook_event_name":"PreToolUse","session_id":"a","tool_name":"Bash","tool_use_id":"t1","tool_input":{"command":"cargo test -p agent_ui\necho done"}}"#,
        );
        apply(
            &mut state,
            r#"{"hook_event_name":"PreToolUse","session_id":"a","tool_name":"Read","tool_use_id":"t2","tool_input":{"file_path":"/Users/me/project/src/main.rs"}}"#,
        );
        let started = state.tools_in_flight[0].started_at;
        assert_eq!(
            state.activity(started).as_deref(),
            Some("Bash: cargo test -p agent_ui (+1 more lines), and 1 other tool")
        );
        let later = started + chrono::Duration::minutes(8);
        assert_eq!(
            state.activity(later).as_deref(),
            Some("Bash: cargo test -p agent_ui (+1 more lines) \u{00b7} 8m, and 1 other tool")
        );
        assert!(
            !state.is_stalled(later),
            "a running tool (a long build) isn't silence"
        );

        apply(
            &mut state,
            r#"{"hook_event_name":"PostToolUse","session_id":"a","tool_name":"Bash","tool_use_id":"t1"}"#,
        );
        assert!(
            state
                .activity(later)
                .is_some_and(|activity| activity.starts_with("Read: main.rs \u{00b7} "))
        );
        apply(
            &mut state,
            r#"{"hook_event_name":"PostToolUse","session_id":"a","tool_name":"Read","tool_use_id":"t2"}"#,
        );
        assert_eq!(state.activity(later), None);
        assert!(state.is_stalled(state.last_event_at + chrono::Duration::minutes(6)));
    }

    #[test]
    fn test_recap_and_questions() {
        let mut state = TerminalAgentState::default();
        apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"  fix the **flaky**\n sync test "}"#,
        );
        assert_eq!(state.last_prompt.as_deref(), Some("fix the flaky sync test"));
        apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"a","last_assistant_message":"Fixed it. Should I also update the docs?"}"#,
        );
        assert_eq!(state.status, TerminalAgentStatus::Done);
        assert!(state.asked_question);
        assert_eq!(
            state.last_reply.as_deref(),
            Some("Fixed it. Should I also update the docs?")
        );

        // A new turn starts a new exchange.
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"yes"}"#);
        assert!(!state.asked_question);
        assert_eq!(state.last_reply, None);
        apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"a","last_assistant_message":"Done."}"#,
        );
        assert!(!state.asked_question);
    }

    #[test]
    fn test_questions_and_permissions_are_told_apart() {
        let mut state = TerminalAgentState::default();
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        apply(
            &mut state,
            r#"{"hook_event_name":"PreToolUse","session_id":"a","tool_name":"AskUserQuestion","tool_use_id":"q"}"#,
        );
        assert_eq!(state.status, TerminalAgentStatus::WaitingForInput);
        assert!(!state.awaiting_permission, "a question needs an answer, not a yes/no");
        assert!(state.tools_in_flight.is_empty());

        apply(
            &mut state,
            r#"{"hook_event_name":"PostToolUse","session_id":"a","tool_name":"AskUserQuestion","tool_use_id":"q"}"#,
        );
        apply(
            &mut state,
            r#"{"hook_event_name":"PermissionRequest","session_id":"a","tool_name":"Bash","tool_input":{"command":"rm -rf target"}}"#,
        );
        assert_eq!(state.status, TerminalAgentStatus::WaitingForInput);
        assert!(state.awaiting_permission);
        assert_eq!(
            state.message.as_deref(),
            Some("Permission requested: Bash: rm -rf target")
        );
        assert_eq!(
            tool_label(
                Some("Bash"),
                Some(&serde_json::json!({"command": "cat x > /etc/hosts\nrm -rf ~"}))
            ),
            "Bash: cat x > /etc/hosts (+1 more lines)",
            "commands are shown exactly, including what follows the first line"
        );
        apply(
            &mut state,
            r#"{"hook_event_name":"PostToolUse","session_id":"a","tool_name":"Bash"}"#,
        );
        assert!(!state.awaiting_permission);
    }

    #[test]
    fn test_plan_and_question_prompts_are_not_yes_no() {
        let mut state = TerminalAgentState::default();
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        apply(
            &mut state,
            r#"{"hook_event_name":"PermissionRequest","session_id":"a","tool_name":"ExitPlanMode"}"#,
        );
        assert_eq!(state.status, TerminalAgentStatus::WaitingForInput);
        assert!(!state.awaiting_permission);

        // A queued prompt doesn't forget running tools.
        apply(
            &mut state,
            r#"{"hook_event_name":"PreToolUse","session_id":"a","tool_name":"Bash","tool_use_id":"t"}"#,
        );
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        assert_eq!(state.tools_in_flight.len(), 1);
    }

    #[test]
    fn test_mark_exited() {
        let mut state = TerminalAgentState::default();
        assert!(!state.mark_exited(Utc::now()), "an idle agent may exit");
        apply(&mut state, r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#);
        assert!(state.mark_exited(Utc::now()));
        assert_eq!(state.status, TerminalAgentStatus::Error);
    }

    #[test]
    fn test_display_text() {
        assert_eq!(display_text("  \n ", 10), None);
        assert_eq!(display_text("## Title\n\n`code`", 50).as_deref(), Some("Title code"));
        assert_eq!(
            display_text("one two three four", 10).as_deref(),
            Some("one two\u{2026}")
        );
    }

    #[test]
    fn test_hook_socket_round_trip() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("hooks.sock");
        let mut rx = listen_for_hook_messages(&socket_path).unwrap();
        let mut stream = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
        stream.write_all(b"term-1\n{}").unwrap();
        drop(stream);
        let message = futures::executor::block_on(futures::StreamExt::next(&mut rx)).unwrap();
        assert_eq!(message.terminal_id, "term-1");
        assert_eq!(message.payload, "{}");
    }

    #[test]
    fn test_add_claude_code_hooks() {
        let existing = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      { "hooks": [{ "type": "command", "command": "say done" }] }
    ]
  }
}"#;
        let updated = add_claude_code_hooks(existing).unwrap().unwrap();
        let value: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(value["model"], "opus");
        let stop = value["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "say done");
        assert!(is_zed_hook_command(
            stop[1]["hooks"][0]["command"].as_str().unwrap()
        ));
        for event in CLAUDE_CODE_HOOK_EVENTS {
            assert_eq!(value["hooks"][event].as_array().unwrap().len().min(1), 1);
        }

        // Installing twice is a no-op.
        assert_eq!(add_claude_code_hooks(&updated).unwrap(), None);
        // A missing or empty settings file gets created.
        assert!(add_claude_code_hooks("").unwrap().is_some());
        // Invalid settings are never overwritten.
        assert!(add_claude_code_hooks("{ not json").is_err());
    }

    fn payload(json: &str) -> AgentHookPayload {
        AgentHookPayload::parse(json).unwrap()
    }

    fn apply(state: &mut TerminalAgentState, json: &str) -> bool {
        state.apply_hook_payload(&payload(json), Utc::now())
    }

    #[test]
    fn test_main_lifecycle() {
        let mut state = TerminalAgentState::default();
        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);

        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"PreToolUse","session_id":"a","tool_name":"Bash"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);

        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"PermissionRequest","session_id":"a","tool_name":"Bash"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::WaitingForInput);
        assert_eq!(state.message.as_deref(), Some("Permission requested: Bash"));

        // The delayed notification must not replace the specific message.
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"Notification","session_id":"a","notification_type":"permission_prompt","message":"Claude needs your permission"}"#
        ));
        assert_eq!(state.message.as_deref(), Some("Permission requested: Bash"));

        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"PostToolUse","session_id":"a","tool_name":"Bash"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);
        assert_eq!(state.message, None);

        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"a"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Done);

        // The idle notification is not a new event worth surfacing.
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"Notification","session_id":"a","notification_type":"idle_prompt"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Done);

        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"SessionEnd","session_id":"a","reason":"prompt_input_exit"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Idle);
    }

    #[test]
    fn test_subagent_events_are_ignored() {
        let mut state = TerminalAgentState::default();
        apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#,
        );
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"a","agent_id":"sub-1"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);
    }

    #[test]
    fn test_nested_session_is_ignored_while_busy() {
        let mut state = TerminalAgentState::default();
        apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"parent"}"#,
        );
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"nested"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Working);
        assert_eq!(state.session_id.as_deref(), Some("parent"));

        // Once the parent is idle, a new session (e.g. after `/clear` or a
        // fresh `claude`) takes over the terminal.
        apply(
            &mut state,
            r#"{"hook_event_name":"Stop","session_id":"parent"}"#,
        );
        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"next"}"#
        ));
        assert_eq!(state.session_id.as_deref(), Some("next"));
        assert_eq!(state.status, TerminalAgentStatus::Working);
    }

    #[test]
    fn test_stop_failure_is_error() {
        let mut state = TerminalAgentState::default();
        apply(
            &mut state,
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"a"}"#,
        );
        assert!(apply(
            &mut state,
            r#"{"hook_event_name":"StopFailure","session_id":"a","error":"rate_limit"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Error);
        assert_eq!(state.message.as_deref(), Some("rate_limit"));
    }

    #[test]
    fn test_unknown_events_are_ignored() {
        let mut state = TerminalAgentState::default();
        assert!(!apply(
            &mut state,
            r#"{"hook_event_name":"PreCompact","session_id":"a"}"#
        ));
        assert_eq!(state.status, TerminalAgentStatus::Idle);
    }
}
