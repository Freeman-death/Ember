use super::{Session, SessionError};
use crate::provider::{DynamicModelSource, OPENROUTER_PROVIDER_ID};
use crate::store::SqliteStoreError;
use crate::tui::{HistoryMessage, UiEvent};
use async_trait::async_trait;
use infinity_agent_core::message::InfinityMessage;
use infinity_agent_core::system::{ModelSource, ResolvedModel};
use infinity_agent_core::ThreadId;
use infinity_provider_protocol::message::{AssistantContent, UserContent};
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ErrorClass, ModelEntry, ModelProvider, ModelStream,
};
use std::future::Future;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, TryLockError,
};
use std::time::{Duration, Instant};

pub(crate) const MISSING_CREDENTIALS: &str =
    "OpenRouter configuration needed. Set OPENROUTER_API_KEY and restart Ember, or use --fake.";
const CATALOG: &str =
    "Provider catalog unavailable. Check connectivity or choose another provider.";
const NETWORK: &str = "Provider connection failed. Check connectivity, then retry.";
const REJECTED: &str =
    "Provider rejected the request. Check credentials and model access, then retry.";
const TIMED_OUT: &str = "Provider request timed out. Check connectivity, then retry.";
const CANCELLED: &str = "Cancelled";

#[derive(Clone)]
pub(super) struct ActiveTurn {
    pub(super) root: String,
    pub(super) interrupt: Arc<AtomicBool>,
    pub(super) deadline: Option<Instant>,
}

#[derive(Clone, Default)]
pub(super) struct InteractiveControl(Arc<Mutex<Option<ActiveTurn>>>);

impl InteractiveControl {
    pub(super) fn active_for(&self, thread: &str) -> Option<ActiveTurn> {
        self.0
            .lock()
            .ok()?
            .as_ref()
            .filter(|turn| turn.root == thread)
            .cloned()
    }

    pub(super) fn set(&self, turn: Option<ActiveTurn>) {
        if let Ok(mut active) = self.0.lock() {
            *active = turn;
        }
    }
}

impl ActiveTurn {
    async fn wait_for_stop(&self) -> &'static str {
        loop {
            if self.interrupt.load(Ordering::SeqCst) {
                return CANCELLED;
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return TIMED_OUT;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn or_stop<T>(&self, operation: impl Future<Output = T>) -> Result<T, &'static str> {
        tokio::select! {
            biased;
            reason = self.wait_for_stop() => Err(reason),
            result = operation => Ok(result),
        }
    }
}

/// Scope cancellation to the active interactive root. Worker and plain
/// sessions get the unchanged model source and accounting provider.
pub(super) struct InteractiveModelSource {
    pub(super) source: DynamicModelSource,
    pub(super) control: InteractiveControl,
}

#[async_trait(?Send)]
impl ModelSource for InteractiveModelSource {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<ResolvedModel, Box<dyn std::error::Error + Send + Sync>> {
        let Some(turn) = self.control.active_for(thread_id.as_str()) else {
            return self.source.resolve(thread_id).await;
        };
        let lookup = tokio::time::timeout(Duration::from_secs(8), self.source.resolve(thread_id));
        let mut model = turn
            .or_stop(lookup)
            .await?
            .map_err(|_| CATALOG)?
            .map_err(|_| CATALOG)?;
        model.provider = Arc::new(InteractiveProvider {
            inner: model.provider,
            turn,
        });
        Ok(model)
    }
}

struct InteractiveProvider {
    inner: Arc<dyn ModelProvider>,
    turn: ActiveTurn,
}

fn provider_failure(error: &CompletionError) -> CompletionError {
    match error.class() {
        ErrorClass::ContextOverflow => CompletionError::provider(
            ErrorClass::ContextOverflow,
            "The prompt exceeds the model context. Shorten it and retry.",
        ),
        ErrorClass::Transient => fatal(NETWORK),
        ErrorClass::Throttled => fatal("Provider rate limit reached. Wait, then retry."),
        ErrorClass::Fatal => fatal(REJECTED),
    }
}

fn fatal(message: &'static str) -> CompletionError {
    CompletionError::provider(ErrorClass::Fatal, message)
}

#[async_trait]
impl ModelProvider for InteractiveProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        self.inner.list_models().await
    }

    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        use futures_util::StreamExt;
        let mut stream = self
            .turn
            .or_stop(self.inner.invoke_model(model_id, request))
            .await
            .map_err(fatal)?
            .map_err(|error| provider_failure(&error))?;
        let turn = self.turn.clone();
        Ok(Box::pin(async_stream::stream! {
            loop {
                match turn.or_stop(stream.next()).await {
                    Ok(Some(Ok(item))) => yield Ok(item),
                    Ok(Some(Err(error))) => {
                        yield Err(provider_failure(&error));
                        break;
                    }
                    Ok(None) => break,
                    Err(reason) => {
                        yield Err(fatal(reason));
                        break;
                    }
                }
            }
        }))
    }
}

pub(super) fn interactive_error(text: &str) -> Option<String> {
    let message = text.strip_prefix("Error: ")?;
    let message = message.strip_prefix("ProviderError: ").unwrap_or(message);
    let message = match message {
        CATALOG
        | NETWORK
        | REJECTED
        | TIMED_OUT
        | CANCELLED
        | "Provider rate limit reached. Wait, then retry."
        | "The prompt exceeds the model context. Shorten it and retry." => message,
        "Stream ended unexpectedly" => NETWORK,
        _ => "Turn failed. Check the provider and try again.",
    };
    Some(message.to_owned())
}

