//! `allowed-tools` enforcement.
//!
//! A skill may declare which tools it needs. The declaration is metadata, not a
//! permission system: it can only *narrow* what the model reaches while that
//! skill is the most recently activated one, and the harness's own hooks and
//! tool runtime stay authoritative. Enforcement is off unless
//! [`super::SkillConfig::enforce_allowed_tools`] turns it on.

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult};
use tokio_util::sync::CancellationToken;

use super::registry::SkillRuntime;
use super::tool::SKILL_TOOL_NAME;

/// Blocks tool calls a skill did not declare.
pub struct SkillToolGuard {
    runtime: Arc<SkillRuntime>,
}

impl std::fmt::Debug for SkillToolGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillToolGuard").finish_non_exhaustive()
    }
}

impl SkillToolGuard {
    /// Creates the guard over a skill runtime.
    #[must_use]
    pub fn new(runtime: Arc<SkillRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl BeforeToolCallHook for SkillToolGuard {
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        _cancel: CancellationToken,
    ) -> Option<BeforeToolCallResult> {
        if !self.runtime.config().enforce_allowed_tools {
            return None;
        }
        let (skill, allowed) = self.runtime.allowed_tools_constraint()?;
        let called = &context.tool_call.name;
        // The skill tool stays reachable, otherwise a narrowing skill could not
        // be switched off or a second skill loaded.
        if called == SKILL_TOOL_NAME || allowed.iter().any(|name| name == called) {
            return None;
        }
        Some(BeforeToolCallResult::blocked(format!(
            "the `{skill}` skill declares allowed-tools ({}), so `{called}` is blocked while it is \
             active; deactivate the skill to widen the tool set",
            allowed.join(", ")
        )))
    }
}

/// Runs several `beforeToolCall` hooks in order; the first block wins.
///
/// The composition layer can install its own guard, and skill enforcement must
/// not replace it, so the two are chained rather than one silently winning.
pub struct ChainedBeforeToolCall {
    hooks: Vec<Arc<dyn BeforeToolCallHook>>,
}

impl std::fmt::Debug for ChainedBeforeToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainedBeforeToolCall")
            .field("hooks", &self.hooks.len())
            .finish()
    }
}

impl ChainedBeforeToolCall {
    /// Chains hooks, run in the given order.
    #[must_use]
    pub fn new(hooks: Vec<Arc<dyn BeforeToolCallHook>>) -> Self {
        Self { hooks }
    }
}

#[async_trait]
impl BeforeToolCallHook for ChainedBeforeToolCall {
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        cancel: CancellationToken,
    ) -> Option<BeforeToolCallResult> {
        for hook in &self.hooks {
            if let Some(result) = hook.before_tool_call(context, cancel.clone()).await
                && result.block
            {
                return Some(result);
            }
        }
        None
    }
}
