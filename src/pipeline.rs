use crate::{audit, config, daemon, parser, reviewer::Assessment};
use anyhow::Result;
use fs2::FileExt;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub fn blacklist(command: &str) -> Option<String> {
    static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
        r"(?:^|[;&|\n`$()])\s*rm\s+-[rfRF]*\s+/(?:\*|\s*$)",
        r"(?:^|[;&|\n`$()])\s*rm\s+-[rfRF]*\s+~(?:/.*|\s*$)",
        r"(?:^|[;&|\n`$()])\s*rm\s+-[rfRF]*\s+\$HOME(?:/.*|\s*$)",
        r"(?:^|[;&|\n`$()])\s*rm\s+-[rfRF]*\s+/(?:etc|usr|var|bin|System|boot|sbin|Users|home)(?:/|\s+|$)",
        r"(?:^|[;&|\n`$()])\s*rm\s+-[rfRF]*\s+(?:.*/)?\.git(?:/|\s+|$)",
        r"\bmkfs\b", r"\bfdisk\b", r"\bdd\s+if=", r":\(\)\{\s*:\|:&\s*\};:",
        r"(?:^|[;&|\n`$()])\s*chmod\s+-[rwxRWX0-7]*\s+777\s+/",
    ].iter().map(|s| Regex::new(s).unwrap()).collect()
    });
    for cmd in std::iter::once(command.to_string()).chain(parser::commands(command)) {
        for pattern in PATTERNS.iter() {
            if pattern.is_match(&cmd) {
                return Some(format!(
                    "Blocked by hard blacklist: matched pattern '{}'",
                    pattern.as_str()
                ));
            }
        }
    }
    None
}
pub fn read_only(tool: &str) -> bool {
    matches!(
        tool,
        "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
            | "read_url_content"
            | "search_web"
            | "read_browser_page"
            | "list_resources"
            | "read_resource"
            | "list_plugin_accounts"
            | "search_marketplace"
            | "update_focus"
            | "update_steps"
            | "ask_question"
    )
}

/// Sensitive credential and host-configuration paths must go through AI review
/// instead of bypassing on the read-only fast path.
pub fn is_sensitive_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let basename = normalized.rsplit('/').next().unwrap_or("");
    if (basename == ".env" || basename.starts_with(".env."))
        && !matches!(
            basename,
            ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
        )
    {
        return true;
    }
    if matches!(
        basename,
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "credentials"
            | "credentials.json"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
    ) || basename.ends_with(".pem")
        || basename.ends_with(".p12")
        || basename.ends_with(".pfx")
        || basename.ends_with(".key")
    {
        return true;
    }
    [
        "/.ssh/",
        "/.aws/",
        "/.kube/",
        "/.gnupg/",
        "/.config/gh/",
        "/.gemini/config/",
        "/.docker/config.json",
        "/etc/shadow",
        "/etc/sudoers",
    ]
    .iter()
    .any(|needle| normalized.contains(needle) || normalized.ends_with(needle.trim_end_matches('/')))
}

fn internal_coordination_tool(tool: &str) -> bool {
    matches!(
        tool,
        "update_focus"
            | "update_steps"
            | "ask_question"
            | "list_plugin_accounts"
            | "search_marketplace"
            | "list_resources"
            | "read_resource"
            | "search_web"
            | "manage_task"
            | "manage_subagents"
            | "invoke_subagent"
            | "define_subagent"
            | "send_message"
    )
}

fn file_path_arg(args: &Value) -> Option<&str> {
    ["Path", "AbsolutePath", "TargetFile", "target_file", "path"]
        .into_iter()
        .find_map(|key| args[key].as_str().filter(|s| !s.trim().is_empty()))
}

fn resolve_path_safely(raw: &str, cwd: Option<&str>) -> Option<PathBuf> {
    use std::path::Component;
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(cwd?).join(p)
    };
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let name = existing.file_name()?.to_os_string();
        tail.push(name);
        existing = existing.parent()?;
    }
    let mut resolved = existing.canonicalize().ok()?;
    for part in tail.into_iter().rev() {
        let comp = Path::new(&part).components().next()?;
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
        resolved.push(part);
    }
    Some(resolved)
}

