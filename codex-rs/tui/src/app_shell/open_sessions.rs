//! An open conversation owns its subscriptions, in-flight actions and transcript until exit.
//! Only the foreground shell owns the session registry and the terminal/dashboard controls.

use super::ShellClientConfig;
use super::ShellState;
use super::backend::AppShellBackend;
use super::backend_actions::ActionGroup;
use crate::session_state::ThreadSessionState;
use codex_protocol::ThreadId;
use ratatui::style::Stylize;
use ratatui::text::Span;
use std::mem;

impl ShellState {
    pub(super) fn new_conversation(&self, session: ThreadSessionState) -> ShellState {
        let mut child = ShellState::new(
            session,
            self.model.clone(),
            self.available_models.clone(),
            ShellClientConfig {
                codex_home: self.codex_home.clone(),
                config_path: self.client_config_path.clone(),
                app_theme: self.app_theme,
                tui_theme: self.tui_theme.clone(),
                shimmer_enabled: self.shimmer_enabled,
                animations: self.animations,
                show_tooltips: self.show_tooltips,
            },
            self.resume_cwd_runtime.clone(),
        );
        child.voice = self.voice.for_new_session();
        child.permission_modes = self.permission_modes.clone();
        child
            .settings
            .set_custom_permissions(self.settings.custom_permissions.clone());
        child.service_tier_features = self.service_tier_features.clone();
        child.keybindings = self.keybindings.clone();
        child.pets = self.pets.clone();
        child.status_surfaces = self.status_surfaces.clone();
        child.automatic_recap.enabled = self.automatic_recap.enabled;
        child.workspace_command_runner = self.workspace_command_runner.clone();
        child.inherit_rate_limits(self);
        child.worktree_loader = self.worktree_loader.clone();
        child.ide.enabled = self.ide.enabled;
        child
    }

    pub(super) fn block_concurrent_switch(&mut self) -> bool {
        if self.side_parent.is_some()
            || self.has_pending_backend_action(ActionGroup::SessionSwitch)
            || self.has_pending_backend_action(ActionGroup::ConversationBranch)
        {
            return self.block_session_switch_if_busy();
        }
        if self.pending_worktree.is_some() {
            self.show_hint("Wait for the new worktree session to open");
            return true;
        }
        false
    }

