use super::AgentProvider;
use crate::chat::{ChatEvent, ToolResult, ToolUse};
use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub struct CodexProvider;

impl AgentProvider for CodexProvider {
    fn agent(&self) -> &'static str {
        "codex"
    }

    fn history(&self, session: &str, workspace: &Path) -> Result<Vec<ChatEvent>> {
        read_history(&codex_home()?, session, workspace)
    }

    fn write_history(
        &self,
        history: &[ChatEvent],
        session: Option<&str>,
        workspace: &Path,
    ) -> Result<String> {
        let home = codex_home()?;
        let id = write_history(&home, history, session, workspace)?;
        if let Err(error) = register_session(&home, &id) {
            eprintln!(
                "Warning: session registration failed: {error:#}. \nThe conversation won't appear in Codex's session list. \nResume it with `codex resume <session-id>`."
            );
        }
        Ok(id)
    }
}

fn codex_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME") {
        return Ok(home.into());
    }
    let home =
        std::env::home_dir().context("could not determine the home directory; set CODEX_HOME")?;
    Ok(home.join(".codex"))
}

/// Let Codex index the rollout using its own database schema and configuration.
fn register_session(home: &Path, session: &str) -> Result<()> {
    let mut child = Command::new("codex")
        .args(["app-server", "--stdio"])
        .env("CODEX_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start codex app-server; ensure codex is on PATH")?;

    let result = (|| -> Result<()> {
        let mut input = child.stdin.take().context("missing Codex stdin")?;
        let mut output = BufReader::new(child.stdout.take().context("missing Codex stdout")?);
        let mut request = |id: u64, method: &str, params: Value| -> Result<Value> {
            serde_json::to_writer(
                &mut input,
                &json!({
                    "id": id, "method": method, "params": params
                }),
            )?;
            writeln!(input)?;
            input.flush()?;
            loop {
                let mut line = String::new();
                if output.read_line(&mut line)? == 0 {
                    bail!("Codex app-server exited while handling {method}");
                }
                let response: Value = serde_json::from_str(&line)?;
                // Startup notifications may arrive before the requested response.
                if response["id"] != id {
                    continue;
                }
                if let Some(error) = response.get("error") {
                    bail!("Codex {method} failed: {error}");
                }
                return response
                    .get("result")
                    .cloned()
                    .context("missing Codex result");
            }
        };
        request(
            1,
            "initialize",
            json!({
                "clientInfo": {"name": "sync-agent", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
        )?;
        // Reading by ID repairs missing indexed metadata without starting a model turn.
        request(
            2,
            "thread/read",
            json!({
                "threadId": session, "includeTurns": false
            }),
        )?;
        let listing = request(
            3,
            "thread/list",
            json!({
                "includedThreadIds": [session], "useStateDbOnly": true,
                "currentAccountOnly": false, "limit": 1
            }),
        )?;
        if !listing["data"]
            .as_array()
            .is_some_and(|threads| threads.iter().any(|thread| thread["id"] == session))
        {
            bail!("Codex session {session} is missing from the thread index");
        }
        Ok(())
    })();
    // The app server is needed only for registration, including on error paths.
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn rollout_paths(directory: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            rollout_paths(&entry.path(), paths)?;
        } else if kind.is_file()
            && entry.file_name().to_string_lossy().starts_with("rollout-")
            && entry.path().extension().is_some_and(|ext| ext == "jsonl")
        {
            paths.push(entry.path());
        }
    }
    Ok(())
}

fn read_records(path: &Path) -> Result<Vec<Value>> {
    BufReader::new(File::open(path)?)
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match line {
            Ok(line) if line.trim().is_empty() => None,
            line => Some((index, line)),
        })
        .map(|(index, line)| {
            serde_json::from_str(&line?).with_context(|| {
                format!("invalid JSON in {} at line {}", path.display(), index + 1)
            })
        })
        .collect()
}

fn find_session(home: &Path, session: &str, workspace: &Path) -> Result<(PathBuf, Value)> {
    let workspace = workspace.canonicalize()?;
    let mut names = HashMap::new();
    let index = home.join("session_index.jsonl");
    if index.exists() {
        for entry in read_records(&index)? {
            if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str()) {
                names.insert(id.to_owned(), name.to_owned());
            }
        }
    }
    let mut paths = Vec::new();
    rollout_paths(&home.join("sessions"), &mut paths)?;
    rollout_paths(&home.join("archived_sessions"), &mut paths)?;
    let mut matches = Vec::new();
    for path in paths {
        let mut line = String::new();
        BufReader::new(File::open(&path)?).read_line(&mut line)?;
        let Ok(meta) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if meta["type"] != "session_meta" {
            continue;
        }
        let Some(id) = meta["payload"]["id"].as_str() else {
            continue;
        };
        if id != session && names.get(id).is_none_or(|name| name != session) {
            continue;
        }
        let Some(cwd) = meta["payload"]["cwd"].as_str() else {
            continue;
        };
        if Path::new(cwd).canonicalize().ok().as_ref() == Some(&workspace) {
            if id == session {
                return Ok((path, meta));
            }
            matches.push((path, meta));
        }
    }
    match matches.len() {
        0 => bail!(
            "Codex session {session:?} not found in {}",
            workspace.display()
        ),
        1 => Ok(matches.remove(0)),
        _ => bail!("multiple Codex sessions named {session:?}; use a session ID"),
    }
}