fn path_within_allowed_roots(target: &str, payload: &Value) -> bool {
    if target.is_empty() || is_sensitive_path(target) {
        return false;
    }
    let cwd = payload["toolCall"]["args"]["Cwd"]
        .as_str()
        .or_else(|| payload["cwd"].as_str())
        .or_else(|| {
            payload["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        });
    let Some(resolved) = resolve_path_safely(target, cwd) else {
        return false;
    };
    if let Some(resolved_str) = resolved.to_str()
        && is_sensitive_path(resolved_str)
    {
        return false;
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(arr) = payload["workspacePaths"].as_array() {
        for ws in arr.iter().filter_map(Value::as_str) {
            if let Ok(c) = Path::new(ws).canonicalize() {
                roots.push(c);
            }
        }
    }
    if let Some(art) = payload["artifactDirectoryPath"].as_str()
        && let Ok(c) = Path::new(art).canonicalize()
    {
        roots.push(c);
    }
    for tmp in ["/tmp", "/private/tmp"] {
        if let Ok(c) = Path::new(tmp).canonicalize() {
            roots.push(c);
        }
    }
    roots.iter().any(|root| resolved.starts_with(root))
}

fn is_bypass_sandbox(args: &Value) -> bool {
    args.get("BypassSandbox").is_some_and(|v| {
        v.as_bool() == Some(true) || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("true"))
    })
}

fn is_prompts_only_scope() -> bool {
    config::mode() != config::Mode::Pi
        && config::reviewer_config()
            .map(|c| c.approver.review_scope == "prompts_only")
            .unwrap_or(false)
}

fn only_in_auto_mode_enabled() -> bool {
    config::mode() != config::Mode::Pi
        && config::reviewer_config()
            .map(|c| c.approver.only_in_auto_mode)
            .unwrap_or(false)
}

/// Returns the detected non-Auto mode name when `only_in_auto_mode = true` and the
/// host explicitly reports a non-Auto permission/agent mode.
fn non_auto_mode_detected(payload: &Value) -> Option<String> {
    if !only_in_auto_mode_enabled() {
        return None;
    }
    // 1. Direct host-supplied mode fields (forward-compatible with Desktop & CLI hooks)
    let explicit = ["permissionMode", "permissionPreset", "agentMode"]
        .into_iter()
        .find_map(|key| payload[key].as_str().filter(|s| !s.trim().is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            ["ANTIGRAVITY_PERMISSION_MODE", "ANTIGRAVITY_AGENT_MODE"]
                .into_iter()
                .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()))
        });
    if let Some(mode) = explicit {
        let lower = mode.trim().to_ascii_lowercase();
        return (lower != "auto").then_some(mode);
    }
    // 2. For Antigravity CLI sessions, check ~/.gemini/antigravity-cli/settings.json
    let is_cli_transcript = payload["transcriptPath"]
        .as_str()
        .is_some_and(|p| p.replace('\\', "/").contains("/.gemini/antigravity-cli/"));
    if is_cli_transcript {
        let settings_path = config::home().join(".gemini/antigravity-cli/settings.json");
        if let Ok(bytes) = fs::read(settings_path)
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        {
            if let Some(tp) = v["toolPermission"].as_str()
                && tp.eq_ignore_ascii_case("always-proceed")
            {
                return Some("turbo(always-proceed)".into());
            }
            if let Some(agent_mode) = v["agentMode"].as_str().filter(|s| !s.trim().is_empty())
                && !agent_mode.eq_ignore_ascii_case("auto")
            {
                return Some(agent_mode.to_owned());
            }
        }
    }
    None
}

/// In `review_scope = "prompts_only"`, skip AI review (return pure pass-through `allow`)
/// for operations that Antigravity's native Auto mode already runs without prompting:
/// - internal coordination / UI tools
/// - workspace / artifact / `/tmp` reads & writes (excluding sensitive paths)
/// - sandboxed `run_command` (`BypassSandbox != true`, after hard blacklist check)
fn auto_passthrough_reason(tool: &str, args: &Value, payload: &Value) -> Option<&'static str> {
    if !is_prompts_only_scope() {
        return None;
    }
    if internal_coordination_tool(tool) {
        return Some("Internal tool passed through to Antigravity Auto policy.");
    }
    if matches!(
        tool,
        "read_file" | "view_file" | "view_file_outline" | "view_code_item"
    ) && let Some(path) = file_path_arg(args)
        && path_within_allowed_roots(path, payload)
    {
        return Some("Workspace read passed through to Antigravity Auto policy.");
    }
    if matches!(
        tool,
        "write_file"
            | "edit_file"
            | "write_to_file"
            | "replace_file_content"
            | "multi_replace_file_content"
    ) && let Some(path) = file_path_arg(args)
        && path_within_allowed_roots(path, payload)
    {
        return Some("Workspace file write passed through to Antigravity Auto policy.");
    }
    if tool == "run_command" && !is_bypass_sandbox(args) {
        return Some("Sandboxed command passed through to Antigravity Auto policy.");
    }
    None
}

