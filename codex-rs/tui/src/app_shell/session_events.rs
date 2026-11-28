//! Route high-volume thread events before touching transcripts or scheduling a frame.

use super::ShellState;
use super::backend::AppShellBackend;
use super::events::request_thread_id;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification as Notice;
use color_eyre::Result;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Visibility {
    Foreground,
    Background,
}

impl ShellState {
    fn observes_thread(&self, thread: &str) -> bool {
        self.agent_activity.is_root_thread(thread)
            || self.is_active_agent_thread(thread)
            || self.recap.owns_thread(thread)
    }

    /// Returns whether the foreground needs a redraw. Background token deltas update only
    /// their owner. Requests are delivered exactly once, even if a child is also open as a root.
    pub(super) async fn handle_app_server_event<S: AppShellBackend>(
        &mut self,
        backend: &mut S,
        event: AppServerEvent,
    ) -> Result<bool> {
        if let AppServerEvent::ServerRequest(request) = &event {
            if let Some(id) = request_thread_id(request)
                && !self.agent_activity.is_root_thread(&id)
            {
                let root = codex_protocol::ThreadId::from_string(&id).ok();
                let root_open = root.is_some_and(|id| self.background_sessions.contains_key(&id));
                let is_side_parent = self
                    .side_parent
                    .as_ref()
                    .is_some_and(|p| p.observes_thread(&id));
                let owner = self.hidden_sessions_mut().find(|s| {
                    if root_open {
                        Some(s.thread_id) == root
                    } else {
                        s.observes_thread(&id)
                    }
                });
                if let Some(owner) = owner {
                    owner
                        .apply_session_event(backend, event, Visibility::Background)
                        .await?;
                    if is_side_parent {
                        self.show_hint(
                            "Main conversation needs input. Use /side return to respond.",
                        );
                    }
                    return Ok(true);
                }
            }
            self.apply_session_event(backend, event, Visibility::Foreground)
                .await?;
            return Ok(true);
        }

        let refresh_catalog = matches!(&event, AppServerEvent::ServerNotification(n) if matches!(
            n.as_ref(), Notice::ProjectChanged(_) | Notice::ThreadProjectUpdated(_)
                | Notice::ThreadStarted(_) | Notice::ThreadNameUpdated(_) | Notice::ThreadReverted(_)
                | Notice::ThreadArchived(_) | Notice::ThreadDeleted(_) | Notice::ThreadUnarchived(_)
                | Notice::ThreadReadStateChanged(_) | Notice::ThreadSectionChanged(_)
        ));
        if refresh_catalog {
            if let AppServerEvent::ServerNotification(n) = &event {
                if let Notice::ThreadNameUpdated(n) = n.as_ref()
                    && let Some(name) = &n.thread_name
                    && let Ok(id) = codex_protocol::ThreadId::from_string(&n.thread_id)
                {
                    self.session_list.update_open_title(id, name);
                    if let Some((_, chat)) = &mut self.projects.new_chat
                        && chat.id == id
                    {
                        chat.title.clone_from(name);
                    }
                }
                if let Notice::ThreadDeleted(deleted) = n.as_ref()
                    && let Ok(id) = codex_protocol::ThreadId::from_string(&deleted.thread_id)
                {
                    self.release_background_session(id, backend).await;
                }
                let removed = match n.as_ref() {
                    Notice::ThreadDeleted(n) => Some(&n.thread_id),
                    Notice::ThreadArchived(n) if !self.session_list.show_archived() => {
                        Some(&n.thread_id)
                    }
                    Notice::ThreadUnarchived(n) if self.session_list.show_archived() => {
                        Some(&n.thread_id)
                    }
                    _ => None,
                };
                if let Some(id) =
                    removed.and_then(|id| codex_protocol::ThreadId::from_string(id).ok())
                {
                    self.session_list.remove_thread(id);
                }
            }
            self.invalidate_session_list_refresh();
            self.start_session_list_refresh(backend);
        }
        if self.background_sessions.is_empty() && self.side_parent.is_none() {
            self.apply_session_event(backend, event, Visibility::Foreground)
                .await?;
            return Ok(true);
        }

        let foreground = receives(self, &event, Visibility::Foreground);
        let mut redraw = foreground || refresh_catalog;
        // Move the payload to the last recipient. Most events have just one, including
        // large tool outputs. A child opened separately can legitimately have two.
        let mut previous: Option<&mut ShellState> = None;
        for session in self
            .hidden_sessions_mut()
            .filter(|s| receives(s, &event, Visibility::Background))
        {
            if let Some(other) = previous.replace(session) {
                redraw |= apply_background(other, backend, event.clone()).await?;
            }
        }
        if let Some(last) = previous {
            if !foreground {
                return Ok(apply_background(last, backend, event).await? || redraw);
            }
            redraw |= apply_background(last, backend, event.clone()).await?;
        }
        if foreground {
            self.apply_session_event(backend, event, Visibility::Foreground)
                .await?;
        }
        Ok(redraw)
    }
}

