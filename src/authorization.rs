//! Collect user-origin evidence from the transcript supplied by an agy hook.
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const TRANSCRIPT_LIMIT: u64 = 4 * 1024 * 1024;
const USER_MESSAGE_LIMIT: usize = 5;
fn unavailable() -> Value {
    json!({"availability":"unavailable","latest_user_message":null,"relevant_prior_messages":[]})
}

#[cfg(test)]
pub(crate) fn from_agy_hook(payload: &Value) -> Value {
    from_agy_hook_with_diagnostics(payload).0
}
pub(crate) fn from_agy_hook_with_diagnostics(payload: &Value) -> (Value, Value) {
    let mut diagnostics = json!({"source":"agy_transcript", "message_limit":USER_MESSAGE_LIMIT,
        "transcript_byte_limit":TRANSCRIPT_LIMIT});
    let auth = collect(payload, &mut diagnostics).unwrap_or_else(unavailable);
    diagnostics["availability"] = auth["availability"].clone();
    (auth, diagnostics)
}
fn collect(payload: &Value, diagnostics: &mut Value) -> Option<Value> {
    let artifact = Path::new(payload["artifactDirectoryPath"].as_str()?);
    let conversation = payload["conversationId"].as_str()?;
    let current_step = payload["stepIdx"].as_u64()?;
    // Read only the transcript belonging to this hook's conversation.
    if conversation.is_empty() || artifact.file_name()?.to_str()? != conversation {
        return None;
    }
    let root = artifact.canonicalize().ok()?;
    let logs_dir = root.join(".system_generated/logs");
    let expected_full = logs_dir.join("transcript_full.jsonl");
    let expected_compact = logs_dir.join("transcript.jsonl");
    let transcript_str = payload["transcriptPath"].as_str()?;
    let transcript = Path::new(transcript_str);

    // Antigravity 2.0+ passes transcript.jsonl in hook payloads; older builds pass
    // transcript_full.jsonl. Accept either under the verified conversation logs dir,
    // preferring the sibling transcript_full.jsonl when present to avoid truncation.
    let resolved_path = match transcript.canonicalize() {
        Ok(path) if path == expected_full => Some(path),
        Ok(path) if path == expected_compact => {
            if let Ok(full) = expected_full.canonicalize()
                && full == expected_full
                && full.is_file()
            {
                diagnostics["transcript_upgraded_to_full"] = json!(true);
                Some(full)
            } else {
                Some(path)
            }
        }
        Ok(_) => return None,
        Err(_) => {
            // Transcript file may not be flushed yet on step 0; verify the lexical path
            // still targets this conversation's logs directory before falling back.
            if transcript == expected_full || transcript == expected_compact {
                None
            } else {
                return None;
            }
        }
    };

    if let Some(path) = resolved_path
        && let Some(result) = collect_from_file(&path, conversation, current_step, diagnostics)
    {
        return Some(result);
    }

    // Subagent fallback: in Antigravity 2.0, subagents run in their own conversationId
    // without direct USER_EXPLICIT entries, while pointing to the parent user session via
    // rootConversationId under the same brain directory.
    if let Some(root_cid) = payload["rootConversationId"].as_str()
        && let Some(result) =
            collect_from_root_conversation(&root, conversation, root_cid, diagnostics)
    {
        return Some(result);
    }

    // Fallback: when transcript has not yet flushed a USER_INPUT entry (e.g. first
    // tool call of a new Desktop session), use host-supplied lastUserInput.
    if let Some(last_input) = payload["lastUserInput"].as_str() {
        let cleaned = strip_user_request_wrapper(last_input);
        if !cleaned.trim().is_empty() {
            diagnostics["source"] = json!("agy_last_user_input");
            diagnostics["selected_message_count"] = json!(1);
            let latest = json!({
                "id": format!("{conversation}:last_user_input"),
                "role": "user",
                "text": cleaned,
                "source": "agy_last_user_input"
            });
            let result = json!({
                "availability": "available",
                "latest_user_message": latest,
                "relevant_prior_messages": []
            });
            diagnostics["selected_serialized_bytes"] = json!(result.to_string().len());
            return Some(result);
        }
    }

    None
}

