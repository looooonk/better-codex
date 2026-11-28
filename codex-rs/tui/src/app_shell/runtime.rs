//! Fullscreen lifecycle and event-loop orchestration for the app shell.

use super::BACKEND_ACTION_POLL_INTERVAL;
use super::LocalSlashCommandOutcome;
use super::ResumeCwdRuntime;
use super::ShellClientConfig;
use super::ShellState;
use super::backend::AppShellBackend;
use super::backend::shutdown_app_shell_backend;
use super::backend_actions::TurnSubmission;
use super::local_app_theme;
use super::render::draw_shell;
use super::shell_layout::terminal_size_supported;
use super::startup_model_migration;
use super::vim_input;
use crate::app_exit::AppExitInfo;
use crate::app_exit::ExitReason;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::AppServerStartedThread;
use crate::app_server_session::writer_handoff;
use crate::legacy_core::config::Config;
use crate::resume_picker::SessionSelection;
use crate::token_usage::TokenUsage;
use crate::tui;
use crate::tui::TuiEvent;
use crate::workspace_command::AppServerWorkspaceCommandRunner;
use color_eyre::Result;
use color_eyre::eyre::WrapErr;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tokio_stream::StreamExt;

const APP_SERVER_FRAME_INTERVAL: Duration = Duration::from_millis(33);
const AGENT_HISTORY_POLL_INTERVAL: Duration = Duration::from_millis(50);
const RATE_LIMITS_REFRESH_INTERVAL: Duration = Duration::from_secs(/*secs*/ 60);
const WORKSPACE_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(/*secs*/ 5);
const STATUS_SPINNER_FRAME_INTERVAL: Duration = Duration::from_millis(120);
const TURN_TIMER_REFRESH_INTERVAL: Duration = Duration::from_secs(/*secs*/ 1);
const TERMINAL_RESIZE_SETTLE_DELAY: Duration = Duration::from_secs(/*secs*/ 15);

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    tui: &mut tui::Tui,
    mut app_server: AppServerSession,
    mut config: Config,
    resume_cwd_runtime: ResumeCwdRuntime,
    initial_prompt: Option<String>,
    initial_images: Vec<std::path::PathBuf>,
    session_selection: SessionSelection,
    startup_bootstrap: Option<crate::app_server_session::AppServerBootstrap>,
    worktree_runtime: crate::managed_worktree::WorktreeRuntime,
) -> Result<AppExitInfo> {
    tui.enter_alt_screen()
        .wrap_err("failed to enter fullscreen app shell")?;
    tui.frame_requester().schedule_frame();

    let bootstrap = match startup_bootstrap {
        Some(bootstrap) => bootstrap,
        None => app_server.bootstrap(&config).await?,
    };
    if startup_model_migration::run_model_migration_onboarding(
        tui,
        &mut app_server,
        &mut config,
        bootstrap.default_model.as_str(),
        &bootstrap.available_models,
    )
    .await?
    .is_exit()
    {
        app_server
            .shutdown()
            .await
            .inspect_err(|err| {
                tracing::warn!("app-server shutdown failed: {err}");
            })
            .ok();
        return Ok(AppExitInfo {
            token_usage: TokenUsage::default(),
            thread_id: None,
            resume_hint: None,
            update_action: None,
            exit_reason: ExitReason::UserRequested,
        });
    }

    let fallback_model = config
        .model
        .clone()
        .unwrap_or_else(|| bootstrap.default_model.clone());
    let workspace_command_runner = Arc::new(AppServerWorkspaceCommandRunner::new(
        app_server.request_handle(),
    ));

    let restoring_session = matches!(
        session_selection,
        SessionSelection::Resume(_) | SessionSelection::Fork(_)
    );
    let mut writer_wait = app_server.writer_handoff.subscribe();
    let mut tui_events = tui.event_stream();
    let start_result = {
        let start = start_selected_session(&mut app_server, &config, session_selection);
        tokio::pin!(start);
        let mut tick = tokio::time::interval(STATUS_SPINNER_FRAME_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut frame = 0usize;
        loop {
            let waiting = writer_wait.borrow().clone();
            tokio::select! {
                biased;
                result = &mut start => break result,
                _ = writer_wait.changed() => {}
                event = tui_events.next(), if waiting.is_some() => {
                    if (event.is_none() || matches!(event, Some(TuiEvent::Key(key)) if cancels_handoff(key)))
                        && let Some(waiting) = &waiting {
                        waiting.cancel();
                    }
                }
                _ = tick.tick() => {
                    let height = tui.terminal.size()?.height;
                    let message = if waiting.is_some() { writer_handoff::WAIT_MESSAGE } else { "Loading session..." };
                    tui.draw(height, |f| super::start_logo::render_loading(f.area(), frame, message, f.buffer))?;
                    if config.animations { frame = frame.wrapping_add(1); }
                }
            }
        }
    };
    let started = match start_result {
        Err(error) if error.is::<writer_handoff::Canceled>() => {
            app_server.shutdown().await?;
            return Ok(AppExitInfo {
                token_usage: TokenUsage::default(),
                thread_id: None,
                resume_hint: None,
                update_action: None,
                exit_reason: ExitReason::UserRequested,
            });
        }
        result => result?,
    };
    if let Some(worktree) = &worktree_runtime.startup {
        worktree.bind(started.session.thread_id)?;
    }
    let AppServerStartedThread {
        session,
        thread_status,
        turns,
        timeline,
        agent_threads,
        agent_history_task,
    } = started;
    let client_config_path = local_app_theme::selected_config_path(&config);
    let mut shell = ShellState::new(
        session,
        fallback_model,
        bootstrap.available_models,
        ShellClientConfig {
            codex_home: config.codex_home.to_path_buf(),
            config_path: client_config_path,
            app_theme: crate::app_theme::configured(&config),
            tui_theme: config.tui_theme.clone(),
            shimmer_enabled: config.tui_effects.shimmer,
            animations: config.animations,
            show_tooltips: config.show_tooltips,
        },
        resume_cwd_runtime,
    );
    if !restoring_session {
        shell.show_new_session(None);
    }
    if restoring_session || shell.model_provider_id != config.model_provider_id {
        shell.refresh_session_models(&app_server);
    }
    let mut permission_defaults = super::permission_modes::WorkspacePermissionDefaults::default();
    shell.configure_permission_picker(&config);
    shell.service_tier_features = config.features.get().clone();
    let invalid_display_items = shell.status_surfaces.configure(&config);
    if !invalid_display_items.is_empty() {
        shell.push_error(format!(
            "Unknown title/status items: {}",
            invalid_display_items.join(", ")
        ));
    }
    shell.worktree_loader = Some(worktree_runtime.loader.clone());
    shell.voice.configure(&config);
    shell.keybindings = super::keybindings::ShellKeymap::from_config(&config.tui_keymap)
        .map_err(|error| color_eyre::eyre::eyre!(error))?;
    shell.pets.configure(&config, tui.frame_requester());
    shell.graphics.get_mut().configure(tui.frame_requester());
    if shell.equation_preference().is_file()
        && let Err(reason) = shell.graphics.get_mut().enable()
    {
        shell.settings.set_error(reason);
    }
    shell.automatic_recap.enabled = config.tui_auto_recap;
    shell.workspace_command_runner = Some(workspace_command_runner.clone());
    shell.restore_thread_lifecycle(thread_status, &turns);
    shell.ingest_thread_history(turns, timeline);
    shell.install_agent_history(agent_threads, agent_history_task);
    let mut session_list = std::mem::take(&mut shell.session_list);
    session_list.remember_open(&shell);
    shell.session_list = session_list;
    for error in tui.take_startup_errors() {
        shell.push_error(error);
    }
    // Paint the restored conversation and start accepting input before secondary dashboard data
    // completes. These lookups can cross a remote app-server boundary, so their results are
    // revision-guarded and applied from the event loop as they become available.
    shell.attach_image_paths(initial_images).await?;
    let mut pending_initial_prompt = initial_prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .or_else(|| shell.composer.has_images().then(String::new));
    let has_initial_prompt = pending_initial_prompt.is_some();
    let terminal_size_tags = if crate::terminal_size_telemetry::enabled(&config) {
        vec![(
            "backend",
            if app_server.uses_embedded_app_server() {
                "in_process"
            } else if app_server.uses_remote_workspace() {
                "remote"
            } else {
                "local_daemon"
            },
        )]
    } else {
        Vec::new()
    };
    let mut last_observed_turn = None;
    let mut last_screen_size = tui.terminal.size()?;
    let mut settled_size_tags = crate::terminal_size_telemetry::tags(last_screen_size);
    let mut pending_resize = None;
    draw_shell(tui, &shell)?;
    shell.start_initial_dashboard_hydration(&app_server);
    shell.request_queue_hydration(&app_server);
    if !has_initial_prompt {
        shell.start_initial_goal_hydration(&app_server);
    }

    let run_result: Result<ExitReason> = async {
        let mut automatic_recap_poll = tokio::time::interval(Duration::from_secs(/*secs*/ 1));
        automatic_recap_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut agent_history_poll = tokio::time::interval(AGENT_HISTORY_POLL_INTERVAL);
        agent_history_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut backend_action_poll = tokio::time::interval(BACKEND_ACTION_POLL_INTERVAL);
        backend_action_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rate_limits_refresh = tokio::time::interval_at(
            tokio::time::Instant::now() + RATE_LIMITS_REFRESH_INTERVAL,
            RATE_LIMITS_REFRESH_INTERVAL,
        );
        rate_limits_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut workspace_status_poll = tokio::time::interval_at(
            tokio::time::Instant::now() + WORKSPACE_STATUS_POLL_INTERVAL,
            WORKSPACE_STATUS_POLL_INTERVAL,
        );
        workspace_status_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut status_spinner = tokio::time::interval(STATUS_SPINNER_FRAME_INTERVAL);
        status_spinner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut animation_refresh = tokio::time::interval(Duration::from_millis(/*millis*/ 40));
        animation_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut turn_timer_refresh = tokio::time::interval_at(
            tokio::time::Instant::now() + TURN_TIMER_REFRESH_INTERVAL,
            TURN_TIMER_REFRESH_INTERVAL,
        );
        turn_timer_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let exit_reason = 'event_loop: loop {
            if permission_defaults.refresh(&mut shell, &config, &worktree_runtime.loader, &app_server).await {
                tui.frame_requester().schedule_frame();
            }
            let animate_ultra = shell.animations && shell.selector.as_ref().is_some_and(super::selector::SelectorState::shows_ultra);
            let animate_activity = shell.animations && shell.shimmer_enabled && shell.active_turn_id.is_some();
            shell.refresh_status_metadata(&app_server);
            shell.poll_automatic_recap(tui.is_focused(), &config, &app_server);
            let terminal_size = tui.terminal.size()?;
            if !crate::terminal_size_telemetry::enabled(&config) || terminal_size_tags.is_empty() {
                pending_resize = None;
                settled_size_tags = crate::terminal_size_telemetry::tags(terminal_size);
            } else if terminal_size != last_screen_size {
                pending_resize = Some((terminal_size, tokio::time::Instant::now() + TERMINAL_RESIZE_SETTLE_DELAY));
            }
            last_screen_size = terminal_size;
            if let Some(turn_id) = shell.active_turn_id.as_ref()
                && last_observed_turn.as_ref() != Some(&(shell.thread_id, turn_id.clone()))
                && crate::terminal_size_telemetry::enabled(&config)
            {
                crate::terminal_size_telemetry::record(&terminal_size_tags, &config, "turn_start", terminal_size);
                last_observed_turn = Some((shell.thread_id, turn_id.clone()));
            }
            if terminal_size_supported(terminal_size.width, terminal_size.height)
                && let Some(prompt) = pending_initial_prompt.take()
            {
                shell.start_turn(&app_server, prompt, TurnSubmission::Initial);
                tui.frame_requester().schedule_frame();
            }
            let user_input_auto_resolution_deadline =
                shell.next_input_deadline();
            select! {
                _ = writer_wait.changed() => {
                    shell.waiting_for_writer = writer_wait.borrow().is_some();
                    tui.frame_requester().schedule_frame();
                }
                _ = automatic_recap_poll.tick() => {},
                event = tui_events.next() => {
                    let Some(event) = event else {
                        break ExitReason::UserRequested;
                    };
                    let size = tui.terminal.size()?;
                    let accepts_interaction = terminal_size_supported(size.width, size.height);
                    match event {
                        TuiEvent::Key(key) => {
                            if cancels_handoff(key)
                                && let Some(waiting) = writer_wait.borrow().as_ref()
                            {
                                waiting.cancel();
                                continue;
                            }
                            if !accepts_interaction {
                                let exits_warning = key.kind == KeyEventKind::Press
                                    && (matches!(key.code, KeyCode::Esc)
                                        || (key.modifiers.contains(KeyModifiers::CONTROL)
                                            && matches!(key.code, KeyCode::Char('c'))));
                                if exits_warning {
                                    break ExitReason::UserRequested;
                                }
                                continue;
                            }
                            let area = ratatui::layout::Rect::new(
                                /*x*/ 0,
                                /*y*/ 0,
                                size.width,
                                size.height,
                            );
                            if shell.handle_dashboard_resize_key(area, key) {
                                tui.frame_requester().schedule_frame();
                                continue;
                            }
                            match shell
                                .handle_key_in_area(area, key, &config, &mut app_server)
                                .await
                            {
                                Ok(true) => break ExitReason::UserRequested,
                                Ok(false) => {}
                                Err(err) => shell.report_action_error("action failed", err),
                            }
                            while let Some(request) = shell.take_vim_input_request() {
                                let originating_thread_id = request.thread_id();
                                let question = request.question.clone();
                                let replaced_draft = request.replaced_draft().map(str::to_string);
                                draw_shell(tui, &shell)?;
                                shell.pets.clear()?;
                                crate::terminal_title::clear_managed_terminal_title();
                                let wait_outcome = tui
                                    .with_restored_terminal(|| {
                                        vim_input::wait_while_processing_events(
                                            &mut shell,
                                            &mut app_server,
                                            vim_input::run(request),
                                        )
                                    })
                                    .await
                                    .wrap_err("failed to restore terminal around Vim input")?;
                                let result = match wait_outcome {
                                    vim_input::VimInputWaitOutcome::Completed(result) => result,
                                    vim_input::VimInputWaitOutcome::AppServerDisconnected => {
                                        shell.push_system("app-server disconnected");
                                        break 'event_loop ExitReason::Fatal(
                                            "app-server disconnected".to_string(),
                                        );
                                    }
                                };
                                if let Some((source, position)) = question {
                                    shell.complete_question_editor(originating_thread_id, source, position, result, &mut app_server).await?;
                                    continue;
                                }
                                if originating_thread_id == shell.thread_id
                                    && replaced_draft.as_deref() == Some(shell.composer.submission_text().as_str())
                                    && matches!(&result, Ok(vim_input::VimInputOutcome::Submit(_) | vim_input::VimInputOutcome::ReturnDraft(_)))
                                { shell.composer.clear_text(); }
                                match shell
                                    .complete_vim_input(
                                        originating_thread_id,
                                        result,
                                        &config,
                                        &mut app_server,
                                    )
                                    .await
                                {
                                    Ok(LocalSlashCommandOutcome::Continue) => {}
                                    Ok(LocalSlashCommandOutcome::Exit) => {
                                        break 'event_loop ExitReason::UserRequested;
                                    }
                                    Err(err) => {
                                        shell.report_action_error("failed to submit Vim input", err);
                                    }
                                }
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::MouseClick(position) => {
                            if !accepts_interaction {
                                continue;
                            }
                            if let Err(err) = shell
                                .handle_mouse_selection_down(
                                    ratatui::layout::Rect::new(
                                        /*x*/ 0,
                                        /*y*/ 0,
                                        size.width,
                                        size.height,
                                    ),
                                    position,
                                    &config,
                                    &mut app_server,
                                )
                                .await
                            {
                                shell.report_action_error("action failed", err);
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::MouseDrag(position) => {
                            if !accepts_interaction {
                                continue;
                            }
                            shell.handle_mouse_selection_drag(
                                ratatui::layout::Rect::new(
                                    /*x*/ 0,
                                    /*y*/ 0,
                                    size.width,
                                    size.height,
                                ),
                                position,
                            );
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::MouseRelease(position) => {
                            if !accepts_interaction {
                                continue;
                            }
                            if let Err(err) = shell
                                .handle_mouse_selection_release(
                                    ratatui::layout::Rect::new(
                                        /*x*/ 0,
                                        /*y*/ 0,
                                        size.width,
                                        size.height,
                                    ),
                                    position,
                                    &config,
                                    &mut app_server,
                                )
                                .await
                            {
                                shell.report_action_error("action failed", err);
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::MouseMove(position) => {
                            if !accepts_interaction {
                                continue;
                            }
                            if shell.set_pointer_position(position) {
                                tui.frame_requester().schedule_frame();
                            }
                        }
                        TuiEvent::MouseScroll {
                            position,
                            direction,
                        } => {
                            if !accepts_interaction {
                                continue;
                            }
                            let load_more = shell.handle_mouse_scroll(
                                ratatui::layout::Rect::new(
                                    /*x*/ 0,
                                    /*y*/ 0,
                                    size.width,
                                    size.height,
                                ),
                                position,
                                direction,
                            );
                            if load_more {
                                shell.start_session_list_next_page(&app_server);
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::Paste(text) => {
                            if !accepts_interaction {
                                continue;
                            }
                            shell.insert_pasted_text(&text);
                            tui.frame_requester().schedule_frame();
                        }
                        TuiEvent::Resize => {
                            shell.cancel_dashboard_resize();
                            shell.clear_text_selections();
                            shell.clear_pointer_position();
                            draw_shell(tui, &shell)?;
                            shell.fill_session_viewport(&app_server);
                        }
                        TuiEvent::Draw => {
                            draw_shell(tui, &shell)?;
                            shell.fill_session_viewport(&app_server);
                        }
                    }
                }
                event = app_server.next_event() => {
                    match event {
                        Some(event) => {
                            match shell.handle_app_server_event(&mut app_server, event).await {
                                Ok(false) => {}
                                Ok(true) => tui.frame_requester().schedule_frame_in(APP_SERVER_FRAME_INTERVAL),
                                Err(err) => {
                                    shell.report_action_error("failed to handle app-server event", err);
                                    tui.frame_requester().schedule_frame();
                                }
                            }
                        }
                        None => {
                            shell.push_system("app-server disconnected");
                            break ExitReason::Fatal("app-server disconnected".to_string());
                        }
                    }
                }
                _ = agent_history_poll.tick(), if shell.agent_panel.is_some() || shell.has_view_work() || shell.hidden_sessions().any(ShellState::has_view_work) => {
                    for session in shell.hidden_sessions_mut().filter(|s| s.has_view_work()) {
                        session.poll_session_views(&app_server).await;
                    }
                    let changed = shell.poll_agent_panel(&app_server).await;
                    if shell.poll_session_views(&app_server).await || changed {
                        tui.frame_requester().schedule_frame();
                    }
                }
                _ = backend_action_poll.tick(), if shell.has_action_work() || shell.hidden_sessions().any(ShellState::has_action_work) || shell.pending_worktree.is_some() || shell.pets.has_work() => {
                    let mut changed = shell.poll_pets().await;
                    changed |= shell.poll_managed_worktree(&mut config, &app_server).await;
                    for session in shell.hidden_sessions_mut().filter(|s| s.has_action_work()) {
                        let was_working = session.session_working();
                        session.poll_session_actions(&mut app_server, super::session_events::Visibility::Background).await;
                        changed |= was_working != session.session_working();
                    }
                    changed |= shell.poll_session_actions(&mut app_server, super::session_events::Visibility::Foreground).await;
                    if changed {
                        tui.frame_requester().schedule_frame();
                    }
                }
                _ = rate_limits_refresh.tick() => {
                    for session in shell.hidden_sessions_mut() {
                        if session.active_goal.as_ref().is_some_and(|goal|
                            goal.status == codex_app_server_protocol::ThreadGoalStatus::UsageLimited) {
                            session.request_rate_limits_refresh();
                        }
                    }
                    shell.request_rate_limits_refresh();
                    shell.request_thread_usage_refresh();
                }
                _ = workspace_status_poll.tick() => {
                    shell.poll_workspace_status_if_visible();
                }
                _ = tokio::time::sleep_until(
                    user_input_auto_resolution_deadline
                        .unwrap_or_else(tokio::time::Instant::now)
                ), if user_input_auto_resolution_deadline.is_some() => {
                    if shell.resolve_due_inputs(&app_server) {
                        tui.frame_requester().schedule_frame();
                    }
                }
                _ = animation_refresh.tick(), if animate_ultra || animate_activity => {
                    if animate_ultra && let Some(selector) = shell.selector.as_mut() {
                        selector.advance_rainbow();
                    }
                    tui.frame_requester().schedule_frame();
                }
                _ = status_spinner.tick() => {
                    if let Some((expected, deadline)) = pending_resize
                        && tokio::time::Instant::now() >= deadline
                    {
                        let actual = tui.terminal.size()?;
                        if actual != expected {
                            pending_resize = Some((actual, tokio::time::Instant::now() + TERMINAL_RESIZE_SETTLE_DELAY));
                        } else {
                            let tags = crate::terminal_size_telemetry::tags(actual);
                            if tags != settled_size_tags && crate::terminal_size_telemetry::enabled(&config) {
                                crate::terminal_size_telemetry::record(&terminal_size_tags, &config, "resize", actual);
                            }
                            settled_size_tags = tags;
                            pending_resize = None;
                        }
                    }
                    let animate_session_rows = tui.is_focused() && shell.animations && shell.dashboard_visible
                        && shell.dashboard_route == super::DashboardRoute::Sessions
                        && (shell.session_working() || shell.hidden_sessions().any(ShellState::session_working));
                    if animate_session_rows || shell.status_spinner_active() || (tui.is_focused() && shell.start_logo_animates()) {
                        shell.chrome_animation_frame = shell.chrome_animation_frame.wrapping_add(1);
                        tui.frame_requester().schedule_frame();
                    }
                }
                _ = turn_timer_refresh.tick(), if shell.turn_started_at.is_some() => {
                    tui.frame_requester().schedule_frame();
                }
            }
        };
        Ok(exit_reason)
    }
    .await;

    let pet_clear_result = shell.pets.clear();
    let mut subscriptions = std::collections::HashSet::new();
    let mut parked = std::mem::take(&mut shell.background_sessions);
    let mut parent = shell.side_parent.take();
    for session in parked
        .values_mut()
        .map(Box::as_mut)
        .chain(parent.as_deref_mut())
        .chain(std::iter::once(&mut shell))
    {
        session.cancel_shell_command();
        session.close_agent_views();
        session.close_tool_output();
        session.close_diff_view();
        session.close_account_auth(&mut app_server).await;
        session.cancel_agent_history().await;
        subscriptions.extend(session.tracked_thread_ids());
        session.cancel_session_hydration();
        session.finish_subscription_cleanup().await;
    }
    app_server
        .unsubscribe_threads(subscriptions.into_iter().collect())
        .await;
    shutdown_app_shell_backend(app_server)
        .await
        .inspect_err(|err| {
            tracing::warn!("app-server shutdown failed: {err}");
        })
        .ok();
    let exit_reason = run_result?;
    pet_clear_result?;

    Ok(AppExitInfo {
        token_usage: shell.token_usage.clone(),
        thread_id: Some(shell.thread_id),
        resume_hint: shell.resume_hint(),
        update_action: shell.pending_update_action,
        exit_reason,
    })
}

fn cancels_handoff(key: crossterm::event::KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && (key.code == KeyCode::Esc
            || key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
}

pub(super) async fn start_selected_session<S>(
    app_server: &mut S,
    config: &Config,
    session_selection: SessionSelection,
) -> Result<crate::app_server_session::AppServerStartedThread>
where
    S: AppShellBackend,
{
    match session_selection {
        SessionSelection::StartFresh | SessionSelection::Exit => {
            app_server
                .start_thread_with_session_start_source(
                    config,
                    Some(codex_app_server_protocol::ThreadStartSource::Startup),
                    /*model_provider_override*/ None,
                    /*project*/ None,
                )
                .await
        }
        SessionSelection::Resume(target) => {
            app_server
                .resume_thread(config.clone(), target.thread_id)
                .await
        }
        SessionSelection::Fork(target) => {
            app_server
                .fork_thread(config.clone(), target.thread_id)
                .await
        }
    }
}