fn text_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing Codex {key}"))
}

fn decode_item(item: &Value) -> Result<Option<ChatEvent>> {
    Ok(match item["type"].as_str() {
        Some("message") => {
            let text = text_content(&item["content"]);
            match item["role"].as_str() {
                Some("user") => Some(ChatEvent::UserMessage(text)),
                Some("assistant") if item["phase"] == "commentary" => {
                    Some(ChatEvent::Intermediate(text))
                }
                Some("assistant") => Some(ChatEvent::AssistantMessage(text)),
                _ => None,
            }
        }
        Some("reasoning") => {
            let summary = text_content(&item["summary"]);
            let text = if summary.is_empty() {
                item.get("content").map(text_content).unwrap_or_default()
            } else {
                summary
            };
            // Encrypted reasoning cannot be represented as readable text.
            (!text.is_empty()).then_some(ChatEvent::Intermediate(text))
        }
        Some("function_call" | "custom_tool_call") => {
            let input = if item["type"] == "function_call" {
                serde_json::from_str::<Value>(required_string(item, "arguments")?)?
                    .as_object()
                    .cloned()
                    .context("Codex function arguments must be a JSON object")?
            } else {
                // Freeform tools have string input rather than JSON arguments.
                serde_json::Map::from_iter([("input".into(), item["input"].clone())])
            };
            Some(ChatEvent::ToolUse(ToolUse {
                id: required_string(item, "call_id")?.into(),
                name: required_string(item, "name")?.into(),
                input,
            }))
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            Some(ChatEvent::ToolResult(ToolResult {
                tool_use_id: required_string(item, "call_id")?.into(),
                output: text_content(&item["output"]),
                // Codex does not have a standard is_error field on response items.
                is_error: item["sync_agent"]["is_error"]
                    .as_bool()
                    .or_else(|| item["output"]["is_error"].as_bool())
                    .unwrap_or(false),
            }))
        }
        _ => None,
    })
}

fn read_history(home: &Path, session: &str, workspace: &Path) -> Result<Vec<ChatEvent>> {
    let (path, _) = find_session(home, session, workspace)?;
    let mut events = Vec::new();
    for record in read_records(&path)? {
        // event_msg records duplicate the transcript in response_item records.
        if record["type"] == "response_item"
            && let Some(event) = decode_item(&record["payload"])?
        {
            events.push(event);
        }
    }
    Ok(events)
}

fn encode_item(event: &ChatEvent) -> Value {
    match event {
        ChatEvent::UserMessage(text) => json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]
        }),
        ChatEvent::AssistantMessage(text) => json!({
            "type": "message", "role": "assistant", "phase": "final_answer",
            "content": [{"type": "output_text", "text": text}]
        }),
        ChatEvent::Intermediate(text) => json!({
            "type": "message", "role": "assistant", "phase": "commentary",
            "content": [{"type": "output_text", "text": text}]
        }),
        ChatEvent::ToolUse(tool) => json!({
            "type": "function_call", "call_id": tool.id, "name": tool.name,
            "arguments": Value::Object(tool.input.clone()).to_string()
        }),
        ChatEvent::ToolResult(result) => json!({
            "type": "function_call_output", "call_id": result.tool_use_id,
            "output": result.output, "sync_agent": {"is_error": result.is_error}
        }),
    }
}

