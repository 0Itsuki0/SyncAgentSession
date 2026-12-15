pub mod claude;
pub mod codex;

use crate::chat::ChatEvent;
use anyhow::Result;
use std::path::Path;

pub trait AgentProvider: Send + Sync {
    fn agent(&self) -> &'static str;

    fn history(&self, session_id_or_name: &str, workspace: &Path) -> Result<Vec<ChatEvent>>;

    /// Replaces a session's history, creating a session when the target is absent.
    /// Returns the destination session ID.
    fn write_history(
        &self,
        history: &[ChatEvent],
        session_id_or_name: Option<&str>,
        workspace: &Path,
    ) -> Result<String>;
}

pub static ALL: &[&dyn AgentProvider] = &[&claude::ClaudeProvider, &codex::CodexProvider];

pub fn get(agent: &str) -> Option<&'static dyn AgentProvider> {
    ALL.iter()
        .copied()
        .find(|provider| provider.agent() == agent)
}
