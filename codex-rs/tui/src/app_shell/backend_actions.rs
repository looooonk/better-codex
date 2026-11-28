use super::ShellState;
use super::backend::AppShellBackend;
use super::backend::AppShellTurnStart;
use super::queued_messages::QueueMutation;
use super::queued_messages::QueueRpcResponse;
use super::settings::SettingsUpdate;
use crate::app_server_session::AppServerStartedThread;
use codex_app_server_protocol::QueuedSubmission;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::TurnStartResponse;
use codex_protocol::ThreadId;
use color_eyre::Result;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use tokio::task::JoinSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ActionGroup {
    StatusMetadata,
    ModelCatalog,
    IdeStatus,
    TurnSteer,
    Workspace,
    Approval,
    Compaction,
    ConversationBranch,
    SessionDelete,
    SessionRename,
    SessionSwitch,
    Settings,
    TurnStart,
    UserInput,
    UserVerification,
    QueueHydration,
    QueueMutation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnSubmission {
    Initial,
    Interactive,
}

#[derive(Debug)]
pub(super) enum BackendActionResult {
    StatusSurface {
        change: super::status_surfaces::SurfaceChange,
        selector: Option<super::selector::SelectorState<super::selector::SelectorValue>>,
        result: Result<super::status_surfaces::Preferences>,
    },
    StatusMetadata {
        thread_id: ThreadId,
        cwd: String,
        result: Option<super::status_surface_metadata::StatusMetadata>,
    },
    IdeStatus {
        cwd: String,
        result: Result<crate::ide_context::IdeContext, String>,
    },
    IdeQueuePrepared {
        thread_id: ThreadId,
        mutation: QueueMutation,
        result: Result<crate::ide_context::IdeContext, String>,
    },
    IdeSteerPrepared {
        params: super::backend::AppShellTurnSteer,
        prompt: String,
        result: Result<crate::ide_context::IdeContext, String>,
    },
    IdeSteerSubmitted {
        params: super::backend::AppShellTurnSteer,
        prompt: String,
        result: Result<codex_app_server_protocol::TurnSteerResponse>,
    },
    IdeTurnPrepared {
        params: AppShellTurnStart,
        prompt: String,
        submission: TurnSubmission,
        result: Result<crate::ide_context::IdeContext, String>,
    },
    SideFork {
        parent_id: ThreadId,
        question: String,
        result: Result<AppServerStartedThread>,
    },
    UserVerification {
        request_id: RequestId,
        attempt_id: RequestId,
        result: Result<codex_app_server_protocol::UserVerificationVerifyResponse>,
    },
    Workspace {
        thread_id: ThreadId,
        result: Result<super::workspace_requests::WorkspaceResponse>,
    },
    Approval {
        request_id: RequestId,
        result: std::io::Result<()>,
    },
    CurrentTime {
        result: std::io::Result<()>,
    },
    Compaction {
        result: Result<()>,
    },
    ConversationFork {
        point: super::rewind::RewindPoint,
        prompt: String,
        result: Result<AppServerStartedThread>,
    },
    UserInputAutoResolution {
        request_id: RequestId,
        title: String,
        result: std::io::Result<()>,
    },
    DescendantCount {
        thread_id: ThreadId,
        title: String,
        result: Result<usize>,
    },
    SessionDelete {
        thread_id: ThreadId,
        result: Result<()>,
    },
    SessionRename {
        thread_id: ThreadId,
        name: String,
        result: Result<()>,
    },
    SessionStart {
        project_id: Option<String>,
        result: Result<AppServerStartedThread>,
    },
    SessionProject {
        thread_id: ThreadId,
        cwd: Option<std::path::PathBuf>,
        config: Box<crate::legacy_core::config::Config>,
        result: Result<codex_app_server_protocol::Project>,
    },
    SessionResume {
        thread_id: ThreadId,
        result: Result<AppServerStartedThread>,
    },
    Settings {
        update: SettingsUpdate,
        result: Result<()>,
    },
    QueueHydration {
        thread_id: ThreadId,
        result: Result<Vec<QueuedSubmission>>,
    },
    QueueMutation {
        thread_id: ThreadId,
        mutation: QueueMutation,
        result: Result<QueueRpcResponse>,
    },
    TurnStart {
        params: AppShellTurnStart,
        prompt: String,
        submission: TurnSubmission,
        result: Result<TurnStartResponse>,
    },
}

#[derive(Debug)]
struct CompletedAction {
    group: Option<(ActionGroup, u64)>,
    result: BackendActionResult,
}

#[derive(Default)]
pub(super) struct BackendActions {
    groups: HashSet<ActionGroup>,
    group_revisions: HashMap<ActionGroup, u64>,
    tasks: JoinSet<CompletedAction>,
}

impl BackendActions {
    pub(super) fn invalidate(&mut self, groups: impl IntoIterator<Item = ActionGroup>) {
        for group in groups {
            self.groups.remove(&group);
            let revision = self.group_revisions.entry(group).or_default();
            *revision = revision.wrapping_add(1);
        }
    }

    pub(super) fn start<F>(&mut self, group: Option<ActionGroup>, future: F) -> bool
    where
        F: Future<Output = BackendActionResult> + Send + 'static,
    {
        let group = match group {
            Some(group) if !self.groups.insert(group) => return false,
            Some(group) => Some((
                group,
                self.group_revisions
                    .get(&group)
                    .copied()
                    .unwrap_or_default(),
            )),
            None => None,
        };
        self.tasks.spawn(async move {
            CompletedAction {
                group,
                result: future.await,
            }
        });
        true
    }

    pub(super) fn is_pending(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub(super) fn contains(&self, group: ActionGroup) -> bool {
        self.groups.contains(&group)
    }

    fn try_next(&mut self) -> Option<Result<BackendActionResult>> {
        loop {
            match self.tasks.try_join_next()? {
                Ok(completed) => {
                    if let Some((group, revision)) = completed.group {
                        if self
                            .group_revisions
                            .get(&group)
                            .copied()
                            .unwrap_or_default()
                            != revision
                        {
                            continue;
                        }
                        self.groups.remove(&group);
                    }
                    return Some(Ok(completed.result));
                }
                Err(err) => {
                    self.groups.clear();
                    return Some(Err(err.into()));
                }
            }
        }
    }
}

impl BackendActionResult {
    /// A catalog refresh can finish while the user is already typing in the new session.
    pub(super) fn model_refresh(
        thread_id: ThreadId,
        result: Result<super::workspace_requests::WorkspaceResponse>,
    ) -> Self {
        use super::workspace_requests::WorkspaceResponse;
        let error = match result {
            Err(error) => format!("{error:#}"),
            Ok(WorkspaceResponse::AccountChanged { models: Err(error) }) => error,
            result => return Self::Workspace { thread_id, result },
        };
        Self::Workspace {
            thread_id,
            result: Ok(WorkspaceResponse::Warning(format!(
                "Model refresh failed · /warnings for details\n{error}"
            ))),
        }
    }
}

impl ShellState {
    pub(super) fn start_backend_action<F>(
        &mut self,
        group: ActionGroup,
        description: &'static str,
        future: F,
    ) -> bool
    where
        F: Future<Output = BackendActionResult> + Send + 'static,
    {
        if group == ActionGroup::Workspace
            && (self.pending_worktree.is_some()
                || self.has_pending_backend_action(ActionGroup::Settings)
                || self.has_pending_backend_action(ActionGroup::SessionSwitch)
                || self.has_pending_backend_action(ActionGroup::ConversationBranch))
        {
            self.show_hint(
                "wait for settings or the session transition before running workspace commands",
            );
            return false;
        }
        if self.backend_actions.start(Some(group), future) {
            if group != ActionGroup::SessionSwitch {
                self.status = description.to_string();
            }
            true
        } else {
            self.show_hint(format!("{description} is already in progress"));
            false
        }
    }

    pub(super) fn has_pending_backend_actions(&self) -> bool {
        self.recap.has_work() || self.backend_actions.is_pending()
    }

    pub(super) fn has_pending_backend_action(&self, group: ActionGroup) -> bool {
        self.backend_actions.contains(group)
    }

    pub(super) async fn poll_backend_actions<S>(
        &mut self,
        app_server: &S,
        visibility: super::session_events::Visibility,
    ) -> bool
    where
        S: AppShellBackend,
    {
        let mut changed = self.poll_recap().await;
        while let Some(completion) = self.backend_actions.try_next() {
            changed = true;
            match completion {
                Ok(result) => {
                    self.complete_backend_action(app_server, result, visibility)
                        .await
                }
                Err(err) => {
                    self.recover_rewind_after_background_failure();
                    self.report_action_error("background action failed", err);
                }
            }
        }
        changed
    }

    async fn complete_backend_action<S>(
        &mut self,
        app_server: &S,
        action: BackendActionResult,
        visibility: super::session_events::Visibility,
    ) where
        S: AppShellBackend,
    {
        match action {
            BackendActionResult::StatusSurface {
                change,
                selector,
                result,
            } => self.complete_status_surface(change, selector, result),
            BackendActionResult::StatusMetadata {
                thread_id,
                cwd,
                result,
            } => self.complete_status_metadata(thread_id, cwd, result),
            BackendActionResult::IdeStatus { cwd, result } => self.complete_ide_status(cwd, result),
            BackendActionResult::IdeQueuePrepared {
                thread_id,
                mutation,
                result,
            } => self.complete_ide_queue(app_server, thread_id, mutation, result),
            BackendActionResult::IdeSteerPrepared {
                params,
                prompt,
                result,
            } => self.complete_ide_steer(app_server, params, prompt, result),
            BackendActionResult::IdeSteerSubmitted {
                params,
                prompt,
                result,
            } => self.complete_ide_steer_submission(params, prompt, result),
            BackendActionResult::IdeTurnPrepared {
                params,
                prompt,
                submission,
                result,
            } => self.complete_ide_turn(app_server, params, prompt, submission, result),
            BackendActionResult::SideFork {
                parent_id,
                question,
                result,
            } => self.complete_side_fork(app_server, parent_id, question, result),
            BackendActionResult::UserVerification {
                request_id,
                attempt_id,
                result,
            } => {
                self.complete_user_verification(app_server, request_id, attempt_id, result)
                    .await
            }
            BackendActionResult::Workspace { thread_id, result } => {
                if let Ok(super::workspace_requests::WorkspaceResponse::AccountChanged {
                    models: Ok(models),
                }) = &result
                    && thread_id == self.thread_id
                {
                    if visibility == super::session_events::Visibility::Foreground {
                        app_server.replace_available_models(models.clone());
                    } else {
                        self.model_catalog_changed = true;
                    }
                }
                self.complete_workspace_request(thread_id, result);
            }
            BackendActionResult::TurnStart {
                params,
                prompt,
                submission,
                result,
            } => self.complete_turn_start(app_server, params, prompt, submission, result),
            BackendActionResult::SessionStart { project_id, result } => match result {
                Ok(started) => {
                    self.next_model_provider = None;
                    self.next_provider_model = None;
                    if let Some(id) = &project_id {
                        self.projects.requested_page = Some((id.clone(), vec![None]));
                    }
                    self.complete_session_switch(started, app_server).await;
                    self.show_new_session(project_id);
                    self.session_list.focused = false;
                    self.settings.focused = false;
                    self.agents_focused = false;
                }
                Err(err) => self.report_command_error("could not start session", err),
            },
            BackendActionResult::SessionProject {
                thread_id,
                cwd,
                config,
                result,
            } => match result {
                Ok(project) => self.resume_workspace_session(
                    &config,
                    app_server,
                    thread_id,
                    cwd,
                    Some(project),
                ),
                Err(err) => {
                    self.report_resume_error(thread_id, &err);
                }
            },
            BackendActionResult::SessionResume { thread_id, result } => match result {
                Ok(started) => {
                    self.complete_session_switch(started, app_server).await;
                }
                Err(err) if err.is::<crate::app_server_session::writer_handoff::Canceled>() => {
                    if !self.session_working() {
                        self.status = "ready".into();
                    }
                    self.show_hint("Chat switch canceled.");
                }
                Err(err) => {
                    self.report_resume_error(thread_id, &err);
                }
            },
            BackendActionResult::DescendantCount {
                thread_id,
                title,
                result,
            } => self.complete_session_delete_inspection(thread_id, title, result),
            BackendActionResult::SessionDelete { thread_id, result } => {
                self.complete_session_delete(thread_id, result)
            }
            BackendActionResult::SessionRename {
                thread_id,
                name,
                result,
            } => self.complete_session_rename(thread_id, name, result),
            BackendActionResult::Approval { request_id, result } => match result {
                Ok(()) => {
                    let removal = self.remove_interactive_request(&request_id);
                    if removal == super::InteractiveRequestRemoval::Active {
                        self.activate_next_interactive_request();
                    }
                    self.status = if self.pending_approval.is_some()
                        || self.pending_elicitation.is_some()
                        || self.pending_user_input.is_some()
                    {
                        "waiting"
                    } else if self.active_turn_id.is_some() {
                        "thinking"
                    } else {
                        "ready"
                    }
                    .to_string();
                }
                Err(err) => self.report_action_error(
                    "failed to resolve app-server approval request",
                    err.into(),
                ),
            },
            BackendActionResult::CurrentTime { result } => {
                if let Err(err) = result {
                    self.report_action_error("failed to report current time", err.into());
                }
            }
            BackendActionResult::Compaction { result } => match result {
                Ok(()) => self.show_hint("context compaction started"),
                Err(err) => self.report_command_error("failed to start context compaction", err),
            },
            BackendActionResult::ConversationFork {
                point,
                prompt,
                result,
            } => {
                self.complete_rewind_fork(app_server, point, prompt, result)
                    .await
            }
            BackendActionResult::UserInputAutoResolution {
                request_id,
                title,
                result,
            } => match result {
                Ok(()) => {
                    let removal = self.remove_interactive_request(&request_id);
                    if removal == super::InteractiveRequestRemoval::Active {
                        self.record_decision("tool input", "auto-resolved", &title);
                        self.activate_next_interactive_request();
                    }
                }
                Err(err) => self.report_action_error(
                    "failed to auto-resolve app-server tool input request",
                    err.into(),
                ),
            },
            BackendActionResult::Settings { update, result } => {
                let effort_save = std::mem::take(&mut self.settings.effort_save);
                self.complete_settings_update(update, result);
                if let super::settings::EffortSave::Queued(choice) = effort_save {
                    self.apply_reasoning_effort(choice, app_server);
                }
            }
            BackendActionResult::QueueHydration { thread_id, result } => {
                self.complete_queue_hydration(app_server, thread_id, result)
            }
            BackendActionResult::QueueMutation {
                thread_id,
                mutation,
                result,
            } => self.complete_queue_mutation(app_server, thread_id, mutation, result),
        }
    }

    pub(super) fn report_action_error(&mut self, context: &str, error: color_eyre::Report) {
        self.status = "action failed".to_string();
        self.push_error(format!("{context}: {error:#}"));
    }
}
