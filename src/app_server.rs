use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::error::{NscError, Result};
use crate::terminal_result::{
    DebugEvent, ProgressPhase, parse_event_marker, parse_progress_marker,
};

pub const DEFAULT_REASONING_EFFORT: &str = "high";

#[derive(Debug, Clone)]
pub struct RunSliceRequest {
    pub worktree_path: PathBuf,
    pub slice_repo_relative_path: PathBuf,
    pub prompt_template: String,
}

#[derive(Debug)]
pub struct StartedRun {
    pub thread_id: String,
    pub updates: mpsc::UnboundedReceiver<RunUpdate>,
    pub completion: oneshot::Receiver<Result<TerminalRunOutcome>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunUpdate {
    Progress(ProgressPhase),
    Event(DebugEvent),
}

#[derive(Debug, Clone)]
pub enum TerminalRunOutcome {
    FinishedPromptOwned { terminal_message: String },
    AttentionNeeded { reason: String },
}

#[async_trait]
pub trait AppServerClient {
    async fn start_run(&self, request: RunSliceRequest) -> Result<StartedRun>;
}

#[derive(Debug, Clone)]
pub struct CodexAppServerClient {
    codex_bin: String,
}

impl Default for CodexAppServerClient {
    fn default() -> Self {
        Self {
            codex_bin: "codex".to_string(),
        }
    }
}

#[async_trait]
impl AppServerClient for CodexAppServerClient {
    async fn start_run(&self, request: RunSliceRequest) -> Result<StartedRun> {
        let mut session =
            Session::start(self.codex_bin.clone(), request.worktree_path.clone()).await?;
        await_startup("initialize", session.initialize()).await?;
        let thread_id = await_startup("thread/start", session.start_thread()).await?;

        let (updates_tx, updates_rx) = mpsc::unbounded_channel();
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            // Return the thread to the supervisor before waiting for turn/start. Its ID is
            // needed for recovery even if the server never acknowledges the turn.
            tokio::select! {
                biased;
                _ = tx.closed() => {}
                result = async {
                    let turn_id = await_startup("turn/start", session.start_turn(build_prompt_text(&request))).await?;
                    session.wait_for_terminal_outcome(turn_id, updates_tx).await
                } => { let _ = tx.send(result); }
            }
        });

        Ok(StartedRun {
            thread_id,
            updates: updates_rx,
            completion: rx,
        })
    }
}

fn build_prompt_text(request: &RunSliceRequest) -> String {
    format!(
        "{template}\n{slice_path}\n\nRead that exact slice file before acting.\nTreat it as immutable for this run.\n",
        template = request.prompt_template.trim_end(),
        slice_path = request.slice_repo_relative_path.display(),
    )
}

fn thread_start_params(cwd: String) -> Value {
    json!({
        "approvalPolicy": "never",
        "cwd": cwd,
        "ephemeral": false,
        "serviceName": "Night Shift Coordinator",
    })
}

fn turn_start_params(cwd: String, thread_id: String, prompt_text: String) -> Value {
    json!({
        "approvalPolicy": "never",
        "cwd": cwd,
        "effort": DEFAULT_REASONING_EFFORT,
        "input": [
            {
                "type": "text",
                "text": prompt_text,
            }
        ],
        "threadId": thread_id,
    })
}

fn app_server_launch_args() -> [&'static str; 2] {
    ["app-server", "--listen=stdio://"]
}

const MAX_RUN_DURATION: Duration = Duration::from_secs(8 * 60 * 60);
#[cfg(not(test))]
const MAX_PROTOCOL_SILENCE_DURATION: Duration = Duration::from_secs(15 * 60);
#[cfg(test)]
const MAX_PROTOCOL_SILENCE_DURATION: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const STARTUP_STAGE_TIMEOUT: Duration = MAX_PROTOCOL_SILENCE_DURATION;
#[cfg(test)]
const STARTUP_STAGE_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound the entire stage, including writing to a server that has stopped reading.
async fn await_startup<T>(stage: &str, operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(STARTUP_STAGE_TIMEOUT, operation)
        .await
        .map_err(|_| {
            NscError::AppServer(format!(
                "{stage} timed out after {}",
                format_duration_for_operator(STARTUP_STAGE_TIMEOUT)
            ))
        })?
}

