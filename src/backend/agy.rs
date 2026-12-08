//! Persistent NDJSON (`stream-json`) transport for Antigravity CLI (`agy`).
//!
//! Spawning a new `agy -p` process per review incurs ~8-11s of embedded language
//! server startup overhead on every turn (and >24s on a 2-turn cold start).
//! Holding one long-lived `agy --input-format stream-json --output-format stream-json`
//! child per reviewer session pays startup once and executes subsequent reviews in ~2s.
use super::{BackendFuture, SessionTransport, conversation_id};
use crate::{audit, config, config::ReviewerConfig};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;

// Drop cannot await child.wait(). Track asynchronous cleanup tasks so daemon
// shutdown can wait for terminated agy children to be reaped before exiting.
static CHILD_CLEANUP_TASKS: std::sync::LazyLock<StdMutex<Vec<tokio::task::JoinHandle<()>>>> =
    std::sync::LazyLock::new(|| StdMutex::new(Vec::new()));

pub(super) async fn reap_children() {
    let tasks = std::mem::take(&mut *CHILD_CLEANUP_TASKS.lock().unwrap());
    for task in tasks {
        let _ = task.await;
    }
}

struct StreamProc {
    child: Option<Child>,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    stderr_buf: Arc<StdMutex<String>>,
    stderr_task: tokio::task::JoinHandle<()>,
    conversation_id: Option<String>,
}

impl Drop for StreamProc {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let mut cleanup_tasks = CHILD_CLEANUP_TASKS.lock().unwrap();
            cleanup_tasks.retain(|task| !task.is_finished());
            cleanup_tasks.push(tokio::spawn(async move {
                let _ = child.wait().await;
            }));
        }
        self.stderr_task.abort();
    }
}

impl StreamProc {
    fn is_alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_buf.lock().unwrap().trim().to_owned()
    }

    async fn read_event(&mut self) -> Result<Value> {
        let mut bytes = Vec::new();
        loop {
            let chunk = self.output.fill_buf().await?;
            if chunk.is_empty() {
                let stderr = self.stderr_snapshot();
                if stderr.is_empty() {
                    bail!("agy stream-json closed stdout before emitting result");
                }
                bail!("agy stream-json closed stdout before emitting result: {stderr}");
            }
            let end = chunk.iter().position(|b| *b == b'\n').map(|n| n + 1);
            let n = end.unwrap_or(chunk.len());
            ensure!(
                bytes.len() + n <= MAX_FRAME_BYTES,
                "agy stream-json frame exceeds 4 MiB"
            );
            bytes.extend_from_slice(&chunk[..n]);
            self.output.consume(n);
            if end.is_some() {
                let text = std::str::from_utf8(&bytes).context("Invalid UTF-8 in agy stream")?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    bytes.clear();
                    continue;
                }
                return serde_json::from_str(trimmed).context("Invalid agy stream-json event");
            }
        }
    }

    async fn turn(&mut self, content: &str) -> Result<Value> {
        let line = json!({
            "event": "user",
            "message": { "content": content }
        })
        .to_string();
        self.input
            .write_all(format!("{line}\n").as_bytes())
            .await
            .context("Failed writing prompt to agy stream-json stdin")?;
        self.input
            .flush()
            .await
            .context("Failed flushing prompt to agy stream-json stdin")?;
        loop {
            let ev = self.read_event().await?;
            match ev["event"].as_str() {
                Some("init") => {
                    if let Some(cid) = ev["conversation_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.conversation_id = Some(cid.to_owned());
                    }
                }
                Some("step_update") => {
                    if ev["step_update"]["step_type"] == "tool" {
                        bail!("Reviewer unexpectedly attempted a tool call");
                    }
                }
                Some("result") => {
                    let result = ev["result"].clone();
                    ensure!(result["status"] == "SUCCESS", "agy failed: {result}");
                    if let Some(cid) = result["conversation_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.conversation_id = Some(cid.to_owned());
                    }
                    return Ok(result);
                }
                Some(_) => {}
                None => bail!("agy stream-json emitted event without 'event' field: {ev}"),
            }
        }
    }
}

pub struct AgyBackend {
    workspace: PathBuf,
    config: ReviewerConfig,
    stream: Mutex<Option<StreamProc>>,
}

impl AgyBackend {
    pub fn new(workspace: PathBuf, config: ReviewerConfig) -> Self {
        Self {
            workspace,
            config,
            stream: Mutex::new(None),
        }
    }