fn idle_system<'a>(
    slot: &'a super::SystemSlot,
    db: &crate::store::Db,
    root: &str,
) -> Result<std::sync::MutexGuard<'a, Option<super::EmberSystem>>, SessionError> {
    let guard = match slot.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return Err("Session is busy. Try again.".into()),
        Err(TryLockError::Poisoned(_)) => return Err("Session is unavailable.".into()),
    };
    let system = guard.as_ref().ok_or("Session is unavailable.")?;
    if !system.is_idle() || !db.open_children_of_root(root)?.is_empty() {
        return Err("Wait for this session's work to finish before switching.".into());
    }
    Ok(guard)
}

impl Session {
    pub fn tui_provider_notice(&self) -> Option<&'static str> {
        (self.current_selection().provider_id == OPENROUTER_PROVIDER_ID
            && crate::config::resolve_openrouter_key().is_none())
        .then_some(MISSING_CREDENTIALS)
    }

    /// Drive an interactive prompt and emit exactly one appropriate terminal
    /// event. Provider errors carry fixed guidance rather than response bodies.
    pub async fn send_tui_turn(&mut self, prompt: &str) {
        if let Some(message) = self.tui_provider_notice() {
            self.interrupt.store(false, Ordering::SeqCst);
            self.ui_sink.emit(UiEvent::TurnFailed(message.into()));
            return;
        }
        let seconds = self.config.budget.turn_timeout_secs.max(0) as u64;
        self.interactive.set(Some(ActiveTurn {
            root: self.thread_id(),
            interrupt: self.interrupt.clone(),
            deadline: Instant::now().checked_add(Duration::from_secs(seconds)),
        }));
        let result = self.send_and_drive(prompt).await;
        self.interactive.set(None);
        self.interrupt.store(false, Ordering::SeqCst);
        if let Err(error) = result {
            let message = error.to_string();
            let terminal = if message == CANCELLED {
                UiEvent::TurnCancelled
            } else {
                UiEvent::TurnFailed(match error {
                    SessionError::Message { .. } => message,
                    _ => "Turn failed. Try again.".into(),
                })
            };
            self.ui_sink.emit(terminal);
        } else {
            self.ui_sink.emit(UiEvent::TurnFinished);
        }
    }

    pub fn tui_history(&self) -> Result<Vec<HistoryMessage>, SqliteStoreError> {
        Ok(history_text(
            self.db.recent_thread_messages(&self.thread_id())?,
        ))
    }

    pub fn profile_id(&self) -> String {
        self.profile_id.borrow().clone()
    }

    /// Infinity drops idle drivers and resolves their configuration on the
    /// next input. Publish the new selection only between turns, while no
    /// child can still be using the previous prompt.
    pub async fn switch_profile(&mut self, id: &str) -> Result<(), SessionError> {
        let _guard = idle_system(&self.system_slot, &self.db, &self.thread_id())?;
        self.db.agent_profile(id)?;
        self.db.select_agent_profile(id)?;
        self.profile_id.replace(id.to_owned());
        Ok(())
    }

    /// Only the idle host may activate a different visible root. The budget
    /// supervisor must not abandon live child work during a root change.
    #[allow(clippy::await_holding_lock)]
    pub async fn select_tui_thread(
        &mut self,
        saved: Option<&str>,
    ) -> Result<Vec<HistoryMessage>, SessionError> {
        if saved.is_some_and(|id| id == self.handle.thread_id().as_str()) {
            return Ok(self.tui_history()?);
        }
        let guard = idle_system(&self.system_slot, &self.db, &self.thread_id())?;
        let system = guard.as_ref().ok_or("Session is unavailable.")?;
        let handle = match saved {
            Some(id) if self.db.is_selectable_root(id)? => system
                .thread_handle(&ThreadId::from(id.to_owned()))
                .await?
                .ok_or("Saved session could not be opened.")?,
            Some(_) => return Err("Saved session is unavailable.".into()),
            None => system.thread_builder().launch().await,
        };
        let root_id = handle.thread_id().as_str().to_owned();
        let history = history_text(self.db.recent_thread_messages(&root_id)?);
        if saved.is_some() {
            super::reconcile_children_on_startup(system, &self.db, &root_id).await?;
        }
        let mut root = self
            .supervisor_root
            .lock()
            .map_err(|_| "Session is unavailable.")?;
        let mut settings = self
            .config
            .settings
            .lock()
            .map_err(|_| "Settings are unavailable.")?;
        let mut updated = self.config.load_settings();
        updated.thread_id = Some(root_id.clone());
        self.config.save_settings(&updated)?;
        *settings = updated;
        if let Some(scripted) = &self.scripted {
            scripted.set_root_id(&root_id);
        }
        *root = root_id;
        self.handle = handle;

        Ok(history)
    }
}

fn history_text(messages: Vec<InfinityMessage>) -> Vec<HistoryMessage> {
    let mut rows = Vec::new();
    for message in messages.into_iter().rev() {
        let (is_user, mut text) = match message {
            InfinityMessage::User {
                content: UserContent::Text(text),
            } => (true, text.text),
            InfinityMessage::Assistant {
                content: AssistantContent::Text(text),
            } => (false, text.text),
            _ => continue,
        };
        if let Some((limit, _)) = text.char_indices().nth(8192) {
            text.truncate(limit);
            text.push('…');
        }
        rows.push(HistoryMessage { is_user, text });
        if rows.len() >= 12 {
            break;
        }
    }
    rows.reverse();
    rows
}

#[cfg(test)]
mod tests;