struct Session {
    child: Child,
    stdin: tokio::process::ChildStdin,
    stdout_events: mpsc::Receiver<Value>,
    stderr_diagnostic: Arc<Mutex<String>>,
    next_request_id: i64,
    responses: HashMap<i64, Value>,
    notifications: VecDeque<Value>,
    cwd: String,
    thread_id: Option<String>,
}

impl Session {
    async fn start(codex_bin: String, worktree_path: PathBuf) -> Result<Self> {
        let mut child = Command::new(codex_bin)
            .kill_on_drop(true)
            .args(app_server_launch_args())
            .current_dir(&worktree_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| {
                NscError::AppServer(format!("failed to start codex app-server: {err}"))
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            NscError::AppServer("codex app-server missing stdin pipe".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            NscError::AppServer("codex app-server missing stdout pipe".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            NscError::AppServer("codex app-server missing stderr pipe".to_string())
        })?;

        let (tx, rx) = mpsc::channel(32);
        let stderr_diagnostic = Arc::new(Mutex::new(String::new()));
        spawn_stdout_reader(stdout, tx);
        spawn_stderr_reader(stderr, Arc::clone(&stderr_diagnostic));

        Ok(Self {
            child,
            stdin,
            stdout_events: rx,
            stderr_diagnostic,
            next_request_id: 1,
            responses: HashMap::new(),
            notifications: VecDeque::new(),
            cwd: worktree_path.display().to_string(),
            thread_id: None,
        })
    }

    async fn initialize(&mut self) -> Result<()> {
        let response = self
            .send_request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "Night Shift Coordinator",
                        "version": "1",
                    },
                    "capabilities": {
                        "experimentalApi": false,
                    },
                }),
            )
            .await?;
        if response
            .get("userAgent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            return Err(self.protocol_error("initialize response missing userAgent"));
        }
        self.send_notification("initialized", None).await
    }

    async fn start_thread(&mut self) -> Result<String> {
        let cwd = self.cwd_string()?;
        let response = self
            .send_request("thread/start", thread_start_params(cwd))
            .await?;
        let thread_id = response
            .get("thread")
            .and_then(Value::as_object)
            .and_then(|thread| thread.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| self.protocol_error("thread/start response missing thread.id"))?;
        let thread_id = thread_id.to_string();
        self.thread_id = Some(thread_id.clone());
        Ok(thread_id)
    }

    async fn start_turn(&mut self, prompt_text: String) -> Result<String> {
        let cwd = self.cwd_string()?;
        let thread_id = self
            .thread_id
            .clone()
            .ok_or_else(|| self.protocol_error("thread id unavailable before turn/start"))?;
        let response = self
            .send_request("turn/start", turn_start_params(cwd, thread_id, prompt_text))
            .await?;
        let turn_id = response
            .get("turn")
            .and_then(Value::as_object)
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| self.protocol_error("turn/start response missing turn.id"))?;
        Ok(turn_id.to_string())
    }

    async fn wait_for_terminal_outcome(
        mut self,
        turn_id: String,
        updates: mpsc::UnboundedSender<RunUpdate>,
    ) -> Result<TerminalRunOutcome> {
        let outcome = apply_run_timeout(
            MAX_RUN_DURATION,
            self.collect_terminal_outcome(&turn_id, updates),
        )
        .await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        outcome
    }

    async fn collect_terminal_outcome(
        &mut self,
        turn_id: &str,
        updates: mpsc::UnboundedSender<RunUpdate>,
    ) -> Result<TerminalRunOutcome> {
        let mut terminal = TerminalMessages::default();
        loop {
            let Some(notification) = apply_protocol_silence_timeout(
                MAX_PROTOCOL_SILENCE_DURATION,
                self.wait_for_notification(),
            )
            .await?
            else {
                return Ok(TerminalRunOutcome::AttentionNeeded {
                    reason: format!(
                        "codex app-server produced no protocol traffic for {}",
                        format_duration_for_operator(MAX_PROTOCOL_SILENCE_DURATION)
                    ),
                });
            };
            let method = notification
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            terminal.observe(&notification, turn_id);
            for update in extract_run_updates(&notification, turn_id) {
                let _ = updates.send(update);
            }
            if method == "turn/completed" {
                let completed_turn = notification
                    .get("params")
                    .and_then(Value::as_object)
                    .and_then(|params| params.get("turn"))
                    .and_then(Value::as_object)
                    .ok_or_else(|| self.protocol_error("turn/completed missing params.turn"))?;
                let completed_turn_id = completed_turn
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if completed_turn_id != turn_id {
                    continue;
                }
                let status = completed_turn
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                if status != "completed" {
                    let mut reason = format!("codex app-server turn finished with status {status}");
                    if let Some(message) = completed_turn
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .filter(|message| !message.is_empty())
                    {
                        reason.push_str(": ");
                        reason.push_str(message);
                    }
                    break Ok(TerminalRunOutcome::AttentionNeeded { reason });
                }
                let terminal_message = terminal
                    .finish()
                    .or_else(|| final_turn_item_text(completed_turn.get("items")?))
                    .ok_or_else(|| {
                        self.protocol_error(
                            "codex app-server completed turn without terminal message content",
                        )
                    })?;
                return Ok(TerminalRunOutcome::FinishedPromptOwned { terminal_message });
            }
        }
    }

    async fn send_request(&mut self, method: &str, params: Value) -> Result<Value> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.send_message(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        }))
        .await?;

        loop {
            if let Some(response) = self.responses.remove(&request_id) {
                if let Some(error) = response.get("error") {
                    return Err(NscError::AppServer(format!(
                        "{method} returned error: {}",
                        error
                    )));
                }
                return response.get("result").cloned().ok_or_else(|| {
                    self.protocol_error(&format!("{method} response missing result"))
                });
            }

            let payload = self.recv_payload().await?;
            if is_server_request(&payload) {
                return Err(self.protocol_error("server-initiated requests are not supported"));
            }
            if let Some(id) = payload.get("id").and_then(Value::as_i64) {
                self.responses.insert(id, payload);
            } else if payload.get("method").is_some() {
                // A notification can race the turn/start response. Only these
                // events carry data the supervisor needs once it knows the turn ID.
                if method == "turn/start" && is_early_turn_event(&payload) {
                    self.notifications.push_back(payload);
                }
            } else {
                return Err(self.protocol_error("malformed JSON-RPC payload"));
            }
        }
    }

    async fn send_notification(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(params) = params {
            payload["params"] = params;
        }
        self.send_message(payload).await
    }

    async fn send_message(&mut self, payload: Value) -> Result<()> {
        let encoded = serde_json::to_string(&payload)? + "\n";
        self.stdin.write_all(encoded.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn wait_for_notification(&mut self) -> Result<Value> {
        loop {
            if let Some(notification) = self.notifications.pop_front() {
                return Ok(notification);
            }
            let payload = self.recv_payload().await?;
            if is_server_request(&payload) {
                return Err(self.protocol_error("server-initiated requests are not supported"));
            }
            if let Some(id) = payload.get("id").and_then(Value::as_i64) {
                self.responses.insert(id, payload);
                continue;
            }
            if payload.get("method").is_some() {
                return Ok(payload);
            }
            return Err(self.protocol_error("malformed JSON-RPC payload"));
        }
    }

    async fn recv_payload(&mut self) -> Result<Value> {
        match self.stdout_events.recv().await {
            Some(payload) => Ok(payload),
            None => {
                let stderr = self.stderr_diagnostic.lock().await.clone();
                if let Some(status) = self.child.try_wait()? {
                    return Err(NscError::AppServer(format!(
                        "codex app-server exited with code {:?}: {}",
                        status.code(),
                        stderr
                    )));
                }
                Err(NscError::ChannelClosed)
            }
        }
    }

    fn protocol_error(&self, message: &str) -> NscError {
        NscError::Protocol(message.to_string())
    }

    fn cwd_string(&self) -> Result<String> {
        Ok(self.cwd.clone())
    }
}

async fn apply_run_timeout<F>(duration: Duration, future: F) -> Result<TerminalRunOutcome>
where
    F: Future<Output = Result<TerminalRunOutcome>>,
{
    match tokio::time::timeout(duration, future).await {
        Ok(result) => result,
        Err(_) => Ok(TerminalRunOutcome::AttentionNeeded {
            reason: format!(
                "codex app-server run timed out after {} seconds",
                duration.as_secs()
            ),
        }),
    }
}

async fn apply_protocol_silence_timeout<F>(duration: Duration, future: F) -> Result<Option<Value>>
where
    F: Future<Output = Result<Value>>,
{
    match tokio::time::timeout(duration, future).await {
        Ok(result) => result.map(Some),
        Err(_) => Ok(None),
    }
}

fn format_duration_for_operator(duration: Duration) -> String {
    if duration.as_secs() > 0 {
        format!("{} seconds", duration.as_secs())
    } else {
        format!("{} milliseconds", duration.as_millis())
    }
}

fn spawn_stdout_reader(stdout: ChildStdout, sender: mpsc::Sender<Value>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(payload) = serde_json::from_str::<Value>(line)
                && sender.send(payload).await.is_err()
            {
                break;
            }
        }
    });
}