    fn spawn(
        &self,
        cid: Option<&str>,
        model: Option<&str>,
    ) -> Result<(StreamProc, Vec<String>, std::ffi::OsString)> {
        std::fs::create_dir_all(&self.workspace).context("Cannot create agy reviewer workspace")?;
        let path = config::backend_path().context("Cannot construct backend search PATH")?;
        let mut args: Vec<String> = vec![
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--disable-slash-commands".into(),
        ];
        if let Some(effort) = self.config.approver.effort.as_deref() {
            args.push("--effort".into());
            args.push(effort.into());
        }
        if let Some(cid) = cid {
            args.push("--conversation".into());
            args.push(cid.into());
        }
        if let Some(model) = model {
            args.push("--model".into());
            args.push(model.into());
        }
        let mut command = Command::new("agy");
        crate::context::apply(&mut command);
        for (key, _) in std::env::vars().filter(|(k, _)| k.starts_with("ANTIGRAVITY_")) {
            command.env_remove(key);
        }
        if let Some(c) = crate::context::current() {
            for key in c
                .environment
                .keys()
                .filter(|k| k.starts_with("ANTIGRAVITY_"))
            {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.workspace)
            .env("ANY_AUTO_REVIEWER", "1")
            .env("PATH", &path)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().with_context(
            || "agy stream-json failed during spawn (inherited PATH plus CLI fallback)",
        )?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut errors = child.stderr.take().unwrap();
        let stderr_buf = Arc::new(StdMutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let mut bytes = [0u8; 4096];
            while let Ok(n) = errors.read(&mut bytes).await {
                if n == 0 {
                    break;
                }
                let mut buf = stderr_sink.lock().unwrap();
                if buf.len() < MAX_STDERR_BYTES {
                    let text = String::from_utf8_lossy(&bytes[..n]);
                    let remaining = MAX_STDERR_BYTES - buf.len();
                    if text.len() <= remaining {
                        buf.push_str(&text);
                    } else {
                        let end = text.floor_char_boundary(remaining);
                        buf.push_str(&text[..end]);
                    }
                }
            }
        });
        Ok((
            StreamProc {
                child: Some(child),
                input,
                output,
                stderr_buf,
                stderr_task,
                conversation_id: cid.map(str::to_owned),
            },
            args,
            path,
        ))
    }

    async fn execute(
        &self,
        cid: Option<&str>,
        content: &str,
        model: Option<&str>,
        id: &str,
        operation: &str,
    ) -> Result<Value> {
        let mut slot = self.stream.lock().await;
        // Taking ownership ensures timeout or cancellation drops and kills the child.
        let mut existing = slot.take();
        let can_reuse = match (cid, existing.as_mut()) {
            (Some(expected), Some(proc)) => {
                proc.is_alive() && proc.conversation_id.as_deref() == Some(expected)
            }
            _ => false,
        };
        let started = Instant::now();
        let state_path = self
            .workspace
            .parent()
            .unwrap()
            .join("reviewer_session.json");

        let (mut proc, args, path, reused) = if can_reuse {
            let path = config::backend_path().context("Cannot construct backend search PATH")?;
            (existing.unwrap(), Vec::new(), path, true)
        } else {
            drop(existing);
            let (proc, args, path) = self.spawn(cid, model)?;
            (proc, args, path, false)
        };

        audit::record(
            id,
            "backend_request",
            json!({
                "command": "agy",
                "args": args,
                "operation": operation,
                "reused_process": reused,
                "daemon_pid": std::process::id(),
                "search_path": std::env::split_paths(&path).collect::<Vec<_>>(),
                "fallback_directory": config::home().join(".gemini/antigravity-cli/bin")
            }),
        );

        let timeout = Duration::from_secs(self.config.approver.request_timeout);
        let outcome = tokio::time::timeout(timeout, proc.turn(content))
            .await
            .map_err(|_| anyhow::anyhow!("agy {operation} timed out"))
            .and_then(|r| r);

        match outcome {
            Ok(result) => {
                let raw = result.to_string();
                let usage_delta = crate::usage::record(&state_path, cid, &raw);
                audit::record(
                    id,
                    "backend_response",
                    json!({
                        "stdout": raw,
                        "usage_delta": usage_delta,
                        "stderr": proc.stderr_snapshot(),
                        "exit_code": 0,
                        "reused_process": reused,
                        "duration_ms": started.elapsed().as_millis()
                    }),
                );
                if let Some(expected) = cid {
                    ensure!(
                        result["conversation_id"] == expected,
                        "agy resumed a different conversation"
                    );
                }
                *slot = Some(proc);
                Ok(result)
            }
            Err(err) => {
                audit::record(
                    id,
                    "backend_error",
                    json!({
                        "error": err.to_string(),
                        "operation": operation,
                        "reused_process": reused,
                        "duration_ms": started.elapsed().as_millis()
                    }),
                );
                drop(proc);
                Err(err)
            }
        }
    }
}

impl SessionTransport for AgyBackend {
    fn create_session<'a>(&'a self, config: &'a ReviewerConfig, id: &'a str) -> BackendFuture<'a> {
        Box::pin(async move {
            let prompt = crate::prompts::agy_session_prompt(&config.prompt);
            let v = self
                .execute(
                    None,
                    &prompt,
                    config.approver.model.as_deref(),
                    id,
                    "create_session",
                )
                .await?;
            conversation_id(&v)
        })
    }

    fn send_message<'a>(
        &'a self,
        cid: &'a str,
        payload: &'a str,
        id: &'a str,
    ) -> BackendFuture<'a> {
        Box::pin(async move {
            let v = self
                .execute(
                    Some(cid),
                    payload,
                    self.config.approver.model.as_deref(),
                    id,
                    "send_message",
                )
                .await?;
            v.get("response")
                .context("Missing response in agy output")?
                .as_str()
                .map(str::to_owned)
                .context("Backend response must be a string")
        })
    }
}
