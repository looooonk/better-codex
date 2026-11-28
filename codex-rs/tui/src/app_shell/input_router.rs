use super::DashboardRouteStep;
use super::LocalSlashCommand;
use super::LocalSlashCommandOutcome;
use super::PendingElicitation;
use super::ShellState;
use super::TRANSCRIPT_PAGE_SCROLL_STEP;
use super::TRANSCRIPT_SELECTION_STEP;
use super::approval_action_from_key;
use super::backend::AppShellBackend;
use super::composer_navigation::ComposerNavigationLayout;
use super::dashboard_route_from_key;
use super::dashboard_route_step_from_key;
use super::elicitation_action_from_key;
use super::navigation::DashboardRoute;
use super::shell_command::ShellCommand;
use super::transcript_copy::response_ordinal_from_alt_key;
use crate::key_hint;
use crate::legacy_core::config::Config;
use crate::text_input::text_input_action_from_key;
use color_eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::layout::Rect;

use super::keybindings::ResolvedKey;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;

const DASHBOARD_PAGE_SCROLL_STEP: usize = 8;

#[derive(Clone, Copy)]
pub(super) enum ActiveInputRoute {
    DiffView,
    ToolOutput,
    Preview,
    AgentLog,
    AgentPanel,
    Selector,
    CommandPalette,
    AccountAuth,
    SafetyBuffering,
    SessionDelete,
    Approval,
    ElicitationChoice,
    ElicitationEditing,
    ExternalAgentImport,
    McpManagement,
    PluginManagement,
    UserInput,
    RewindEditing,
    RewindForking,
}

impl ShellState {
    pub(super) fn active_input_route(&self) -> Option<ActiveInputRoute> {
        if self.diff_view.is_some() {
            Some(ActiveInputRoute::DiffView)
        } else if self.preview.is_some() {
            Some(ActiveInputRoute::Preview)
        } else if self.tool_detail_open() {
            Some(ActiveInputRoute::ToolOutput)
        } else if self.agent_log.is_some() {
            Some(ActiveInputRoute::AgentLog)
        } else if self.agent_panel.is_some() {
            Some(ActiveInputRoute::AgentPanel)
        } else if self.selector.is_some() {
            Some(ActiveInputRoute::Selector)
        } else if self.command_palette.is_some() {
            Some(ActiveInputRoute::CommandPalette)
        } else if self.pending_account_auth.is_some() {
            Some(ActiveInputRoute::AccountAuth)
        } else if self.safety_buffering_modal_lines().is_some() {
            Some(ActiveInputRoute::SafetyBuffering)
        } else if self.pending_session_delete.is_some() {
            Some(ActiveInputRoute::SessionDelete)
        } else if self.pending_approval.is_some() {
            Some(ActiveInputRoute::Approval)
        } else if self.pending_elicitation.is_some() {
            if self
                .pending_elicitation
                .as_ref()
                .is_some_and(PendingElicitation::editing)
            {
                Some(ActiveInputRoute::ElicitationEditing)
            } else {
                Some(ActiveInputRoute::ElicitationChoice)
            }
        } else if self.pending_external_agent_import.is_some() {
            Some(ActiveInputRoute::ExternalAgentImport)
        } else if self.pending_mcp_management.is_some() {
            Some(ActiveInputRoute::McpManagement)
        } else if self.pending_plugin_management.is_some() {
            Some(ActiveInputRoute::PluginManagement)
        } else if self.pending_user_input.is_some() {
            Some(ActiveInputRoute::UserInput)
        } else if self.rewind.is_editing() {
            Some(ActiveInputRoute::RewindEditing)
        } else if self.rewind.is_forking() {
            Some(ActiveInputRoute::RewindForking)
        } else {
            None
        }
    }

    pub(super) fn browsing_sessions_with_request(&self) -> bool {
        self.dashboard_visible
            && self.dashboard_route == DashboardRoute::Sessions
            && self.session_list.focused
            && self.has_pending_interactive_request()
    }

