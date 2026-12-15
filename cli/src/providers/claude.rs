use super::AgentProvider;
use crate::chat::{ChatEvent, ToolResult, ToolUse};
use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub struct ClaudeProvider;

impl AgentProvider for ClaudeProvider {
    fn agent(&self) -> &'static str {
        "claude"
    }

    fn history(&self, session: &str, workspace: &Path) -> Result<Vec<ChatEvent>> {
        read_history(&claude_home()?, session, workspace)
    }

    fn write_history(
        &self,
        history: &[ChatEvent],
        session: Option<&str>,
        workspace: &Path,
    ) -> Result<String> {
        write_history(&claude_home()?, history, session, workspace)
    }
}

fn claude_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Ok(home.into());
    }
    let home = std::env::home_dir()
        .context("could not determine the home directory; set CLAUDE_CONFIG_DIR")?;
    Ok(home.join(".claude"))
}

/// Claude Code stores each workspace's sessions in a directory named after its path,
/// with every non-alphanumeric character replaced by `-`.
fn project_dir(home: &Path, workspace: &Path) -> Result<PathBuf> {
    let workspace = workspace.canonicalize()?;
    let name: String = workspace
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Ok(home.join("projects").join(name))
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

fn is_name_record(record: &Value) -> bool {
    matches!(record["type"].as_str(), Some("custom-title" | "agent-name"))
}

/// The latest name given with `/rename`, if any.
fn session_name(path: &Path) -> Result<Option<String>> {
    let mut name = None;
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if !line.contains("\"custom-title\"") {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<Value>(&line)
            && record["type"] == "custom-title"
            && let Some(title) = record["customTitle"].as_str()
        {
            name = Some(title.to_owned());
        }
    }
    Ok(name)
}

fn find_session(home: &Path, session: &str, workspace: &Path) -> Result<PathBuf> {
    let directory = project_dir(home, workspace)?;
    let by_id = directory.join(format!("{session}.jsonl"));
    if by_id.is_file() {
        return Ok(by_id);
    }
    let mut matches = Vec::new();
    if directory.exists() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_file()
                && path.extension().is_some_and(|ext| ext == "jsonl")
                && session_name(&path)?.as_deref() == Some(session)
            {
                matches.push(path);
            }
        }
    }
    match matches.len() {
        0 => bail!(
            "Claude session {session:?} not found in {}",
            workspace.display()
        ),
        1 => Ok(matches.remove(0)),
        _ => bail!("multiple Claude sessions named {session:?}; use a session ID"),
    }
}

fn session_id(path: &Path) -> Result<String> {
    Ok(path
        .file_stem()
        .context("Claude transcript has no file name")?
        .to_string_lossy()
        .into_owned())
}

/// Returns the active conversation: the chain of parents from the last main-thread
/// message. This drops rewound branches, sidechains and history before a compaction.
fn active_chain(records: &[Value]) -> Vec<&Value> {
    let by_uuid: HashMap<&str, &Value> = records
        .iter()
        .filter_map(|record| Some((record["uuid"].as_str()?, record)))
        .collect();
    let leaf = records.iter().rev().find(|record| {
        matches!(record["type"].as_str(), Some("user" | "assistant"))
            && record["isSidechain"] != true
    });
    let mut chain = Vec::new();
    let mut current = leaf;
    while let Some(record) = current {
        chain.push(record);
        current = record["parentUuid"]
            .as_str()
            .and_then(|parent| by_uuid.get(parent).copied());
    }
    chain.reverse();
    chain
}

fn text_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing Claude {key}"))
}

