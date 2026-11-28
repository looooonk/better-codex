use super::BACKEND_ACTION_POLL_INTERVAL;
use super::LocalSlashCommand;
use super::LocalSlashCommandOutcome;
use super::ShellState;
use super::backend::AppShellBackend;
use super::backend_actions::ActionGroup;
use super::composer::MAX_COMPOSER_BYTES;
use super::composer::input_too_large_message;
use crate::legacy_core::config::Config;
use codex_protocol::ThreadId;
use color_eyre::Result;
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::eyre;
use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use tempfile::Builder;

mod bridge;
mod editor;

use editor::VIM_ACTION_ENV;
use editor::VIM_INPUT_ENV;
use editor::VimEditorCommand;
use editor::VimEditorEnvironment;
use editor::build_editor_command;
use editor::resolve_program;
use editor::resolve_vim_editor;

pub(super) const MAX_CONSECUTIVE_APP_SERVER_EVENTS: usize = 32;
pub(super) const MAX_VIM_SUBMISSION_BYTES: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VimInputRequest {
    pub(super) question: Option<(super::user_input::QuestionSource, usize)>,
    seed: String,
    replace_current_draft: bool,
    thread_id: ThreadId,
}

impl VimInputRequest {
    pub(super) fn empty(thread_id: ThreadId) -> Self {
        Self {
            seed: String::new(),
            replace_current_draft: false,
            question: None,
            thread_id,
        }
    }

    pub(super) fn replaced_draft(&self) -> Option<&str> {
        self.replace_current_draft.then_some(self.seed.as_str())
    }