    fn keybinding_contexts(&self) -> KeymapContextSet {
        use KeymapContext::*;
        if self.browsing_sessions_with_request() {
            return KeymapContextSet::new(List);
        }
        match self.active_input_route() {
            Some(
                ActiveInputRoute::DiffView
                | ActiveInputRoute::Preview
                | ActiveInputRoute::ToolOutput
                | ActiveInputRoute::AgentLog
                | ActiveInputRoute::AgentPanel,
            ) => KeymapContextSet::new(Pager).with_copy(),
            Some(ActiveInputRoute::Approval) => KeymapContextSet::new(Approval).with(List),
            Some(ActiveInputRoute::Selector) if self.transcript_find.is_some() => {
                KeymapContextSet::new(Editor).with(List)
            }
            Some(ActiveInputRoute::AccountAuth)
                if self
                    .pending_account_auth
                    .as_ref()
                    .is_some_and(super::account_auth::AccountAuthState::editing) =>
            {
                KeymapContextSet::new(Editor).with(List)
            }
            Some(ActiveInputRoute::McpManagement)
                if self
                    .pending_mcp_management
                    .as_ref()
                    .is_some_and(super::mcp_management::McpManagementState::editing) =>
            {
                KeymapContextSet::new(Editor).with(List)
            }
            Some(ActiveInputRoute::UserInput) => {
                if self
                    .pending_user_input
                    .as_ref()
                    .is_some_and(super::PendingUserInput::editing)
                {
                    KeymapContextSet::answer_editor()
                } else {
                    KeymapContextSet::new(List)
                }
            }
            Some(ActiveInputRoute::ElicitationEditing | ActiveInputRoute::RewindEditing) => {
                KeymapContextSet::new(Editor).with(List)
            }
            Some(_) => KeymapContextSet::new(List),
            None if self.dashboard_focused() => {
                if self.plain_text_repeat_enabled() {
                    KeymapContextSet::new(Editor).with(List)
                } else {
                    KeymapContextSet::new(List)
                }
            }
            None if self.transcript_selection.is_some() => KeymapContextSet::new(Pager).with_copy(),
            None => KeymapContextSet::new(Global)
                .with(Chat)
                .with(Composer)
                .with(Editor)
                .with(Voice),
        }
    }

    pub(super) fn composer_owns_focus(&self) -> bool {
        self.active_input_route().is_none()
            && !self.dashboard_focused()
            && self.transcript_selection.is_none()
    }

    fn plain_text_repeat_enabled(&self) -> bool {
        match self.active_input_route() {
            Some(
                ActiveInputRoute::ElicitationEditing
                | ActiveInputRoute::UserInput
                | ActiveInputRoute::RewindEditing,
            ) => true,
            Some(ActiveInputRoute::McpManagement) => self
                .pending_mcp_management
                .as_ref()
                .is_some_and(super::mcp_management::McpManagementState::editing),
            Some(ActiveInputRoute::AccountAuth) => self
                .pending_account_auth
                .as_ref()
                .is_some_and(super::account_auth::AccountAuthState::editing),
            Some(ActiveInputRoute::Selector) => self.transcript_find.is_some(),
            Some(_) => false,
            None if self.dashboard_visible
                && self.dashboard_route == DashboardRoute::Sessions
                && self.session_list.focused =>
            {
                self.session_list.search_active() || self.session_list.renaming()
            }
            None if self.dashboard_visible
                && self.dashboard_route == DashboardRoute::Settings
                && self.settings.focused =>
            {
                self.settings.editing()
            }
            None => !self.dashboard_focused() && self.transcript_selection.is_none(),
        }
    }