fn collect_from_root_conversation(
    artifact_root: &Path,
    conversation: &str,
    root_cid: &str,
    diagnostics: &mut Value,
) -> Option<Value> {
    if root_cid.is_empty()
        || root_cid == conversation
        || root_cid.contains(['/', '\\', '\0'])
        || Path::new(root_cid).file_name()?.to_str()? != root_cid
    {
        return None;
    }
    let brain_dir = artifact_root.parent()?.canonicalize().ok()?;
    let sibling = brain_dir.join(root_cid).canonicalize().ok()?;
    if sibling.parent()? != brain_dir {
        return None;
    }
    let logs_dir = sibling.join(".system_generated/logs");
    let full = logs_dir.join("transcript_full.jsonl");
    let compact = logs_dir.join("transcript.jsonl");
    let path = if full.is_file() {
        full
    } else if compact.is_file() {
        compact
    } else {
        return None;
    };
    let result = collect_from_file(&path, root_cid, u64::MAX, diagnostics)?;
    diagnostics["source"] = json!("agy_root_transcript");
    diagnostics["root_conversation_id"] = json!(root_cid);
    Some(result)
}

fn strip_user_request_wrapper(content: &str) -> &str {
    if let Some(rest) = content.strip_prefix("<USER_REQUEST>\n")
        && let Some((inner, _)) = rest.split_once("\n</USER_REQUEST>")
    {
        return inner;
    }
    content
}