fn display_event(event: &ChatEvent) -> Option<Value> {
    match event {
        ChatEvent::UserMessage(text) => Some(json!({
            "type": "user_message", "message": text,
            "images": [], "local_images": [], "text_elements": []
        })),
        ChatEvent::AssistantMessage(text) => Some(json!({
            "type": "agent_message", "message": text, "phase": "final_answer"
        })),
        ChatEvent::Intermediate(text) => Some(json!({
            "type": "agent_message", "message": text, "phase": "commentary"
        })),
        _ => None,
    }
}

fn write_history(
    home: &Path,
    history: &[ChatEvent],
    session: Option<&str>,
    workspace: &Path,
) -> Result<String> {
    let workspace = workspace.canonicalize()?;
    let now = Utc::now();
    let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let (path, mut meta) = if let Some(session) = session {
        find_session(home, session, &workspace)?
    } else {
        let id = Uuid::new_v4().to_string();
        let path = home
            .join("sessions")
            .join(now.format("%Y/%m/%d").to_string())
            .join(format!(
                "rollout-{}-{id}.jsonl",
                now.format("%Y-%m-%dT%H-%M-%S")
            ));
        (
            path,
            json!({"type": "session_meta", "timestamp": timestamp, "payload": {
                "id": id, "session_id": id, "timestamp": timestamp, "cwd": workspace,
                "originator": "sync-agent", "cli_version": env!("CARGO_PKG_VERSION"),
                "source": "cli", "thread_source": "user", "model_provider": "openai"
            }}),
        )
    };
    // Replacing all records removes paginated context-window bookkeeping.
    // Use Codex's legacy transcript contract for the replacement history.
    meta["payload"]["history_mode"] = json!("legacy");
    meta["payload"]
        .as_object_mut()
        .unwrap()
        .remove("context_window");
    let id = required_string(&meta["payload"], "id")?.to_owned();
    let parent = path
        .parent()
        .context("Codex rollout has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut file = NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut file, &meta)?;
    writeln!(file)?;
    let mut write_record = |kind: &str, payload: Value| -> Result<()> {
        serde_json::to_writer(
            &mut file,
            &json!({
                "timestamp": timestamp, "type": kind, "payload": payload
            }),
        )?;
        writeln!(file)?;
        Ok(())
    };
    let mut turn_id = None;
    for event in history {
        if matches!(event, ChatEvent::UserMessage(_))
            && let Some(id) = turn_id.take()
        {
            write_record("event_msg", json!({"type": "task_complete", "turn_id": id}))?;
        }
        if turn_id.is_none() {
            let id = Uuid::new_v4().to_string();
            write_record(
                "event_msg",
                json!({
                    "type": "task_started", "turn_id": id,
                    "model_context_window": null, "collaboration_mode_kind": "default"
                }),
            )?;
            turn_id = Some(id);
        }
        write_record("response_item", encode_item(event))?;
        // Legacy Codex displays event_msg records; the model consumes response_item.
        if let Some(payload) = display_event(event) {
            write_record("event_msg", payload)?;
        }
        if let ChatEvent::AssistantMessage(text) = event {
            write_record(
                "event_msg",
                json!({
                    "type": "task_complete", "turn_id": turn_id.take(), "last_agent_message": text
                }),
            )?;
        }
    }
    if let Some(id) = turn_id {
        write_record("event_msg", json!({"type": "task_complete", "turn_id": id}))?;
    }
    file.as_file().sync_all()?;
    file.persist(&path)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_history() -> Vec<ChatEvent> {
        vec![
            ChatEvent::UserMessage("hello".into()),
            ChatEvent::Intermediate("checking".into()),
            ChatEvent::ToolUse(ToolUse {
                id: "call-1".into(),
                name: "read_file".into(),
                input: json!({"path": "hello.txt", "options": [true, null, 42]})
                    .as_object()
                    .unwrap()
                    .clone(),
            }),
            ChatEvent::ToolResult(ToolResult {
                tool_use_id: "call-1".into(),
                output: "file missing".into(),
                is_error: true,
            }),
            ChatEvent::AssistantMessage("done".into()),
        ]
    }

    #[test]
    fn creates_and_round_trips_a_session() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let history = sample_history();
        let id = write_history(home.path(), &history, None, workspace.path())?;
        assert!(Uuid::parse_str(&id).is_ok());
        assert_eq!(read_history(home.path(), &id, workspace.path())?, history);
        assert!(super::super::get("codex").is_some());
        assert!(super::super::get("unknown").is_none());
        Ok(())
    }

    #[test]
    fn overwrites_by_id_or_latest_name_and_keeps_session_id() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &sample_history(), None, workspace.path())?;
        fs::write(
            home.path().join("session_index.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"id": id, "thread_name": "old name"}),
                json!({"id": id, "thread_name": "current name"}),
            ),
        )?;
        let replacement = vec![ChatEvent::UserMessage("replacement".into())];
        assert_eq!(
            write_history(
                home.path(),
                &replacement,
                Some("current name"),
                workspace.path()
            )?,
            id
        );
        assert_eq!(
            read_history(home.path(), &id, workspace.path())?,
            replacement
        );
        assert!(read_history(home.path(), "old name", workspace.path()).is_err());
        assert_eq!(
            write_history(home.path(), &[], Some(&id), workspace.path())?,
            id
        );
        assert!(read_history(home.path(), &id, workspace.path())?.is_empty());
        let mut paths = Vec::new();
        rollout_paths(&home.path().join("sessions"), &mut paths)?;
        assert_eq!(paths.len(), 1);
        Ok(())
    }

    #[test]
    fn refuses_wrong_workspace_missing_targets_and_ambiguous_names() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let other_workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &sample_history(), None, workspace.path())?;
        assert!(read_history(home.path(), &id, other_workspace.path()).is_err());
        assert!(write_history(home.path(), &[], Some(&id), other_workspace.path()).is_err());
        assert!(write_history(home.path(), &[], Some("missing"), workspace.path()).is_err());
        assert_eq!(
            read_history(home.path(), &id, workspace.path())?,
            sample_history()
        );
        let other_id = write_history(home.path(), &[], None, workspace.path())?;
        fs::write(
            home.path().join("session_index.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"id": id, "thread_name": "duplicate"}),
                json!({"id": other_id, "thread_name": "duplicate"}),
            ),
        )?;
        assert!(read_history(home.path(), "duplicate", workspace.path()).is_err());
        Ok(())
    }

    #[test]
    fn reads_native_items_without_duplicating_ui_events() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &[], None, workspace.path())?;
        let (path, _) = find_session(home.path(), &id, workspace.path())?;
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        let records = [
            json!({"type": "response_item", "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "hello"}]
            }}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "hello"}}),
            json!({"type": "response_item", "payload": {
                "type": "message", "role": "developer", "content": [{"text": "instructions"}]
            }}),
            json!({"type": "response_item", "payload": {
                "type": "reasoning", "summary": [{"type": "summary_text", "text": "thinking"}]
            }}),
            json!({"type": "response_item", "payload": {
                "type": "reasoning", "summary": [], "encrypted_content": "opaque"
            }}),
            json!({"type": "response_item", "payload": {
                "type": "custom_tool_call", "name": "shell", "call_id": "call-2", "input": "pwd"
            }}),
            json!({"type": "response_item", "payload": {
                "type": "custom_tool_call_output", "call_id": "call-2",
                "output": [{"type": "input_text", "text": "/tmp"}]
            }}),
        ];
        for record in records {
            writeln!(file, "{record}")?;
        }
        let events = read_history(home.path(), &id, workspace.path())?;
        assert_eq!(events.len(), 4);
        assert_eq!(events[0], ChatEvent::UserMessage("hello".into()));
        assert_eq!(events[1], ChatEvent::Intermediate("thinking".into()));
        assert!(matches!(&events[2], ChatEvent::ToolUse(tool) if tool.input["input"] == "pwd"));
        assert!(matches!(&events[3], ChatEvent::ToolResult(result) if result.output == "/tmp"));
        Ok(())
    }

    #[test]
    fn reports_corrupt_transcripts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &[], None, workspace.path())?;
        let (path, _) = find_session(home.path(), &id, workspace.path())?;
        writeln!(
            fs::OpenOptions::new().append(true).open(path)?,
            "invalid json"
        )?;
        assert!(read_history(home.path(), &id, workspace.path()).is_err());
        Ok(())
    }
}