fn decode_record(record: &Value, events: &mut Vec<ChatEvent>) -> Result<()> {
    if record["isMeta"] == true {
        return Ok(());
    }
    let content = &record["message"]["content"];
    match (record["type"].as_str(), content) {
        (Some("user"), Value::String(text)) => events.push(ChatEvent::UserMessage(text.clone())),
        (Some("user"), Value::Array(blocks)) => {
            let mut texts = Vec::new();
            for block in blocks {
                match block["type"].as_str() {
                    Some("text") => texts.push(text_content(&block["text"])),
                    Some("tool_result") => events.push(ChatEvent::ToolResult(ToolResult {
                        tool_use_id: required_string(block, "tool_use_id")?.into(),
                        output: text_content(&block["content"]),
                        is_error: block["is_error"].as_bool().unwrap_or(false),
                    })),
                    _ => {}
                }
            }
            if !texts.is_empty() {
                events.push(ChatEvent::UserMessage(texts.join("\n")));
            }
        }
        (Some("assistant"), Value::Array(blocks)) => {
            let intermediate = record["syncAgent"]["intermediate"].as_bool();
            for block in blocks {
                match block["type"].as_str() {
                    // Claude does not label text as commentary; `classify_text` decides
                    // later unless Sync Agent recorded the original label.
                    Some("text") => {
                        let text = text_content(&block["text"]);
                        events.push(if intermediate == Some(true) {
                            ChatEvent::Intermediate(text)
                        } else {
                            ChatEvent::AssistantMessage(text)
                        });
                    }
                    Some("thinking") => {
                        // Redacted or omitted thinking cannot be represented as readable text.
                        let text = text_content(&block["thinking"]);
                        if !text.is_empty() {
                            events.push(ChatEvent::Intermediate(text));
                        }
                    }
                    Some("tool_use") => events.push(ChatEvent::ToolUse(ToolUse {
                        id: required_string(block, "id")?.into(),
                        name: required_string(block, "name")?.into(),
                        input: block["input"]
                            .as_object()
                            .cloned()
                            .context("Claude tool input must be a JSON object")?,
                    })),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Assistant text that is followed by more assistant activity in the same turn is
/// commentary; only the turn's closing text is the final answer.
fn classify_text(events: &mut [ChatEvent], labelled: &[bool]) {
    let mut turn_continues = false;
    for (event, labelled) in events.iter_mut().zip(labelled).rev() {
        match event {
            ChatEvent::UserMessage(_) => turn_continues = false,
            ChatEvent::AssistantMessage(text) => {
                if turn_continues && !labelled {
                    *event = ChatEvent::Intermediate(std::mem::take(text));
                }
                turn_continues = true;
            }
            _ => turn_continues = true,
        }
    }
}

fn read_history(home: &Path, session: &str, workspace: &Path) -> Result<Vec<ChatEvent>> {
    let path = find_session(home, session, workspace)?;
    let records = read_records(&path)?;
    let mut events = Vec::new();
    let mut labelled = Vec::new();
    for record in active_chain(&records) {
        let start = events.len();
        decode_record(record, &mut events)?;
        let is_labelled = record["syncAgent"]["intermediate"].is_boolean();
        labelled.resize(start, false);
        labelled.resize(events.len(), is_labelled);
    }
    classify_text(&mut events, &labelled);
    Ok(events)
}

fn encode_message(event: &ChatEvent) -> (&'static str, Value) {
    let assistant = |content: Value, stop_reason: &str| {
        json!({
            "id": format!("msg_{}", Uuid::new_v4().simple()), "type": "message",
            "role": "assistant", "model": "<synthetic>", "content": [content],
            "stop_reason": stop_reason, "stop_sequence": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}
        })
    };
    match event {
        ChatEvent::UserMessage(text) => ("user", json!({"role": "user", "content": text})),
        ChatEvent::AssistantMessage(text) | ChatEvent::Intermediate(text) => (
            "assistant",
            assistant(json!({"type": "text", "text": text}), "end_turn"),
        ),
        ChatEvent::ToolUse(tool) => (
            "assistant",
            assistant(
                json!({"type": "tool_use", "id": tool.id, "name": tool.name, "input": tool.input}),
                "tool_use",
            ),
        ),
        ChatEvent::ToolResult(result) => (
            "user",
            json!({"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": result.tool_use_id,
                "content": result.output, "is_error": result.is_error
            }]}),
        ),
    }
}

fn write_history(
    home: &Path,
    history: &[ChatEvent],
    session: Option<&str>,
    workspace: &Path,
) -> Result<String> {
    let cwd = workspace.canonicalize()?;
    let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let (path, id, kept) = if let Some(session) = session {
        let path = find_session(home, session, workspace)?;
        let id = session_id(&path)?;
        // The session name lives in the transcript, so keep it across the overwrite.
        let names: Vec<Value> = read_records(&path)?
            .into_iter()
            .filter(is_name_record)
            .collect();
        (path, id, names)
    } else {
        let id = Uuid::new_v4().to_string();
        let path = project_dir(home, workspace)?.join(format!("{id}.jsonl"));
        (path, id, Vec::new())
    };
    let parent = path
        .parent()
        .context("Claude transcript has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut file = NamedTempFile::new_in(parent)?;
    let mut parent_uuid: Option<String> = None;
    for event in history {
        let (kind, message) = encode_message(event);
        let uuid = Uuid::new_v4().to_string();
        let mut record = json!({
            "parentUuid": parent_uuid, "isSidechain": false, "userType": "external",
            "cwd": cwd, "sessionId": id, "version": env!("CARGO_PKG_VERSION"),
            "type": kind, "message": message, "uuid": uuid, "timestamp": timestamp
        });
        // Claude has no commentary label; record it so it survives a round trip.
        match event {
            ChatEvent::Intermediate(_) => record["syncAgent"] = json!({"intermediate": true}),
            ChatEvent::AssistantMessage(_) => record["syncAgent"] = json!({"intermediate": false}),
            _ => {}
        }
        serde_json::to_writer(&mut file, &record)?;
        writeln!(file)?;
        parent_uuid = Some(uuid);
    }
    for record in kept {
        serde_json::to_writer(&mut file, &record)?;
        writeln!(file)?;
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

    fn append(home: &Path, id: &str, workspace: &Path, records: &[Value]) -> Result<()> {
        let path = find_session(home, id, workspace)?;
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        for record in records {
            writeln!(file, "{record}")?;
        }
        Ok(())
    }

    fn title(id: &str, name: &str) -> Value {
        json!({"type": "custom-title", "customTitle": name, "sessionId": id})
    }

    #[test]
    fn creates_and_round_trips_a_session() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let history = sample_history();
        let id = write_history(home.path(), &history, None, workspace.path())?;
        assert!(Uuid::parse_str(&id).is_ok());
        assert!(
            project_dir(home.path(), workspace.path())?
                .join(format!("{id}.jsonl"))
                .is_file()
        );
        assert_eq!(read_history(home.path(), &id, workspace.path())?, history);
        assert!(super::super::get("claude").is_some());
        Ok(())
    }

    #[test]
    fn overwrites_by_id_or_latest_name_and_keeps_session_id() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &sample_history(), None, workspace.path())?;
        append(
            home.path(),
            &id,
            workspace.path(),
            &[title(&id, "old name"), title(&id, "current name")],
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
            read_history(home.path(), "current name", workspace.path())?,
            replacement
        );
        assert!(read_history(home.path(), "old name", workspace.path()).is_err());
        assert_eq!(
            write_history(home.path(), &[], Some(&id), workspace.path())?,
            id
        );
        assert!(read_history(home.path(), &id, workspace.path())?.is_empty());
        assert_eq!(
            fs::read_dir(project_dir(home.path(), workspace.path())?)?.count(),
            1
        );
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
        append(
            home.path(),
            &id,
            workspace.path(),
            &[title(&id, "duplicate")],
        )?;
        append(
            home.path(),
            &other_id,
            workspace.path(),
            &[title(&other_id, "duplicate")],
        )?;
        assert!(read_history(home.path(), "duplicate", workspace.path()).is_err());
        Ok(())
    }

    #[test]
    fn reads_native_active_branch_and_classifies_commentary() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &[], None, workspace.path())?;
        let record = |uuid: &str, parent: Option<&str>, kind: &str, content: Value| {
            json!({"uuid": uuid, "parentUuid": parent, "isSidechain": false,
                   "type": kind, "message": {"role": kind, "content": content}})
        };
        append(
            home.path(),
            &id,
            workspace.path(),
            &[
                record("1", None, "user", json!("hello")),
                record(
                    "2",
                    Some("1"),
                    "assistant",
                    json!([{"type": "text", "text": "rewound"}]),
                ),
                json!({"uuid": "3", "parentUuid": "1", "type": "attachment"}),
                json!({"uuid": "4", "parentUuid": "3", "type": "user", "isMeta": true,
                       "message": {"role": "user", "content": "caveat"}}),
                record(
                    "5",
                    Some("4"),
                    "assistant",
                    json!([
                        {"type": "thinking", "thinking": "thinking", "signature": "sig"},
                        {"type": "redacted_thinking", "data": "opaque"},
                        {"type": "text", "text": "let me check"},
                        {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "pwd"}}
                    ]),
                ),
                record(
                    "6",
                    Some("5"),
                    "user",
                    json!([{"type": "tool_result", "tool_use_id": "toolu_1",
                        "content": [{"type": "text", "text": "/tmp"}]}]),
                ),
                record(
                    "7",
                    Some("6"),
                    "assistant",
                    json!([{"type": "text", "text": "in /tmp"}]),
                ),
                json!({"uuid": "8", "parentUuid": "7", "isSidechain": true, "type": "user",
                       "message": {"role": "user", "content": "subagent"}}),
            ],
        )?;
        let events = read_history(home.path(), &id, workspace.path())?;
        assert_eq!(events.len(), 6);
        assert_eq!(events[0], ChatEvent::UserMessage("hello".into()));
        assert_eq!(events[1], ChatEvent::Intermediate("thinking".into()));
        assert_eq!(events[2], ChatEvent::Intermediate("let me check".into()));
        assert!(matches!(&events[3], ChatEvent::ToolUse(tool) if tool.input["command"] == "pwd"));
        assert!(
            matches!(&events[4], ChatEvent::ToolResult(result) if result.output == "/tmp" && !result.is_error)
        );
        assert_eq!(events[5], ChatEvent::AssistantMessage("in /tmp".into()));
        Ok(())
    }

    #[test]
    fn reports_corrupt_transcripts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let id = write_history(home.path(), &[], None, workspace.path())?;
        let path = find_session(home.path(), &id, workspace.path())?;
        writeln!(
            fs::OpenOptions::new().append(true).open(path)?,
            "invalid json"
        )?;
        assert!(read_history(home.path(), &id, workspace.path()).is_err());
        Ok(())
    }
}