    /// Called before any project lookup or resume RPC, including for ephemeral chats.
    pub(super) fn focus_open_session<S: AppShellBackend>(
        &mut self,
        backend: &S,
        thread_id: ThreadId,
    ) -> bool {
        if self.block_concurrent_switch() {
            return true;
        }
        if thread_id == self.thread_id {
            return self.session_unavailable_reason.is_none();
        }
        match self.background_sessions.entry(thread_id) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().session_unavailable_reason.is_none() =>
            {
                let mut next = entry.remove();
                if self.model_provider_id != next.model_provider_id || next.model_catalog_changed {
                    backend.replace_available_models(next.available_models.clone());
                    next.model_catalog_changed = false;
                }
                self.focus_conversation(next);
                true
            }
            _ => false,
        }
    }

    pub(super) fn focus_conversation(&mut self, mut next: Box<ShellState>) {
        if next.session_unavailable_reason.is_none() {
            // Remember both roots even before either has reached the server catalog.
            self.session_list.remember_open(&next);
        }
        // Retain the navigation selection, global display preferences and physical graphics
        // surface. Per-thread input, layout anchors, expansion state and tasks stay together.
        mem::swap(
            &mut self.session_hydration.catalog,
            &mut next.session_hydration.catalog,
        );
        mem::swap(&mut self.session_list, &mut next.session_list);
        mem::swap(&mut self.projects, &mut next.projects);
        mem::swap(&mut self.graphics, &mut next.graphics);
        mem::swap(&mut self.background_sessions, &mut next.background_sessions);
        next.dashboard_visible = self.dashboard_visible;
        next.dashboard_route = self.dashboard_route;
        next.dashboard_resize = self.dashboard_resize;
        next.dashboard_scroll.set(self.dashboard_scroll.get());
        next.pointer_position = self.pointer_position;
        if next.has_pending_interactive_request() {
            next.session_list.focused = false;
        }
        next.settings.focused = self.settings.focused;
        next.agents_focused = self.agents_focused;
        next.app_theme = self.app_theme;
        next.tui_theme.clone_from(&self.tui_theme);
        next.animations = self.animations;
        next.shimmer_enabled = self.shimmer_enabled;
        next.show_tooltips = self.show_tooltips;
        mem::swap(&mut self.keybindings, &mut next.keybindings);
        next.status_surfaces
            .copy_display_preferences(&self.status_surfaces);
        next.automatic_recap.enabled = self.automatic_recap.enabled;
        next.inherit_rate_limits(self);
        next.unread_completion = false;
        next.terminal_clear_requested.set(true);
        if let Some(id) = self.warm_session.take()
            && let Some(older) = next.background_sessions.get_mut(&id)
        {
            *older.transcript_render_cache.get_mut() = Default::default();
        }
        next.warm_session = Some(self.thread_id);
        self.dashboard_visible = false;
        mem::swap(self, &mut next);
        let previous = next;
        if previous.session_unavailable_reason.is_none() && previous.thread_id != self.thread_id {
            self.session_list.remember_open(&previous);
            self.background_sessions
                .insert(previous.thread_id, previous);
        }
    }

    pub(super) fn busy_background_session(&mut self, id: ThreadId) -> bool {
        let Some(session) = self.background_sessions.get(&id) else {
            return false;
        };
        if session.session_working()
            || session.has_action_work()
            || session.has_pending_shell_command()
            || session.has_pending_interactive_request()
            || session.has_pending_queue_mutation()
            || session.composer.has_queued_messages()
            || session.composer.queued_edit_position().is_some()
            || !session.composer.is_empty()
            || session.agent_activity.counts().active > 0
            || session.active_goal.as_ref().is_some_and(|goal| {
                matches!(
                    goal.status,
                    codex_app_server_protocol::ThreadGoalStatus::Active
                        | codex_app_server_protocol::ThreadGoalStatus::UsageLimited
                )
            })
            || session.has_pending_agent_history()
            || session.pending_account_auth.is_some()
        {
            self.show_hint("Open this session to finish its work or draft first");
            return true;
        }
        false
    }

    pub(super) async fn close_selected_background_session<S: AppShellBackend>(
        &mut self,
        backend: &S,
    ) {
        let Some(id) = self.session_list.selected_thread_id() else {
            return;
        };
        if id == self.thread_id {
            self.show_hint("Switch to another session before closing this one");
            return;
        }
        if self.busy_background_session(id) {
            return;
        }
        if self.release_background_session(id, backend).await {
            self.show_hint("Closed session");
        }
    }

    pub(super) async fn release_background_session<S: AppShellBackend>(
        &mut self,
        id: ThreadId,
        backend: &S,
    ) -> bool {
        let Some(mut closed) = self.background_sessions.remove(&id) else {
            return false;
        };
        self.session_list.forget_open(id);
        closed.cancel_agent_history().await;
        let mut ids = closed.tracked_thread_ids();
        closed.cancel_session_hydration();
        closed.finish_subscription_cleanup().await;
        // A separately opened child can still be observed by another conversation.
        let retained: std::collections::HashSet<_> = std::iter::once(&*self)
            .chain(self.hidden_sessions())
            .flat_map(Self::tracked_thread_ids)
            .collect();
        ids.retain(|id| !retained.contains(id));
        backend.unsubscribe_threads(ids).await;
        true
    }

    pub(super) fn hidden_sessions(&self) -> impl Iterator<Item = &ShellState> {
        self.background_sessions
            .values()
            .map(Box::as_ref)
            .chain(self.side_parent.as_deref())
    }

    pub(super) fn hidden_sessions_mut(&mut self) -> impl Iterator<Item = &mut ShellState> {
        self.background_sessions
            .values_mut()
            .map(Box::as_mut)
            .chain(self.side_parent.as_deref_mut())
    }

    pub(super) fn has_action_work(&self) -> bool {
        self.has_pending_backend_actions()
            || self.voice.has_work()
            || self.pending_prompt_submission.is_some()
    }

    pub(super) async fn poll_session_actions<S: AppShellBackend>(
        &mut self,
        backend: &mut S,
        visibility: super::session_events::Visibility,
    ) -> bool {
        let mut changed = self.poll_voice().await;
        changed |= self.poll_backend_actions(backend, visibility).await;
        if self.pending_prompt_submission.is_some() {
            if let Err(err) = self.dispatch_pending_prompt_submission(backend).await {
                self.report_action_error("failed to submit deferred input", err);
            }
            changed = true;
        }
        changed
    }

    pub(super) fn has_view_work(&self) -> bool {
        self.has_pending_agent_history()
            || self.has_pending_agent_log()
            || self.has_pending_session_hydration()
            || self.has_pending_shell_command()
    }

    pub(super) async fn poll_session_views<S: AppShellBackend>(&mut self, backend: &S) -> bool {
        let mut changed = self.poll_shell_command().await;
        changed |= self.poll_session_hydration(backend).await;
        changed |= self.poll_agent_history(backend).await;
        changed |= self.poll_agent_log().await;
        changed
    }

    pub(super) fn next_input_deadline(&self) -> Option<tokio::time::Instant> {
        std::iter::once(self)
            .chain(self.hidden_sessions())
            .filter_map(Self::pending_user_input_auto_resolution_deadline)
            .min()
    }

    pub(super) fn resolve_due_inputs<S: AppShellBackend>(&mut self, backend: &S) -> bool {
        for session in self.hidden_sessions_mut() {
            session.start_expired_user_input_resolution(backend);
        }
        self.start_expired_user_input_resolution(backend)
    }

    pub(super) fn session_marker(&self, id: ThreadId) -> Option<Span<'static>> {
        let session = if id == self.thread_id {
            self
        } else {
            self.background_sessions.get(&id)?
        };
        if session.session_working() {
            let frame = if self.animations {
                self.chrome_animation_frame
            } else {
                0
            };
            let glyph = super::start_logo::spinner_frame(frame);
            Some(format!("{glyph} ").fg(super::design::palette::cyan()))
        } else if session.unread_completion {
            Some("● ".red())
        } else {
            None
        }
    }

    pub(super) fn session_working(&self) -> bool {
        self.active_turn_id.is_some() || self.has_pending_backend_action(ActionGroup::TurnStart)
    }
}