async fn apply_background<S: AppShellBackend>(
    shell: &mut ShellState,
    backend: &mut S,
    event: AppServerEvent,
) -> Result<bool> {
    let before = (shell.session_working(), shell.unread_completion);
    shell
        .apply_session_event(backend, event, Visibility::Background)
        .await?;
    Ok(before != (shell.session_working(), shell.unread_completion))
}

fn receives(shell: &ShellState, event: &AppServerEvent, visibility: Visibility) -> bool {
    let AppServerEvent::ServerNotification(notice) = event else {
        return true;
    };
    let id = match notice.as_ref() {
        Notice::AgentMessageDelta(n) => &n.thread_id,
        Notice::PlanDelta(n) => &n.thread_id,
        Notice::ReasoningSummaryTextDelta(n) => &n.thread_id,
        Notice::ReasoningTextDelta(n) => &n.thread_id,
        Notice::TurnStarted(n) => &n.thread_id,
        Notice::TurnCompleted(n) => &n.thread_id,
        Notice::TurnModelActivity(n) => &n.thread_id,
        Notice::ThreadTokenUsageUpdated(n) => &n.thread_id,
        Notice::ThreadStatusChanged(n) => &n.thread_id,
        Notice::ThreadArchived(n) => &n.thread_id,
        Notice::ThreadDeleted(n) => &n.thread_id,
        Notice::ThreadClosed(n) => &n.thread_id,
        Notice::ThreadUnarchived(n) => &n.thread_id,
        Notice::ThreadReverted(n) => &n.thread_id,
        Notice::ThreadNameUpdated(n) => &n.thread_id,
        Notice::ThreadProjectUpdated(n) => &n.thread_id,
        Notice::ThreadSettingsUpdated(n) => &n.thread_id,
        Notice::TurnDiffUpdated(n) => &n.thread_id,
        Notice::TurnPlanUpdated(n) => &n.thread_id,
        Notice::ThreadGoalUpdated(n) => &n.thread_id,
        Notice::ThreadGoalCleared(n) => &n.thread_id,
        Notice::ThreadQueueChanged(n) => &n.thread_id,
        Notice::ItemStarted(n) => &n.thread_id,
        Notice::ItemCompleted(n) => &n.thread_id,
        Notice::CommandExecutionOutputDelta(n) => &n.thread_id,
        Notice::FileChangePatchUpdated(n) => &n.thread_id,
        Notice::McpToolCallProgress(n) => &n.thread_id,
        Notice::ServerRequestResolved(n) => &n.thread_id,
        Notice::Error(n) => &n.thread_id,
        Notice::GuardianWarning(n) => &n.thread_id,
        Notice::ModelRerouted(n) => &n.thread_id,
        Notice::ModelSafetyBufferingUpdated(n) => &n.thread_id,
        Notice::ItemGuardianApprovalReviewStarted(n) => &n.thread_id,
        Notice::ItemGuardianApprovalReviewCompleted(n) => &n.thread_id,
        Notice::HookStarted(n) => &n.thread_id,
        Notice::HookCompleted(n) => &n.thread_id,
        Notice::AuthRecoveryStarted(n) => &n.thread_id,
        Notice::AuthRecoveryCompleted(n) => &n.thread_id,
        Notice::StrictReviewRequired(n) => &n.thread_id,
        Notice::ThreadRealtimeItemCompleted(n) => &n.thread_id,
        Notice::ThreadRealtimeSdp(n) => &n.thread_id,
        Notice::ThreadRealtimeError(n) => &n.thread_id,
        Notice::ThreadRealtimeClosed(n) => &n.thread_id,
        Notice::ThreadStarted(n) => {
            return shell.observes_thread(&n.thread.id)
                || shell.agent_activity.is_root_thread(&n.thread.session_id);
        }
        Notice::Warning(n) => {
            return n
                .thread_id
                .as_ref()
                .is_none_or(|id| shell.observes_thread(id));
        }
        Notice::AccountLoginCompleted(_) => {
            return visibility == Visibility::Foreground || shell.pending_account_auth.is_some();
        }
        Notice::AccountRateLimitsUpdated(_) => {
            return visibility == Visibility::Foreground
                || shell.active_goal.as_ref().is_some_and(|goal| {
                    goal.status == codex_app_server_protocol::ThreadGoalStatus::UsageLimited
                });
        }
        _ => return visibility == Visibility::Foreground,
    };
    shell.observes_thread(id)
}