fn spawn_stderr_reader(stderr: ChildStderr, diagnostic: Arc<Mutex<String>>) {
    tokio::spawn(async move {
        // Only the first line is shown on exit. Keep draining stderr so a noisy
        // server cannot fill its pipe or grow the coordinator's memory.
        let mut reader = BufReader::new(stderr);
        let mut first_line = Vec::new();
        let _ = (&mut reader)
            .take(4096)
            .read_until(b'\n', &mut first_line)
            .await;
        *diagnostic.lock().await = String::from_utf8_lossy(&first_line)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
    });
}

fn is_server_request(payload: &Value) -> bool {
    payload.get("method").is_some()
        && payload.get("id").is_some()
        && payload.get("result").is_none()
        && payload.get("error").is_none()
}

fn is_early_turn_event(payload: &Value) -> bool {
    match payload.get("method").and_then(Value::as_str) {
        Some("turn/completed" | "task_complete" | "codex/event/task_complete") => true,
        Some("item/completed" | "codex/event/item_completed") => extract_item(payload)
            .is_some_and(|item| normalize_label(item.get("type")) == "agentmessage"),
        _ => false,
    }
}

/// Keep only the candidate answers. Some server versions emit more than one
/// representation of the same answer, so choose the highest priority source.
#[derive(Default)]
struct TerminalMessages {
    item_completed: String,
    wrapped_item_completed: String,
    task_complete: Option<String>,
}