    pub(super) fn thread_id(&self) -> ThreadId {
        self.thread_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VimInputOutcome {
    Submit(String),
    ReturnDraft(String),
    Cancelled,
}

pub(super) enum VimInputWaitOutcome {
    Completed(Result<VimInputOutcome>),
    AppServerDisconnected,
}

pub(super) async fn run(request: VimInputRequest) -> Result<VimInputOutcome> {
    let editor = resolve_vim_editor(&VimEditorEnvironment::current()?)?;
    run_with_editor(request, &editor).await
}

pub(super) async fn wait_while_processing_events<S, F>(
    shell: &mut ShellState,
    app_server: &mut S,
    editor: F,
) -> VimInputWaitOutcome
where
    S: AppShellBackend,
    F: Future<Output = Result<VimInputOutcome>>,
{
    tokio::pin!(editor);
    let mut backend_action_poll = tokio::time::interval(BACKEND_ACTION_POLL_INTERVAL);
    backend_action_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut consecutive_app_server_events = 0;
    loop {
        let user_input_auto_resolution_deadline = shell.next_input_deadline();
        let yield_after_event_burst =
            consecutive_app_server_events >= MAX_CONSECUTIVE_APP_SERVER_EVENTS;
        tokio::select! {
            biased;
            event = app_server.next_event(), if !yield_after_event_burst => {
                let Some(event) = event else {
                    return VimInputWaitOutcome::AppServerDisconnected;
                };
                consecutive_app_server_events += 1;
                if let Err(err) = shell.handle_app_server_event(app_server, event).await {
                    shell.report_action_error("failed to handle app-server event", err);
                }
            }
            _ = tokio::time::sleep_until(
                user_input_auto_resolution_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if user_input_auto_resolution_deadline.is_some() => {
                consecutive_app_server_events = 0;
                shell.resolve_due_inputs(app_server);
            }
            result = &mut editor => return VimInputWaitOutcome::Completed(result),
            _ = backend_action_poll.tick(), if shell.has_action_work() || shell.hidden_sessions().any(ShellState::has_action_work) => {
                consecutive_app_server_events = 0;
                for session in shell.hidden_sessions_mut().filter(|s| s.has_action_work()) {
                    session.poll_session_actions(app_server, super::session_events::Visibility::Background).await;
                }
                shell.poll_session_actions(app_server, super::session_events::Visibility::Foreground).await;
            }
            _ = tokio::task::yield_now(), if yield_after_event_burst => {
                consecutive_app_server_events = 0;
            }
        }
    }
}

async fn run_with_editor(
    request: VimInputRequest,
    editor: &VimEditorCommand,
) -> Result<VimInputOutcome> {
    let temp_dir = Builder::new()
        .prefix("better-codex-vim-")
        .tempdir()
        .wrap_err("failed to create Vim input directory")?;
    let input_path = temp_dir.path().join("input.md");
    let submit_path = temp_dir.path().join("submit");
    let bridge_path = temp_dir.path().join("bridge.vim");
    fs::write(&input_path, request.seed).wrap_err("failed to seed Vim input")?;
    fs::write(&bridge_path, bridge::script()).wrap_err("failed to create Vim bridge")?;

    let mut command = build_editor_command(editor, &bridge_path, &input_path, &submit_path);
    let status = command
        .status()
        .await
        .wrap_err_with(|| format!("failed to launch {}", editor.program.display()))?;

    if !status.success() {
        return Ok(VimInputOutcome::Cancelled);
    }

    let text = read_vim_input(&input_path)?;
    if is_submit_marker(&submit_path)? {
        Ok(VimInputOutcome::Submit(text))
    } else {
        Ok(VimInputOutcome::ReturnDraft(text))
    }
}

fn is_submit_marker(path: &Path) -> Result<bool> {
    match fs::read_to_string(path) {
        Ok(marker) => Ok(matches!(marker.as_str(), "submit" | "submit\n")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).wrap_err("failed to read Vim submission marker"),
    }
}

fn read_vim_input(path: &Path) -> Result<String> {
    let read_limit = MAX_COMPOSER_BYTES.saturating_add(3);
    let mut bytes = Vec::with_capacity(read_limit);
    fs::File::open(path)
        .wrap_err("failed to open Vim input")?
        .take(u64::try_from(read_limit).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .wrap_err("failed to read Vim input")?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.len() > MAX_COMPOSER_BYTES {
        return Err(eyre!(input_too_large_message(bytes.len())));
    }
    String::from_utf8(bytes)
        .map(|text| text.replace("\r\n", "\n"))
        .wrap_err("Vim input was not valid UTF-8")
}

impl ShellState {
    async fn submit_prompt_preserving_draft<S>(
        &mut self,
        app_server: &mut S,
        prompt: String,
    ) -> Result<()>
    where
        S: AppShellBackend,
    {
        let composer_draft = self.composer.submission_text();
        self.slash_command_popup.reset();
        self.composer.set_text(prompt.clone());
        let result = if self.active_turn_id.is_some() {
            self.steer_active_turn(app_server, prompt.clone()).await
        } else {
            self.submit_prompt(app_server, prompt.clone());
            Ok(())
        };
        if !composer_draft.is_empty() {
            if result.is_err() {
                self.composer.set_text(composer_draft);
                self.composer.restore_failed_submission(&prompt);
            } else {
                self.composer.restore_failed_submission(&composer_draft);
            }
        }
        result
    }

    pub(super) async fn dispatch_pending_prompt_submission<S>(
        &mut self,
        app_server: &mut S,
    ) -> Result<()>
    where
        S: AppShellBackend,
    {
        if self.has_pending_backend_action(ActionGroup::TurnStart) {
            return Ok(());
        }
        let Some(prompt) = self.pending_prompt_submission.take() else {
            return Ok(());
        };
        self.submit_prompt_preserving_draft(app_server, prompt)
            .await
    }

    pub(super) fn request_vim_input(&mut self) {
        if self.has_pending_backend_action(ActionGroup::SessionSwitch) {
            self.show_hint("wait for the pending session switch to finish");
            return;
        }
        if self.pending_prompt_submission.is_some() {
            self.show_hint("wait for the pending Vim input to send");
            return;
        }
        self.pending_vim_input = Some(VimInputRequest::empty(self.thread_id));
        self.show_hint("opening Vim input");
    }

    pub(super) fn request_external_editor(&mut self) {
        self.request_vim_input();
        if let Some(request) = self.pending_vim_input.as_mut() {
            if let Some(pending) = &mut self.pending_user_input {
                pending.snooze_auto_resolution();
                request.seed = pending.draft().editor.submission_text();
                request.question = Some((pending.source.clone(), pending.question_position().0));
            } else {
                request.seed = self.composer.submission_text();
                request.replace_current_draft = true;
            }
        }
    }

    pub(super) fn take_vim_input_request(&mut self) -> Option<VimInputRequest> {
        self.pending_vim_input.take()
    }

    pub(super) async fn complete_question_editor<S: AppShellBackend>(
        &mut self,
        thread: ThreadId,
        source: super::user_input::QuestionSource,
        position: usize,
        result: Result<VimInputOutcome>,
        backend: &mut S,
    ) -> Result<()> {
        let Some(pending) = &mut self.pending_user_input else {
            return Ok(());
        };
        if self.thread_id != thread
            || pending.source != source
            || pending.question_position().0 != position
        {
            return Ok(());
        }
        match result {
            Ok(VimInputOutcome::Submit(text)) => {
                pending.draft_mut().editor.set_text(text);
                self.resolve_pending_user_input(backend).await?;
            }
            Ok(VimInputOutcome::ReturnDraft(text)) => pending.draft_mut().editor.set_text(text),
            Ok(VimInputOutcome::Cancelled) => {}
            Err(err) => pending.error = Some(format!("Could not open editor: {err}")),
        }
        Ok(())
    }

    pub(super) async fn complete_vim_input<S>(
        &mut self,
        originating_thread_id: ThreadId,
        result: Result<VimInputOutcome>,
        config: &Config,
        app_server: &mut S,
    ) -> Result<LocalSlashCommandOutcome>
    where
        S: AppShellBackend,
    {
        let session_changed = originating_thread_id != self.thread_id;
        let result = match result {
            Ok(VimInputOutcome::Submit(text)) if session_changed => {
                Ok(VimInputOutcome::ReturnDraft(text))
            }
            result => result,
        };
        match result {
            Ok(VimInputOutcome::Submit(text)) => {
                if text.trim().is_empty() {
                    self.show_hint("Vim input was empty");
                    return Ok(LocalSlashCommandOutcome::Continue);
                }
                if self.reject_oversized_input(text.len()) {
                    return Ok(LocalSlashCommandOutcome::Continue);
                }
                if let Some(command) = LocalSlashCommand::parse(&text) {
                    let composer_draft = self.composer.submission_text();
                    let outcome = self
                        .run_local_slash_command(command, text, config, app_server)
                        .await?;
                    if !composer_draft.is_empty() {
                        self.composer.restore_failed_submission(&composer_draft);
                    }
                    return Ok(outcome);
                }
                if text.len() > MAX_VIM_SUBMISSION_BYTES {
                    let composer_draft = self.composer.submission_text();
                    self.slash_command_popup.reset();
                    self.composer.set_text(text);
                    if !composer_draft.is_empty() {
                        self.composer.restore_failed_submission(&composer_draft);
                    }
                    self.show_hint(format!(
                        "Vim input exceeds the {MAX_VIM_SUBMISSION_BYTES}-byte submission limit; returned it to the composer"
                    ));
                    return Ok(LocalSlashCommandOutcome::Continue);
                }
                if self.has_pending_backend_action(ActionGroup::TurnStart) {
                    self.pending_prompt_submission = Some(text);
                    self.show_hint("Vim input will send after the pending turn starts");
                    return Ok(LocalSlashCommandOutcome::Continue);
                }
                self.submit_prompt_preserving_draft(app_server, text)
                    .await?;
            }
            Ok(VimInputOutcome::ReturnDraft(text)) => {
                if self.reject_oversized_input(text.len()) {
                    return Ok(LocalSlashCommandOutcome::Continue);
                }
                let composer_draft = self.composer.submission_text();
                self.slash_command_popup.reset();
                self.composer.set_text(text);
                if !composer_draft.is_empty() {
                    self.composer.restore_failed_submission(&composer_draft);
                }
                self.show_hint(if session_changed {
                    "session changed; Vim input returned without sending"
                } else {
                    "Vim input returned to composer"
                });
            }
            Ok(VimInputOutcome::Cancelled) => self.show_hint("Vim input cancelled"),
            Err(err) => self.report_action_error("failed to open Vim input", err),
        }
        Ok(LocalSlashCommandOutcome::Continue)
    }
}

#[cfg(test)]
#[path = "vim_input_tests.rs"]
mod tests;