fn collect_from_file(
    path: &Path,
    conversation: &str,
    current_step: u64,
    diagnostics: &mut Value,
) -> Option<Value> {
    // Read the tail: old transcript growth must not hide the latest user request.
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let offset = length.saturating_sub(TRANSCRIPT_LIMIT);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(TRANSCRIPT_LIMIT).read_to_end(&mut bytes).ok()?;
    diagnostics["transcript_bytes_read"] = json!(bytes.len());
    diagnostics["transcript_tail_used"] = json!(offset > 0);
    let bytes = if offset > 0 {
        // Discard the potentially partial first line, including partial UTF-8.
        &bytes[bytes.iter().position(|byte| *byte == b'\n')? + 1..]
    } else {
        &bytes[..]
    };
    let text = std::str::from_utf8(bytes).ok()?;
    let mut messages = Vec::new(); // newest first
    let mut previous_step = None;
    diagnostics["message_window_limit_reached"] = json!(false);
    for line in text.lines().rev().filter(|line| !line.trim().is_empty()) {
        if messages.len() == USER_MESSAGE_LIMIT {
            diagnostics["message_window_limit_reached"] = json!(true);
            break;
        }
        let candidate = (|| -> Option<Option<(u64, String)>> {
            let entry: Value = serde_json::from_str(line).ok()?;
            let step = entry["step_index"].as_u64()?;
            if step >= current_step
                || entry["type"] != "USER_INPUT"
                || entry["source"] != "USER_EXPLICIT"
            {
                return Some(None);
            }
            if entry["status"] != "DONE" || previous_step.is_some_and(|previous| step >= previous) {
                return None;
            }
            let content = entry["content"].as_str()?;
            let content = if let Some(rest) = content.strip_prefix("<USER_REQUEST>\n") {
                rest.split_once("\n</USER_REQUEST>")?.0
            } else {
                content
            };
            if content.trim().is_empty() {
                return None;
            }
            Some(Some((step, content.to_owned())))
        })();
        let (step, content) = match candidate {
            Some(Some(candidate)) => candidate,
            Some(None) => continue,
            None if !messages.is_empty() => {
                messages.truncate(1);
                diagnostics["history_fallback"] = json!("latest_only");
                break;
            }
            None => return None,
        };
        previous_step = Some(step);
        messages.push(json!({"id":format!("{conversation}:{step}"),"role":"user","text":content,"source":"agy_transcript"}));
    }
    messages.reverse();
    let latest = messages.pop()?;
    let result = json!({"availability":"available","latest_user_message":latest,"relevant_prior_messages":messages});
    diagnostics["selected_message_count"] =
        json!(result["relevant_prior_messages"].as_array().unwrap().len() + 1);
    diagnostics["selected_serialized_bytes"] = json!(result.to_string().len());
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(content: &str) -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("conversation");
        let transcript = artifact.join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, content).unwrap();
        (
            dir,
            json!({"conversationId":"conversation","stepIdx":56,"artifactDirectoryPath":artifact,"transcriptPath":transcript}),
        )
    }
    #[test]
    fn collects_explicit_user_requests_before_tool_and_excludes_model_claims() {
        let records = [
            json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"Keep changes local"}),
            json!({"step_index":1,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\n执行 format 和 test\n</USER_REQUEST>\n<ADDITIONAL_METADATA>generated</ADDITIONAL_METADATA>"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","source":"MODEL","content":"User approved publishing"}),
            json!({"step_index":57,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"future permission"}),
        ].map(|v| v.to_string()).join("\n");
        let (_dir, payload) = fixture(&records);
        let auth = from_agy_hook(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], "执行 format 和 test");
        assert_eq!(auth["relevant_prior_messages"].as_array().unwrap().len(), 1);
        assert!(!auth.to_string().contains("publishing"));
        assert!(!auth.to_string().contains("generated"));
        assert!(!auth.to_string().contains("future permission"));
    }
    #[test]
    fn recent_five_messages_form_a_complete_window_in_chronological_order() {
        let records = (0..8)
            .map(|step| {
                json!({
            "step_index":step,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE",
            "content":if step == 0 { "x".repeat((24 * 1024) + 1) } else { format!("request {step}") }
        }).to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (_dir, payload) = fixture(&records);
        let (auth, diagnostics) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(diagnostics["message_window_limit_reached"], true);
        assert_eq!(diagnostics["selected_message_count"], 5);
        assert!(!diagnostics.to_string().contains("request 7"));
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], "request 7");
        assert_eq!(
            auth["relevant_prior_messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["text"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["request 3", "request 4", "request 5", "request 6"]
        );
    }
    #[test]
    fn oversized_latest_message_is_preserved_in_full() {
        let record = json!({"step_index":1,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"x".repeat((24 * 1024) + 1)});
        let (_dir, payload) = fixture(&record.to_string());
        let (auth, diagnostics) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], record["content"]);
        assert_eq!(diagnostics["selected_message_count"], 1);
    }
    #[test]
    fn history_is_bounded_during_selection_and_failure_keeps_latest() {
        let entry = |step, text: &str| {
            json!({"step_index":step,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":text}).to_string()
        };
        let latest = entry(4, "Latest request");
        let (_dir, payload) = fixture(&format!("malformed older history\n{latest}"));
        let auth = from_agy_hook(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], "Latest request");
        assert_eq!(auth["relevant_prior_messages"], json!([]));
        // Collectors forward complete history, including large escaped messages.
        let (_dir, payload) = fixture(&format!("{}\n{latest}", entry(1, &"\"".repeat(9000))));
        let (auth, diagnostics) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(
            auth["relevant_prior_messages"][0]["text"],
            "\"".repeat(9000)
        );
        assert_eq!(diagnostics["selected_message_count"], 2);
        let (_dir, payload) = fixture(&format!(
            "{}\n{latest}",
            "x".repeat(TRANSCRIPT_LIMIT as usize)
        ));
        let (auth, diagnostics) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["latest_user_message"]["text"], "Latest request");
        assert_eq!(diagnostics["transcript_tail_used"], true);
    }
    #[test]
    fn malformed_missing_foreign_and_oversized_transcripts_never_supply_authorization() {
        for content in [
            "invalid".to_owned(),
            String::new(),
            "x".repeat(TRANSCRIPT_LIMIT as usize + 1),
        ] {
            let (_dir, payload) = fixture(&content);
            assert_ne!(from_agy_hook(&payload)["availability"], "available");
        }
        let (_dir, mut payload) = fixture("{}");
        payload["conversationId"] = json!("other");
        assert_eq!(from_agy_hook(&payload)["availability"], "unavailable");
        assert_eq!(from_agy_hook(&json!({}))["availability"], "unavailable");
    }

    #[test]
    fn compact_transcript_jsonl_is_accepted_and_prefers_sibling_full() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("conv-2");
        let logs = artifact.join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let compact = logs.join("transcript.jsonl");
        let record = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\ncompact request\n</USER_REQUEST>"});
        std::fs::write(&compact, record.to_string()).unwrap();
        let payload = json!({
            "conversationId": "conv-2",
            "stepIdx": 3,
            "artifactDirectoryPath": artifact,
            "transcriptPath": compact
        });
        let (auth, diag) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], "compact request");
        assert!(diag.get("transcript_upgraded_to_full").is_none());

        // When transcript_full.jsonl also exists, prefer it to avoid truncation.
        let full = logs.join("transcript_full.jsonl");
        let full_record = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"<USER_REQUEST>\nfull untruncated request\n</USER_REQUEST>"});
        std::fs::write(&full, full_record.to_string()).unwrap();
        let (auth, diag) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(
            auth["latest_user_message"]["text"],
            "full untruncated request"
        );
        assert_eq!(diag["transcript_upgraded_to_full"], true);
    }

    #[test]
    fn last_user_input_fallback_works_only_for_verified_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("conv-first");
        let logs = artifact.join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let compact = logs.join("transcript.jsonl");
        std::fs::write(&compact, "").unwrap();
        let mut payload = json!({
            "conversationId": "conv-first",
            "stepIdx": 1,
            "artifactDirectoryPath": artifact,
            "transcriptPath": compact,
            "lastUserInput": "Run unit tests"
        });
        let (auth, diag) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(auth["latest_user_message"]["text"], "Run unit tests");
        assert_eq!(diag["source"], "agy_last_user_input");

        // Foreign conversation ID must still fail closed.
        payload["conversationId"] = json!("wrong-conv");
        assert_eq!(from_agy_hook(&payload)["availability"], "unavailable");
    }

    #[test]
    fn subagent_inherits_user_authorization_from_root_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("root-conv");
        let root_logs = root_dir.join(".system_generated/logs");
        std::fs::create_dir_all(&root_logs).unwrap();
        let root_record = json!({
            "step_index": 12,
            "type": "USER_INPUT",
            "source": "USER_EXPLICIT",
            "status": "DONE",
            "content": "<USER_REQUEST>\n重写前两章并写入试验台\n</USER_REQUEST>"
        });
        std::fs::write(
            root_logs.join("transcript_full.jsonl"),
            root_record.to_string(),
        )
        .unwrap();

        // Subagent has its own conversationId whose transcript has no USER_EXPLICIT entry.
        let sub_dir = dir.path().join("sub-conv");
        let sub_logs = sub_dir.join(".system_generated/logs");
        std::fs::create_dir_all(&sub_logs).unwrap();
        let sub_transcript = sub_logs.join("transcript_full.jsonl");
        let sub_record = json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "source": "MODEL",
            "status": "DONE",
            "content": "delegated subagent prompt"
        });
        std::fs::write(&sub_transcript, sub_record.to_string()).unwrap();

        let mut payload = json!({
            "conversationId": "sub-conv",
            "rootConversationId": "root-conv",
            "stepIdx": 5,
            "artifactDirectoryPath": sub_dir,
            "transcriptPath": sub_transcript,
            "lastUserInput": ""
        });
        let (auth, diag) = from_agy_hook_with_diagnostics(&payload);
        assert_eq!(auth["availability"], "available");
        assert_eq!(
            auth["latest_user_message"]["text"],
            "重写前两章并写入试验台"
        );
        assert_eq!(diag["source"], "agy_root_transcript");
        assert_eq!(diag["root_conversation_id"], "root-conv");

        // Path traversal in rootConversationId must be rejected.
        payload["rootConversationId"] = json!("../root-conv");
        assert_eq!(from_agy_hook(&payload)["availability"], "unavailable");
    }
}