    async fn handle_active_input_route<S>(
        &mut self,
        key: KeyEvent,
        config: &Config,
        app_server: &mut S,
        layout: ComposerNavigationLayout,
    ) -> Result<Option<bool>>
    where
        S: AppShellBackend,
    {
        let Some(route) = self.active_input_route() else {
            return Ok(None);
        };
        match route {
            ActiveInputRoute::DiffView => {
                self.handle_diff_view_key(key);
            }
            ActiveInputRoute::Preview => {
                if key.kind != KeyEventKind::Release {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.preview = None;
                    } else if key.code == KeyCode::Char('y')
                        && key.modifiers.is_empty()
                        && let Some(super::preview::Preview::Command(report)) = &mut self.preview
                    {
                        report.copy(&mut self.clipboard_lease);
                    } else if let Some(preview) = &mut self.preview {
                        preview.scroll(key.code);
                    }
                }
            }
            ActiveInputRoute::ToolOutput => {
                self.handle_tool_output_key(key);
            }
            ActiveInputRoute::AgentPanel => self.agent_panel_key(key, config, app_server),
            ActiveInputRoute::AgentLog => {
                if key.kind == KeyEventKind::Press
                    && key.modifiers == KeyModifiers::NONE
                    && matches!(key.code, KeyCode::Char('r'))
                {
                    self.reload_agent_log(config, app_server);
                } else {
                    self.handle_agent_log_key(key);
                }
            }
            ActiveInputRoute::Selector => self.handle_selector_key(key, app_server).await?,
            ActiveInputRoute::CommandPalette => {
                self.handle_command_palette_key(key, config, app_server)
                    .await?;
            }
            ActiveInputRoute::AccountAuth => {
                return self
                    .handle_account_auth_key(key, app_server)
                    .await
                    .map(Some);
            }
            ActiveInputRoute::SafetyBuffering => {
                self.handle_safety_buffering_key(key, config, app_server)
                    .await;
            }
            ActiveInputRoute::SessionDelete => {
                self.handle_session_delete_key(key, app_server).await?;
            }
            ActiveInputRoute::Approval => {
                if let Some(action) = self
                    .pending_approval
                    .as_ref()
                    .and_then(|pending| approval_action_from_key(pending, key))
                {
                    self.handle_pending_approval_action(app_server, action)
                        .await?;
                }
            }
            ActiveInputRoute::ElicitationChoice => {
                if let Some(action) = elicitation_action_from_key(key) {
                    self.handle_pending_elicitation_action(app_server, action)
                        .await?;
                }
            }
            ActiveInputRoute::UserInput => {
                self.handle_question_key(key, layout, app_server).await?;
            }
            ActiveInputRoute::ElicitationEditing => {
                return self.handle_user_input_key(key, app_server).await.map(Some);
            }
            ActiveInputRoute::ExternalAgentImport => {
                self.handle_external_agent_import_key(key, app_server)
                    .await?;
            }
            ActiveInputRoute::McpManagement => {
                self.handle_mcp_management_key(key, app_server).await?;
            }
            ActiveInputRoute::PluginManagement => {
                self.handle_plugin_management_key(key, app_server).await?;
            }
            ActiveInputRoute::RewindEditing | ActiveInputRoute::RewindForking => {
                return Ok(Some(self.handle_rewind_key(key, config, app_server)));
            }
        }
        Ok(Some(false))
    }

    #[cfg(test)]
    pub(super) async fn handle_key<S>(
        &mut self,
        key: KeyEvent,
        config: &Config,
        app_server: &mut S,
    ) -> Result<bool>
    where
        S: AppShellBackend,
    {
        self.handle_key_with_composer_layout(
            key,
            ComposerNavigationLayout::LogicalLines,
            config,
            app_server,
        )
        .await
    }

    pub(super) async fn handle_key_in_area<S>(
        &mut self,
        area: Rect,
        key: KeyEvent,
        config: &Config,
        app_server: &mut S,
    ) -> Result<bool>
    where
        S: AppShellBackend,
    {
        self.handle_key_with_composer_layout(
            key,
            ComposerNavigationLayout::Area(area),
            config,
            app_server,
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn handle_key_with_transcript_copy<S>(
        &mut self,
        key: KeyEvent,
        config: &Config,
        app_server: &mut S,
        copy_fn: impl FnOnce(&str) -> Result<Option<crate::clipboard_copy::ClipboardLease>, String>,
    ) -> Result<bool>
    where
        S: AppShellBackend,
    {
        self.handle_key_with_composer_layout_and_transcript_copy(
            key,
            ComposerNavigationLayout::LogicalLines,
            config,
            app_server,
            copy_fn,
        )
        .await
    }

    async fn handle_key_with_composer_layout<S>(
        &mut self,
        key: KeyEvent,
        composer_navigation_layout: ComposerNavigationLayout,
        config: &Config,
        app_server: &mut S,
    ) -> Result<bool>
    where
        S: AppShellBackend,
    {
        self.handle_key_with_composer_layout_and_transcript_copy(
            key,
            composer_navigation_layout,
            config,
            app_server,
            crate::clipboard_copy::copy_to_clipboard,
        )
        .await
    }

    async fn handle_key_with_composer_layout_and_transcript_copy<S>(
        &mut self,
        key: KeyEvent,
        composer_navigation_layout: ComposerNavigationLayout,
        config: &Config,
        app_server: &mut S,
        copy_fn: impl FnOnce(&str) -> Result<Option<crate::clipboard_copy::ClipboardLease>, String>,
    ) -> Result<bool>
    where
        S: AppShellBackend,
    {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Ok(false);
        }
        self.input_hint = None;
        let contexts = self.keybinding_contexts();
        let fixed_exit = key_hint::ctrl(KeyCode::Char('c')).is_press(key)
            && (self.side_parent.is_some()
                || self.active_turn_id.is_none() && !self.has_pending_shell_command());
        let resolved = if fixed_exit {
            ResolvedKey::Key(key)
        } else {
            self.keybindings.resolve(key, contexts)
        };
        let key = match resolved {
            ResolvedKey::Navigation(key) if self.transcript_find.is_some() => {
                if key.kind == KeyEventKind::Press
                    || !matches!(key.code, KeyCode::Enter | KeyCode::Esc)
                {
                    self.handle_selector_navigation(key, app_server).await?;
                }
                return Ok(false);
            }
            ResolvedKey::Key(key) | ResolvedKey::Navigation(key) => key,
            ResolvedKey::Consumed => return Ok(false),
            ResolvedKey::Shortcut(action) => {
                if key.kind == KeyEventKind::Press {
                    self.dispatch_keybinding(action, config, app_server).await?;
                }
                return Ok(false);
            }
        };
        if self.has_pending_interactive_request() {
            if dashboard_route_from_key(key) == Some(DashboardRoute::Sessions) {
                self.dashboard_visible = true;
                self.set_dashboard_route(DashboardRoute::Sessions);
                self.session_list.focused = true;
                self.start_session_list_refresh(app_server);
                return Ok(false);
            }
            if key_hint::ctrl(KeyCode::Char('n')).is_press(key) {
                self.start_new_session(config, app_server).await?;
                return Ok(false);
            }
            if self.browsing_sessions_with_request() {
                self.handle_session_list_key(key, config, app_server)
                    .await?;
                return Ok(false);
            }
        }
        if let Some(pending) = self.pending_user_input.as_mut() {
            pending.snooze_auto_resolution();
        }
        let is_plain_text_repeat = if key.kind == KeyEventKind::Repeat
            && let KeyCode::Char(ch) = key.code
            && !ch.is_control()
            && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
        {
            self.plain_text_repeat_enabled()
        } else {
            false
        };
        if key.kind == KeyEventKind::Repeat
            && !is_plain_text_repeat
            && !matches!(
                key.code,
                KeyCode::Backspace
                    | KeyCode::Char('\u{007f}')
                    | KeyCode::Delete
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            )
        {
            return Ok(false);
        }
        if matches!(key.code, KeyCode::Modifier(_)) {
            return Ok(false);
        }
        if self.handle_text_copy_shortcut_with(key, crate::clipboard_copy::copy_to_clipboard) {
            self.exit_confirmation_pending = false;
            return Ok(false);
        }
        let is_ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c'));
        if is_ctrl_c && self.side_parent.is_some() {
            self.return_from_side(app_server).await?;
            return Ok(false);
        }
        if is_ctrl_c {
            if self.active_turn_id.is_some() {
                self.exit_confirmation_pending = false;
                self.interrupt_active_turn(app_server).await?;
                return Ok(false);
            }
            if self.has_pending_shell_command() {
                self.cancel_shell_command();
                self.exit_confirmation_pending = false;
                return Ok(false);
            }
            return Ok(self.confirm_exit());
        }
        if matches!(key.code, KeyCode::Esc) && self.has_text_selection() {
            self.exit_confirmation_pending = false;
            self.clear_text_selections();
            return Ok(false);
        }
        self.clear_transcript_text_selection();
        if !matches!(key.code, KeyCode::Esc) {
            self.exit_confirmation_pending = false;
        }
        if contexts.contains(KeymapContext::Pager)
            && self.keybindings.configured("global", "copy")
            && key_hint::ctrl(KeyCode::Char('o')).is_press(key)
        {
            self.copy_selected_transcript_with(copy_fn);
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::SHIFT)
            && (contexts.contains(KeymapContext::Composer)
                || matches!(
                    self.active_input_route(),
                    Some(ActiveInputRoute::RewindEditing)
                ))
            && self.extend_composer_selection(key, composer_navigation_layout)
        {
            self.slash_command_popup.reset();
            return Ok(false);
        }
        if let Some(exit) = self
            .handle_active_input_route(key, config, app_server, composer_navigation_layout)
            .await?
        {
            return Ok(exit);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('v')) {
            self.paste_image().await;
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('d')) {
            self.toggle_dashboard();
            if self.dashboard_visible && self.dashboard_route == DashboardRoute::Sessions {
                self.start_session_list_refresh(app_server);
            }
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('o')) {
            self.copy_selected_transcript_with(copy_fn);
            return Ok(false);
        }
        if let Some(ordinal) = response_ordinal_from_alt_key(key) {
            self.copy_response_with(ordinal, copy_fn);
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('n')) {
            self.start_new_session(config, app_server).await?;
            return Ok(false);
        }
        if let Some(route) = dashboard_route_from_key(key) {
            let route_already_visible = self.dashboard_visible && self.dashboard_route == route;
            self.dashboard_visible = true;
            self.set_dashboard_route(route);
            self.session_list.focused = route_already_visible && route == DashboardRoute::Sessions;
            if self.session_list.focused && !self.projects.groups.is_empty() {
                self.project_menu(super::project_hub::HubView::Browse);
            }
            self.settings.focused = route_already_visible && route == DashboardRoute::Settings;
            self.agents_focused = route_already_visible && route == DashboardRoute::Agents;
            if self.settings.focused {
                self.settings.reveal_selection.set(true);
            }
            if self.dashboard_focused() {
                self.dashboard_scroll.set(0);
            }
            if route == DashboardRoute::Sessions {
                self.start_session_list_refresh(app_server);
            }
            return Ok(false);
        }
        let dashboard_text_input_focused = self.dashboard_visible
            && match self.dashboard_route {
                DashboardRoute::Sessions => {
                    self.session_list.focused
                        && (self.session_list.search_active() || self.session_list.renaming())
                }
                DashboardRoute::Settings => self.settings.focused && self.settings.editing(),
                DashboardRoute::Agents | DashboardRoute::Status => false,
            };
        if self.composer.is_empty()
            && (self.dashboard_focused() && !dashboard_text_input_focused
                || text_input_action_from_key(key).is_none())
            && let Some(step) =
                dashboard_route_step_from_key(key, /*allow_word_motion_fallback*/ true)
        {
            let route = match step {
                DashboardRouteStep::Previous => self.dashboard_route.previous(),
                DashboardRouteStep::Next => self.dashboard_route.next(),
            };
            self.set_dashboard_route(route);
            if route == DashboardRoute::Sessions {
                self.start_session_list_refresh(app_server);
            }
            self.session_list.focused = false;
            self.settings.focused = false;
            self.agents_focused = false;
            return Ok(false);
        }
        let edit_previous_queued = key_hint::alt(KeyCode::Up).is_press(key);
        let edit_next_queued = key_hint::alt(KeyCode::Down).is_press(key);
        let reorder_previous_queued =
            key.modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT) && key.code == KeyCode::Up;
        let reorder_next_queued =
            key.modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT) && key.code == KeyCode::Down;
        if self.composer.queued_edit_position().is_some()
            && (reorder_previous_queued || reorder_next_queued)
        {
            self.composer
                .reorder_queued_message(if reorder_previous_queued { -1 } else { 1 });
            self.sync_composer_queue_edits(app_server);
            return Ok(false);
        }
        if self.composer.has_queued_messages() && (edit_previous_queued || edit_next_queued) {
            self.session_list.focused = false;
            self.settings.focused = false;
            self.agents_focused = false;
            self.clear_transcript_selection();
            let editing = if edit_previous_queued {
                self.composer.edit_previous_queued_message();
                self.composer.queued_edit_position().is_some()
            } else {
                self.composer.edit_next_queued_message()
            };
            if !editing {
                self.show_hint("structured queued messages cannot be edited");
            }
            self.sync_composer_queue_edits(app_server);
            return Ok(false);
        }
        if self.transcript_selection.is_some()
            && let Some(handled) = self.handle_transcript_selection_key(key)
        {
            return Ok(handled);
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            if key.code == KeyCode::Up {
                self.move_transcript_selection_up(TRANSCRIPT_SELECTION_STEP);
            } else {
                self.move_transcript_selection_down(TRANSCRIPT_SELECTION_STEP);
            }
            return Ok(false);
        }
        if self.dashboard_visible
            && self.dashboard_route == DashboardRoute::Sessions
            && self.session_list.focused
            && self
                .handle_session_list_key(key, config, app_server)
                .await?
        {
            return Ok(false);
        }
        if self.dashboard_visible
            && self.dashboard_route == DashboardRoute::Settings
            && self.settings.focused
            && self.handle_settings_key(key, app_server).await?
        {
            return Ok(false);
        }
        if self.dashboard_visible
            && self.dashboard_route == DashboardRoute::Agents
            && self.agents_focused
            && matches!(key.code, KeyCode::Enter | KeyCode::Char('m'))
            && matches!(key.modifiers, KeyModifiers::NONE)
        {
            if key.code == KeyCode::Enter {
                self.open_selected_agent_log(config, app_server);
            } else {
                self.open_agent_panel(app_server);
            }
            return Ok(false);
        }
        if self.handle_agent_activity_key(key) {
            return Ok(false);
        }
        if self.dashboard_visible
            && self.dashboard_route == DashboardRoute::Settings
            && key.modifiers == KeyModifiers::NONE
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        {
            let scroll = self.dashboard_scroll.get();
            self.dashboard_scroll.set(if key.code == KeyCode::PageUp {
                scroll.saturating_sub(DASHBOARD_PAGE_SCROLL_STEP)
            } else {
                scroll.saturating_add(DASHBOARD_PAGE_SCROLL_STEP)
            });
            return Ok(false);
        }
        if self.dashboard_focused()
            && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
        {
            return Ok(false);
        }
        match self.handle_slash_command_popup_key(key) {
            super::SlashCommandPopupKeyResult::Consumed => return Ok(false),
            super::SlashCommandPopupKeyResult::Submit
            | super::SlashCommandPopupKeyResult::Unhandled => {}
        }
        if !self.dashboard_focused()
            && let Some(result) = self.composer.edit_key(key)
        {
            self.slash_command_popup.reset();
            self.report_composer_insert(result);
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('p')) {
            self.open_command_palette();
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('m')) {
            self.open_composer_picker(super::composer_toolbar::ComposerControl::Model);
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('e')) {
            self.open_reasoning_selector();
            return Ok(false);
        }
        match key.code {
            KeyCode::Esc => Ok(self.confirm_exit()),
            KeyCode::Enter => {
                if self.reject_oversized_composer() {
                    return Ok(false);
                }
                let finished_queued_edit = self.composer.finish_queued_message_edit();
                if finished_queued_edit {
                    self.sync_composer_queue_edits(app_server);
                    return Ok(false);
                }
                let prompt = self.composer.submission_text();
                let prompt_is_empty = prompt.trim().is_empty() && !self.composer.has_images();
                if prompt_is_empty
                    && self.active_turn_id.is_none()
                    && self.composer.has_queued_messages()
                {
                    self.start_queued_message(app_server);
                    return Ok(false);
                }
                if prompt_is_empty && self.dashboard_visible {
                    match self.dashboard_route {
                        DashboardRoute::Sessions => self.session_list.focused = true,
                        DashboardRoute::Agents => self.agents_focused = true,
                        DashboardRoute::Settings => {
                            self.settings.focused = true;
                            self.settings.reveal_selection.set(true);
                        }
                        DashboardRoute::Status => {}
                    }
                    if self.dashboard_focused() {
                        self.dashboard_scroll.set(0);
                        return Ok(false);
                    }
                }
                if !prompt_is_empty {
                    if let Some(command) = LocalSlashCommand::parse(&prompt) {
                        let outcome = self
                            .run_local_slash_command(command, prompt, config, app_server)
                            .await?;
                        return Ok(outcome == LocalSlashCommandOutcome::Exit);
                    } else if let Some(command) = ShellCommand::parse(&prompt) {
                        self.start_shell_command(command, prompt);
                    } else if self.active_turn_id.is_some() {
                        self.steer_active_turn(app_server, prompt).await?;
                    } else {
                        self.submit_prompt(app_server, prompt);
                    }
                }
                Ok(false)
            }
            KeyCode::Up if key.modifiers == KeyModifiers::NONE => {
                self.move_composer_up(composer_navigation_layout);
                Ok(false)
            }
            KeyCode::Down if key.modifiers == KeyModifiers::NONE => {
                self.move_composer_down(composer_navigation_layout);
                Ok(false)
            }
            KeyCode::Up => {
                self.composer.move_up_or_recall_history();
                Ok(false)
            }
            KeyCode::Down => {
                self.composer.move_down_or_recall_history();
                Ok(false)
            }
            KeyCode::PageUp => {
                self.scroll_transcript_up(TRANSCRIPT_PAGE_SCROLL_STEP);
                Ok(false)
            }
            KeyCode::PageDown => {
                self.scroll_transcript_down(TRANSCRIPT_PAGE_SCROLL_STEP);
                Ok(false)
            }
            KeyCode::Home => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.scroll_transcript_to_top();
                }
                Ok(false)
            }
            KeyCode::End => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.scroll_transcript_to_bottom();
                }
                Ok(false)
            }
            KeyCode::Tab => {
                self.slash_command_popup.reset();
                if self.composer.queued_edit_position().is_some()
                    && key_hint::plain(KeyCode::Tab).is_press(key)
                {
                    self.composer.finish_queued_message_edit();
                    self.sync_composer_queue_edits(app_server);
                } else if self.active_turn_id.is_some()
                    && key_hint::plain(KeyCode::Tab).is_press(key)
                {
                    self.queue_current_message(app_server);
                } else {
                    let result = self.composer.insert_str("    ");
                    self.report_composer_insert(result);
                }
                Ok(false)
            }
            KeyCode::BackTab => {
                self.slash_command_popup.reset();
                let result = self.composer.insert_str("    ");
                self.report_composer_insert(result);
                Ok(false)
            }
            KeyCode::Char(_)
            | KeyCode::Backspace
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => Ok(false),
        }
    }
}