impl TerminalMessages {
    fn observe(&mut self, notification: &Value, turn_id: &str) {
        if notification_turn_id(notification) != Some(turn_id) {
            return;
        }
        let method = notification.get("method").and_then(Value::as_str);
        match method {
            Some("item/completed" | "codex/event/item_completed") => {
                if let Some(item) = extract_item(notification)
                    && normalize_label(item.get("type")) == "agentmessage"
                    && normalize_label(item.get("phase")) == "finalanswer"
                {
                    let target = if method == Some("item/completed") {
                        &mut self.item_completed
                    } else {
                        &mut self.wrapped_item_completed
                    };
                    target.push_str(&extract_item_text(item));
                }
            }
            Some("task_complete" | "codex/event/task_complete") => {
                if let Some(message) = extract_task_complete_message(notification) {
                    self.task_complete = Some(message);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<String> {
        if !self.item_completed.is_empty() {
            Some(self.item_completed)
        } else if !self.wrapped_item_completed.is_empty() {
            Some(self.wrapped_item_completed)
        } else {
            self.task_complete
        }
    }
}

/// Some models omit the phase. The last item returned by the completed turn
/// identifies their final message without promoting earlier commentary or tool output.
fn final_turn_item_text(items: &Value) -> Option<String> {
    let item = items.as_array()?.last()?;
    if normalize_label(item.get("type")) != "agentmessage" {
        return None;
    }
    if let Some(phase) = item.get("phase").filter(|value| !value.is_null())
        && normalize_label(Some(phase)) != "finalanswer"
    {
        return None;
    }
    let text = extract_item_text(item);
    (!text.trim().is_empty()).then_some(text)
}

fn extract_run_updates(notification: &Value, turn_id: &str) -> Vec<RunUpdate> {
    if notification_turn_id(notification) != Some(turn_id) {
        return Vec::new();
    }

    let method = notification
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method != "item/completed" && method != "codex/event/item_completed" {
        return Vec::new();
    }

    let Some(item) = extract_item(notification) else {
        return Vec::new();
    };
    let item_type = normalize_label(item.get("type"));
    if item_type != "agentmessage" {
        return Vec::new();
    }

    let text = extract_item_text(item);
    let mut updates = Vec::new();
    if let Some(progress) = parse_progress_marker(&text) {
        updates.push(RunUpdate::Progress(progress));
    }
    if let Some(event) = parse_event_marker(&text) {
        updates.push(RunUpdate::Event(event));
    }
    updates
}

fn normalize_label(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}

fn extract_item(notification: &Value) -> Option<&Value> {
    let params = notification.get("params")?;
    if let Some(item) = params.get("item") {
        return Some(item);
    }
    params.get("msg")?.get("item")
}

fn extract_item_text(item: &Value) -> String {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    item.get("content")
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter_map(|entry| entry.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn extract_task_complete_message(notification: &Value) -> Option<String> {
    let params = notification.get("params")?;
    if let Some(value) = params.get("last_agent_message").and_then(Value::as_str) {
        return Some(value.to_string());
    }
    if let Some(value) = params.get("lastAgentMessage").and_then(Value::as_str) {
        return Some(value.to_string());
    }
    let msg = params.get("msg")?;
    if let Some(value) = msg.get("last_agent_message").and_then(Value::as_str) {
        return Some(value.to_string());
    }
    msg.get("lastAgentMessage")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn notification_turn_id(notification: &Value) -> Option<&str> {
    let params = notification.get("params")?;
    if let Some(turn_id) = params.get("turnId").and_then(Value::as_str) {
        return Some(turn_id);
    }
    if let Some(turn) = params.get("turn")
        && let Some(turn_id) = turn.get("id").and_then(Value::as_str)
    {
        return Some(turn_id);
    }
    let msg = params.get("msg");
    if let Some(turn_id) = msg
        .and_then(|msg| msg.get("turnId"))
        .and_then(Value::as_str)
    {
        return Some(turn_id);
    }
    if let Some(turn_id) = msg
        .and_then(|msg| msg.get("turn_id"))
        .and_then(Value::as_str)
    {
        return Some(turn_id);
    }
    params.get("id").and_then(Value::as_str)
}

#[cfg(all(test, unix))]
mod server_process_tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::time::sleep;

    use super::{AppServerClient, CodexAppServerClient, RunSliceRequest, TerminalRunOutcome};

    fn fixture_server(stage: &str) -> (TempDir, CodexAppServerClient, RunSliceRequest) {
        let dir = TempDir::new().unwrap();
        let executable = dir.path().join("codex");
        fs::write(dir.path().join("stage"), stage).unwrap();
        fs::write(
            &executable,
            r#"#!/bin/sh
read -r stage < stage
echo "$$" > pid
read -r initialize
[ "$stage" = initialize ] && exec sleep 15
echo '{"id":1,"result":{"userAgent":"fixture"}}'
read -r initialized
read -r thread
[ "$stage" = thread/start ] && exec sleep 15
echo '{"id":2,"result":{"thread":{"id":"fixture-thread"}}}'
read -r turn
[ "$stage" = turn/start ] && exec sleep 15
if [ "$stage" = early ]; then
    echo '{"method":"item/commandExecution/outputDelta","params":{"turnId":"fixture-turn","delta":"running"}}'
    echo '{"method":"item/completed","params":{"turnId":"fixture-turn","item":{"type":"agentMessage","phase":"final_answer","text":"done"}}}'
    echo '{"method":"turn/completed","params":{"turn":{"id":"fixture-turn","status":"completed"}}}'
    echo '{"id":3,"result":{"turn":{"id":"fixture-turn"}}}'
    exit
fi
echo '{"id":3,"result":{"turn":{"id":"fixture-turn"}}}'
echo '{"method":"turn/completed","params":{"turn":{"id":"fixture-turn","status":"failed","error":{"message":"provider unavailable"}}}}'
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let client = CodexAppServerClient {
            codex_bin: executable.to_str().unwrap().to_string(),
        };
        let request = RunSliceRequest {
            worktree_path: dir.path().to_path_buf(),
            slice_repo_relative_path: PathBuf::from("slice.md"),
            prompt_template: "Read this slice".to_string(),
        };
        (dir, client, request)
    }

    #[tokio::test]
    async fn stalled_startup_reports_stage_and_stops_server() {
        for stage in ["initialize", "thread/start", "turn/start"] {
            let (dir, client, request) = fixture_server(stage);
            let result = client.start_run(request).await;
            let err = if stage == "turn/start" {
                let run = result.unwrap();
                assert_eq!(run.thread_id, "fixture-thread");
                run.completion.await.unwrap().unwrap_err()
            } else {
                result.unwrap_err()
            };
            assert!(
                err.to_string().contains(&format!("{stage} timed out")),
                "{err}"
            );

            let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while std::process::Command::new("kill")
                    .args(["-0", pid.trim()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success()
                {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("timed out waiting for fixture server to exit");
        }
    }

    #[tokio::test]
    async fn failed_turn_keeps_server_error_message() {
        let (_dir, client, request) = fixture_server("complete");
        let run = client.start_run(request).await.unwrap();
        let TerminalRunOutcome::AttentionNeeded { reason } = run.completion.await.unwrap().unwrap()
        else {
            panic!("expected failed turn to need attention");
        };
        assert!(
            reason.contains("status failed: provider unavailable"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn early_terminal_events_survive_the_turn_start_handshake() {
        let (_dir, client, request) = fixture_server("early");
        let run = client.start_run(request).await.unwrap();
        let TerminalRunOutcome::FinishedPromptOwned { terminal_message } =
            run.completion.await.unwrap().unwrap()
        else {
            panic!("expected successful turn");
        };
        assert_eq!(terminal_message, "done");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::json;
    use tokio::time::sleep;

    use super::{
        DEFAULT_REASONING_EFFORT, RunSliceRequest, RunUpdate, TerminalMessages, TerminalRunOutcome,
        app_server_launch_args, apply_protocol_silence_timeout, apply_run_timeout,
        build_prompt_text, extract_run_updates, format_duration_for_operator, thread_start_params,
        turn_start_params,
    };
    use crate::terminal_result::{DebugEvent, ProgressPhase};

    #[test]
    fn terminal_messages_preserve_precedence_and_ignore_unrelated_traffic() {
        let mut messages = TerminalMessages::default();
        for _ in 0..100 {
            messages.observe(
                &json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": {"turnId": "assigned", "delta": "x".repeat(8192)}
                }),
                "assigned",
            );
        }
        let agent_message = |method: &str, id: &str, phase: &str, text: &str| {
            json!({
                "method": method,
                "params": {"turnId": id, "item": {"type": "agentMessage", "phase": phase, "text": text}}
            })
        };
        messages.observe(
            &agent_message("item/completed", "other", "final_answer", "unrelated"),
            "assigned",
        );
        messages.observe(
            &agent_message("item/completed", "assigned", "commentary", "working"),
            "assigned",
        );
        assert!(
            messages.item_completed.is_empty()
                && messages.wrapped_item_completed.is_empty()
                && messages.task_complete.is_none()
        );

        for text in ["old", "latest"] {
            messages.observe(
                &json!({
                    "method": "codex/event/task_complete",
                    "params": {"turnId": "assigned", "msg": {"last_agent_message": text}}
                }),
                "assigned",
            );
        }
        assert_eq!(messages.task_complete.as_deref(), Some("latest"));
        messages.observe(
            &agent_message(
                "codex/event/item_completed",
                "assigned",
                "final_answer",
                "wrapped",
            ),
            "assigned",
        );
        assert_eq!(messages.wrapped_item_completed, "wrapped");
        for text in ["direct", " answer"] {
            messages.observe(
                &agent_message("item/completed", "assigned", "final_answer", text),
                "assigned",
            );
        }
        assert_eq!(messages.finish().as_deref(), Some("direct answer"));
    }

    #[test]
    fn completed_turn_can_identify_a_final_message_without_a_phase() {
        let message = json!({"type": "agentMessage", "text": "finished"});
        let commentary = json!({"type": "agentMessage", "phase": "commentary", "text": "working"});
        let tool = json!({"type": "commandExecution", "text": "tool output"});

        assert_eq!(
            super::final_turn_item_text(&json!([commentary, message])).as_deref(),
            Some("finished")
        );
        assert_eq!(super::final_turn_item_text(&json!([message, tool])), None);
        assert_eq!(super::final_turn_item_text(&json!([commentary])), None);
    }

    #[test]
    fn terminal_messages_fall_back_to_task_complete() {
        let mut messages = TerminalMessages::default();
        messages.observe(
            &json!({
                "method": "task_complete",
                "params": {"turnId": "turn-1", "last_agent_message": "blocked"}
            }),
            "turn-1",
        );
        assert_eq!(messages.finish().as_deref(), Some("blocked"));
    }

    #[test]
    fn extract_run_updates_reads_progress_and_event_markers() {
        let notification = json!({
            "method": "item/completed",
            "params": {
                "turnId": "turn-1",
                "item": {
                    "type": "agent_message",
                    "phase": "assistant",
                    "text": "working\nNSC_PROGRESS: IMPLEMENTING\nNSC_EVENT: REVIEW_POLLING_STARTED\n",
                }
            }
        });

        assert_eq!(
            extract_run_updates(&notification, "turn-1"),
            vec![
                RunUpdate::Progress(ProgressPhase::Implementing),
                RunUpdate::Event(DebugEvent::ReviewPollingStarted)
            ]
        );
    }

    #[test]
    fn extract_run_updates_ignores_other_turns() {
        let notification = json!({
            "method": "item/completed",
            "params": {
                "turnId": "turn-2",
                "item": {
                    "type": "agent_message",
                    "text": "NSC_PROGRESS: PLANNING\nNSC_EVENT: MERGE_STARTED",
                }
            }
        });

        assert!(extract_run_updates(&notification, "turn-1").is_empty());
    }

    #[test]
    fn build_prompt_text_uses_repo_relative_slice_path() {
        let request = RunSliceRequest {
            worktree_path: PathBuf::from("worktree"),
            slice_repo_relative_path: PathBuf::from("slices/01_slice.md"),
            prompt_template: "Prompt body".to_string(),
        };

        let text = build_prompt_text(&request);

        assert!(text.contains("slices/01_slice.md"));
    }

    #[test]
    fn thread_start_creates_persistent_thread_with_configured_model() {
        let params = thread_start_params("worktree".to_string());

        assert_eq!(
            params,
            json!({
                "approvalPolicy": "never",
                "cwd": "worktree",
                "ephemeral": false,
                "serviceName": "Night Shift Coordinator",
            })
        );
    }

    #[test]
    fn turn_start_inherits_thread_model_and_sets_reasoning_effort() {
        let params = turn_start_params(
            "worktree".to_string(),
            "thread-123".to_string(),
            "prompt text".to_string(),
        );

        assert_eq!(
            params,
            json!({
                "approvalPolicy": "never",
                "cwd": "worktree",
                "effort": DEFAULT_REASONING_EFFORT,
                "input": [
                    {
                        "type": "text",
                        "text": "prompt text",
                    }
                ],
                "threadId": "thread-123",
            })
        );
    }

    #[test]
    fn app_server_launch_args_preserve_configured_shell_policy() {
        assert_eq!(
            app_server_launch_args(),
            ["app-server", "--listen=stdio://"]
        );
    }

    #[tokio::test]
    async fn apply_run_timeout_returns_attention_needed_for_hung_run() {
        let outcome = apply_run_timeout(Duration::from_millis(10), async {
            sleep(Duration::from_millis(50)).await;
            Ok(TerminalRunOutcome::FinishedPromptOwned {
                terminal_message: "done".to_string(),
            })
        })
        .await
        .unwrap();

        match outcome {
            TerminalRunOutcome::AttentionNeeded { reason } => {
                assert!(reason.contains("timed out"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn apply_protocol_silence_timeout_returns_none_for_silent_wait() {
        let outcome = apply_protocol_silence_timeout(Duration::from_millis(10), async {
            sleep(Duration::from_millis(50)).await;
            Ok(json!({
                "method": "turn/completed",
            }))
        })
        .await
        .unwrap();

        assert!(outcome.is_none());
    }

    #[tokio::test]
    async fn apply_protocol_silence_timeout_preserves_payload_when_available() {
        let outcome = apply_protocol_silence_timeout(Duration::from_millis(50), async {
            sleep(Duration::from_millis(10)).await;
            Ok(json!({
                "method": "item/completed",
            }))
        })
        .await
        .unwrap();

        assert_eq!(
            outcome,
            Some(json!({
                "method": "item/completed",
            }))
        );
    }

    #[test]
    fn format_duration_for_operator_handles_subsecond_values() {
        assert_eq!(
            format_duration_for_operator(Duration::from_millis(100)),
            "100 milliseconds"
        );
        assert_eq!(
            format_duration_for_operator(Duration::from_secs(15)),
            "15 seconds"
        );
    }
}