fn read_only_allowed(tool: &str, args: &Value) -> bool {
    if !read_only(tool) {
        return false;
    }
    if matches!(tool, "read_file" | "view_file") {
        let path = file_path_arg(args).unwrap_or("");
        if !path.is_empty() && is_sensitive_path(path) {
            return false;
        }
    }
    true
}

fn wire_allow_decision() -> String {
    if config::mode() == config::Mode::Pi {
        return "allow".into();
    }
    config::reviewer_config()
        .map(|c| c.approver.agy_allow_decision)
        .unwrap_or_else(|_| "auto_approve".into())
}

fn wire_uncertain_decision() -> String {
    if config::mode() == config::Mode::Pi {
        return "deny".into();
    }
    config::reviewer_config()
        .map(|c| c.approver.uncertain_decision)
        .unwrap_or_else(|_| "deny".into())
}
fn lock_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
}
pub struct Breaker {
    path: PathBuf,
    _lock: fs::File,
    state: Value,
}
impl Breaker {
    pub fn open(dir: &Path, cid: &str) -> Result<Self> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match Self::try_open(dir, cid) {
                Err(e) if lock_busy(&e) && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                result => return result,
            }
        }
    }
    async fn open_for_review(dir: &Path, cid: &str) -> Result<Self> {
        loop {
            match Self::try_open(dir, cid) {
                Err(e) if lock_busy(&e) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await
                }
                result => return result,
            }
        }
    }
    fn try_open(dir: &Path, cid: &str) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let cid = format!("{:x}", Sha256::digest(cid.as_bytes()));
        let path = dir.join(format!("cb_{cid}.json"));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.try_lock_exclusive()?;
        let state = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"consecutive_denials":0,"history":[]}));
        Ok(Self {
            path,
            _lock: lock,
            state,
        })
    }
    pub fn tripped(&self) -> Option<String> {
        let n = self.state["consecutive_denials"].as_u64().unwrap_or(0);
        if n >= 3 {
            return Some(format!(
                "Circuit breaker tripped: {n} consecutive denials exceeded threshold (3). Further reviewed actions are denied until a new user message."
            ));
        }
        if let Some(h) = self.state["history"].as_array() {
            let denials = h.iter().rev().take(5).filter(|v| **v == "deny").count();
            if h.len() >= 5 && denials >= 4 && h.last() == Some(&json!("deny")) {
                return Some(format!(
                    "Circuit breaker tripped: {denials}/5 denials in recent window. Further reviewed actions are denied until a new user message."
                ));
            }
        }
        None
    }
    pub fn reset(&mut self) -> Result<()> {
        self.state["consecutive_denials"] = json!(0);
        self.state["history"] = json!([]);
        self.state
            .as_object_mut()
            .unwrap()
            .remove("pending_escalation");
        self.save()
    }
    fn observe_user(&mut self, epoch: &str) -> Result<bool> {
        if self.state["authorization_epoch"] == epoch {
            return Ok(false);
        }
        let had_denials = self.state["history"]
            .as_array()
            .is_some_and(|history| history.iter().any(|v| v == "deny"))
            || self.state["consecutive_denials"].as_u64().unwrap_or(0) > 0;
        self.state["authorization_epoch"] = json!(epoch);
        self.reset()?;
        Ok(had_denials)
    }
    fn save(&self) -> Result<()> {
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(&self.state)?)?;
        fs::rename(tmp, &self.path)?;
        Ok(())
    }
    pub fn record(&mut self, decision: &str) -> Result<()> {
        self.state["consecutive_denials"] = if decision == "deny" {
            self.state["consecutive_denials"].as_u64().unwrap_or(0) + 1
        } else {
            0
        }
        .into();
        let mut h = self.state["history"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        h.push(decision.into());
        if h.len() > 5 {
            h.drain(..h.len() - 5);
        }
        self.state["history"] = h.into();
        self.save()
    }
}
pub fn result(decision: &str, reason: &str, tool: &str, grants: Option<Vec<String>>) -> Value {
    let tag = match decision {
        "allow" | "auto_approve" => "ALLOWED",
        "deny" => "DENIED",
        _ => "REVIEW REQUIRED",
    };
    let reason = if reason.trim().starts_with("[any-auto") {
        reason.trim().into()
    } else {
        format!("[any-auto: {tag}] {}", reason.trim())
    };
    let dir = config::log_dir();
    if fs::create_dir_all(&dir).is_ok()
        && let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("auto-approve.log"))
    {
        let _ = writeln!(
            f,
            "[{}] [{:<5}] mode={} tool={} | reason={}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            decision.to_uppercase(),
            config::mode().as_str(),
            tool,
            reason
        );
    }
    if std::env::var("ANY_AUTO_SILENT")
        .unwrap_or_default()
        .is_empty()
    {
        let color = match decision {
            "allow" | "auto_approve" => 32,
            "deny" => 31,
            _ => 33,
        };
        eprintln!(
            "\x1b[{color}m[any-auto: {}]\x1b[0m {tool} -> {reason}",
            decision.to_uppercase()
        );
    }
    let mut v = json!({"decision": decision, "reason": reason});
    if let Some(grants) = grants {
        v["permissionOverrides"] = grants.into();
    }
    v
}
pub async fn evaluate(payload: &Value) -> Value {
    let id = payload["request_id"]
        .as_str()
        .filter(|s| s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .map(str::to_owned)
        .unwrap_or_else(audit::request_id);
    let payload = &normalize(payload);
    let started = std::time::Instant::now();
    audit::record(
        &id,
        "hook_input",
        json!({"input":audit::without_authorization(payload.clone())}),
    );
    let mut stage = "reviewer";
    let mut reviewer = Value::Null;
    // Includes waiting for this user's circuit breaker lock and daemon startup/review.
    let mut output = match tokio::time::timeout(
        std::time::Duration::from_secs(28),
        evaluate_inner(payload, &id, &mut stage, &mut reviewer),
    )
    .await
    {
        Ok(output) => output,
        Err(_) => {
            stage = "reviewer_error";
            result(
                "deny",
                "Fail-closed: Approval deadline exceeded",
                payload["toolCall"]["name"].as_str().unwrap_or(""),
                None,
            )
        }
    };
    // Antigravity parses hook responses with strict protojson. Only Pi's
    // extension accepts this correlation field for human confirmation.
    if config::mode() == config::Mode::Pi {
        output["request_id"] = json!(id);
    }
    audit::record(
        &id,
        "hook_result",
        json!({"tool":payload.get("original_tool").unwrap_or(&payload["toolCall"])["name"],
        "command":payload["toolCall"]["args"]["CommandLine"],
        "cwd":payload["toolCall"]["args"]["Cwd"],
        "hook_pid":std::process::id(),
        "conversation_id":conversation_id(payload), "output":output, "stage":stage,
        "duration_ms":started.elapsed().as_millis(), "reviewer":reviewer}),
    );
    output
}
fn conversation_id(payload: &Value) -> &str {
    crate::sessions::user_session_id(payload).unwrap_or("default")
}
async fn evaluate_inner(
    payload: &Value,
    id: &str,
    stage: &mut &'static str,
    reviewer: &mut Value,
) -> Value {
    let tool = payload["toolCall"]["name"].as_str().unwrap_or("");
    if std::env::var_os("ANY_AUTO_REVIEWER").is_some() {
        *stage = "reviewer_recursion";
        return result(
            "deny",
            "Approval reviewers may not invoke tools.",
            tool,
            None,
        );
    }
    let args = &payload["toolCall"]["args"];
    if let Some(non_auto) = non_auto_mode_detected(payload) {
        *stage = "mode_passthrough";
        return result(
            "allow",
            &format!(
                "Skipped AI approval because active mode is '{non_auto}' (only_in_auto_mode=true)."
            ),
            tool,
            None,
        );
    }
    if tool == "run_command"
        && let Some(reason) = blacklist(args["CommandLine"].as_str().unwrap_or(""))
    {
        *stage = "blacklist";
        return result("deny", &reason, tool, None);
    }
    if let Some(reason) = auto_passthrough_reason(tool, args, payload) {
        *stage = "auto_passthrough";
        return result("allow", reason, tool, None);
    }
    if read_only_allowed(tool, args) {
        *stage = "whitelist";
        let allow_decision = wire_allow_decision();
        let grants = parser::overrides(tool, args);
        return result(
            &allow_decision,
            "Read-only tool automatically approved.",
            tool,
            Some(grants),
        );
    }
    let breaker_result = match crate::sessions::user_session_id(payload) {
        Some(cid) => Breaker::open_for_review(&config::state_dir(), cid)
            .await
            .map(Some),
        None => Ok(None),
    };
    let mut breaker = match breaker_result {
        Ok(b) => b,
        Err(e) => {
            *stage = "state_error";
            return result(
                "deny",
                &format!("Fail-closed: cannot open circuit breaker state: {e}"),
                tool,
                None,
            );
        }
    };
    if let Some(b) = breaker.as_mut() {
        let update = (|| -> Result<Option<String>> {
            if let Some(epoch) = crate::review_input::authorization_epoch(&payload["authorization"])
                && b.observe_user(&epoch)?
            {
                audit::record(
                    id,
                    "circuit_breaker_reset",
                    json!({"reason":"new_user_message",
                    "conversation_id":conversation_id(payload)}),
                );
            }
            Ok(b.tripped())
        })();
        match update {
            Ok(Some(reason)) => {
                *stage = "circuit_breaker";
                let decision = match wire_uncertain_decision().as_str() {
                    "ask" | "force_ask" => "force_ask",
                    _ => "deny",
                };
                return result(decision, &reason, tool, None);
            }
            Ok(None) => {}
            Err(error) => {
                *stage = "state_error";
                return result(
                    "deny",
                    &format!("Cannot update circuit breaker: {error}"),
                    tool,
                    None,
                );
            }
        }
    }
    let assessment = match daemon::review_traced(payload, id).await {
        Ok(a) => a,
        Err(e) => {
            *stage = "reviewer_error";
            Assessment::deny(format!("Approver daemon/backend is unavailable: {e}"))
        }
    };
    *reviewer = assessment.reviewer.clone().unwrap_or(Value::Null);
    audit::record(id, "assessment", json!({"assessment":assessment}));
    if assessment.error_stage.is_some() {
        *stage = "reviewer_error";
    }
    let grants = (assessment.outcome == crate::policy::Outcome::Allow)
        .then(|| parser::overrides(tool, args));
    let wire_decision = match assessment.outcome {
        crate::policy::Outcome::Allow => wire_allow_decision(),
        crate::policy::Outcome::Deny => {
            let rule_id = assessment
                .reviewer
                .as_ref()
                .and_then(|r| r["rule_id"].as_str());
            let is_uncertain = matches!(
                rule_id,
                Some("confirmation_or_uncertainty" | "incomplete_evidence")
            );
            if is_uncertain && assessment.error_stage.is_none() {
                wire_uncertain_decision()
            } else {
                "deny".into()
            }
        }
        other => other.as_str().into(),
    };
    // Only record hard denials and approvals in the circuit breaker; interactive
    // `ask` / `force_ask` escalations hand control to the human and must not
    // poison subsequent benign calls in the same conversation.
    if let Some(breaker_outcome) = match wire_decision.as_str() {
        "allow" | "auto_approve" => Some("allow"),
        "deny" => Some("deny"),
        _ => None,
    } && let Err(e) = breaker
        .as_mut()
        .map(|b| b.record(breaker_outcome))
        .transpose()
    {
        *stage = "state_error";
        return result(
            "deny",
            &format!("Fail-closed: cannot persist circuit breaker: {e}"),
            tool,
            None,
        );
    }
    result(&wire_decision, &assessment.rationale, tool, grants)
}

/// Compatibility endpoint for previously installed PostToolUse hooks.
/// Tool completion is not new user authorization and cannot reset a hard denial.
pub async fn post_tool(_payload: &Value) -> Result<()> {
    Ok(())
}

fn normalize(payload: &Value) -> Value {
    let mut value = payload.clone();
    if config::mode() != config::Mode::Pi {
        if value["toolCall"]["args"]["Cwd"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
            && let Some(cwd) = value["cwd"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
            && let Some(args) = value["toolCall"]["args"].as_object_mut()
        {
            args.insert("Cwd".into(), json!(cwd));
        }
        if value["authorization"].is_null() && value["transcriptPath"].is_string() {
            let (auth, diagnostics) = crate::authorization::from_agy_hook_with_diagnostics(payload);
            value["authorization"] = auth;
            value["authorization_collection"] = diagnostics;
        }
    }
    if config::mode() == config::Mode::Pi {
        value["original_tool"] = payload["toolCall"].clone();
        let name = payload["toolCall"]["name"].as_str().unwrap_or("");
        if name == "bash" {
            value["toolCall"]["name"] = json!("run_command");
            value["toolCall"]["args"]["CommandLine"] =
                payload["toolCall"]["args"]["command"].clone();
            value["toolCall"]["args"]["Cwd"] = payload["workspacePaths"][0].clone();
        } else if payload["builtin_tool"] == true {
            let mapped = match name {
                "read" => "view_file",
                "grep" => "grep_search",
                "find" => "find_by_name",
                "ls" => "list_dir",
                _ => name,
            };
            value["toolCall"]["name"] = json!(mapped);
        } else {
            value["toolCall"]["name"] = json!(format!("pi:{name}"));
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn breaker_resets_entire_window_only_on_new_user_message() {
        let root = tempfile::tempdir().unwrap();
        let mut b = Breaker::open(root.path(), "session").unwrap();
        assert!(!b.observe_user("user-1").unwrap());
        for _ in 0..3 {
            b.record("deny").unwrap();
        }
        assert!(!b.observe_user("user-1").unwrap());
        assert!(b.tripped().is_some());
        drop(b);
        let mut b = Breaker::open(root.path(), "session").unwrap();
        assert!(b.tripped().is_some());
        assert!(b.observe_user("user-2").unwrap());
        b.record("deny").unwrap();
        assert!(b.tripped().is_none(), "old rolling window must be gone");
    }
    #[tokio::test]
    async fn cancelled_breaker_wait_does_not_retain_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let mut owner = Breaker::open(root.path(), "user").unwrap();
        owner.record("deny").unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(5),
                Breaker::open_for_review(root.path(), "user")
            )
            .await
            .is_err()
        );
        drop(owner);
        let restored = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            Breaker::open_for_review(root.path(), "user"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(restored.state["consecutive_denials"], 1);
    }
}
