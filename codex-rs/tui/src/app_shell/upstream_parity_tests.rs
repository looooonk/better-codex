use super::*;
use codex_app_server_protocol::ThreadItemPayload;
use pretty_assertions::assert_eq;

#[test]
fn tier_selector_respects_independent_feature_gates() {
    let mut shell = ShellState::snapshot_fixture();
    shell.available_models = vec![model_preset_fixture(
        &shell.model,
        /*show_in_picker*/ true,
        ReasoningEffort::Medium,
        &[ReasoningEffort::Medium],
        &["priority", "ultrafast", "flex"],
    )];
    shell.service_tier = None;
    shell
        .service_tier_features
        .disable(codex_features::Feature::FastMode);
    shell.open_composer_picker(crate::app_shell::composer_toolbar::ComposerControl::ServiceTier);
    assert_eq!(
        shell.selector,
        Some(selector::SelectorState::service_tiers(
            &selector::ServiceTierValue::Default,
            &shell.available_models[0].service_tiers[1..],
        ))
    );
    insta::assert_snapshot!(
        "independent_service_tiers",
        render_shell(&shell, Rect::new(0, 0, 100, 26))
    );

    shell
        .service_tier_features
        .disable(codex_features::Feature::UltrafastMode);
    shell.open_composer_picker(crate::app_shell::composer_toolbar::ComposerControl::ServiceTier);
    assert_eq!(
        shell.selector,
        Some(selector::SelectorState::service_tiers(
            &selector::ServiceTierValue::Default,
            &shell.available_models[0].service_tiers[2..],
        ))
    );
}

#[tokio::test]
async fn account_refresh_updates_both_shell_and_backend_catalogs() {
    let mut shell = ShellState::snapshot_fixture();
    let backend = RecordingBackend::default();
    let models = shell.available_models.clone();
    let refreshed = models.clone();
    let thread_id = shell.thread_id;
    shell.start_backend_action(ActionGroup::Workspace, "refreshing account", async move {
        BackendActionResult::Workspace {
            thread_id,
            result: Ok(workspace_requests::WorkspaceResponse::AccountChanged {
                models: Ok(refreshed),
            }),
        }
    });
    complete_backend_actions(&mut shell, &backend).await;
    assert_eq!(
        (
            &shell.available_models,
            &*backend.available_models.lock().unwrap()
        ),
        (&models, &models)
    );
}

#[test]
fn provider_selection_preserves_current_session_until_new() {
    let mut shell = ShellState::snapshot_fixture();
    let current = (shell.model_provider_id.clone(), shell.model.clone());
    shell.complete_workspace_request(
        shell.thread_id,
        Ok(workspace_requests::WorkspaceResponse::ProviderSelected {
            id: "gateway".into(),
            model: Some("gateway-model".into()),
        }),
    );
    assert_eq!(
        (shell.model_provider_id.clone(), shell.model.clone()),
        current
    );
    assert_eq!(
        (
            shell.next_model_provider.as_deref(),
            shell.next_provider_model.as_deref()
        ),
        (Some("gateway"), Some("gateway-model"))
    );
    shell.dashboard_visible = false;
    insta::assert_snapshot!(
        "provider_selection",
        render_shell(&shell, Rect::new(0, 0, 100, 26))
    );
}

#[tokio::test]
async fn new_session_applies_pending_provider_and_refreshes_its_catalog() {
    let mut shell = ShellState::snapshot_fixture();
    shell.active_turn_id = None;
    shell.composer.clear();
    let mut backend = RecordingBackend::default();
    shell.complete_workspace_request(
        shell.thread_id,
        Ok(workspace_requests::WorkspaceResponse::ProviderSelected {
            id: "gateway".into(),
            model: Some("gateway-model".into()),
        }),
    );
    shell
        .start_new_session(&test_config().await, &mut backend)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while shell.has_pending_backend_action(ActionGroup::SessionSwitch) {
            tokio::task::yield_now().await;
            shell
                .poll_backend_actions(
                    &backend,
                    crate::app_shell::session_events::Visibility::Foreground,
                )
                .await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *backend.start_provider_overrides.lock().unwrap(),
        vec![Some("gateway".into())]
    );
    let configs = backend.start_configs();
    assert_eq!(
        (
            configs[0].model.as_deref(),
            configs[0].model_reasoning_effort.as_ref()
        ),
        (Some("gateway-model"), None)
    );
    assert_eq!(
        (&shell.next_model_provider, &shell.next_provider_model),
        (&None, &None)
    );
    assert!(shell.has_pending_backend_action(ActionGroup::ModelCatalog));
}

#[test]
fn saved_account_reauthentication_uses_browser_controls() {
    let mut shell = ShellState::snapshot_fixture();
    shell.complete_workspace_request(
        shell.thread_id,
        Ok(workspace_requests::WorkspaceResponse::AccountLogin {
            login_id: "saved-login".into(),
            auth_url: "https://auth.example.test/workspace".into(),
        }),
    );
    assert!(shell.pending_account_auth.is_some());
    insta::assert_snapshot!(
        "saved_account_login",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

fn verification_request() -> ServerRequest {
    let mut request = mcp_url_elicitation_request();
    let ServerRequest::McpServerElicitationRequest { params, .. } = &mut request else {
        unreachable!()
    };
    params.request = McpServerElicitationRequest::UserVerification {
        meta: None,
        title: "Approve production access".to_string(),
        description: "Verify with your device to continue.".to_string(),
        challenge: "dGVzdA".to_string(),
    };
    request
}

#[test]
fn sol_catalog_supports_current_model_and_reasoning_controls() {
    let mut shell = ShellState::snapshot_fixture();
    shell.model = "gpt-6.2-sol".to_string();
    shell.reasoning_effort = Some(ReasoningEffort::Ultra);
    shell.available_models = codex_models_manager::bundled_models_response()
        .unwrap()
        .models
        .into_iter()
        .map(Into::into)
        .collect();
    shell.open_composer_picker(crate::app_shell::composer_toolbar::ComposerControl::Model);
    insta::assert_snapshot!(
        "sol_model_selector",
        render_shell(&shell, Rect::new(0, 0, 100, 30))
    );
    shell.open_reasoning_selector();
    insta::assert_snapshot!(
        "sol_reasoning_selector",
        render_shell(&shell, Rect::new(0, 0, 100, 30))
    );
}

#[test]
fn verification_requires_proof_and_displays_native_approval() {
    let mut shell = ShellState::snapshot_fixture();
    shell.pending_elicitation = PendingElicitation::from_request(&verification_request());
    assert_eq!(
        shell
            .pending_elicitation
            .as_ref()
            .unwrap()
            .result(ElicitationChoice::Accept),
        Err("device verification must finish before accepting".to_string())
    );
    insta::assert_snapshot!(
        "device_verification",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

#[tokio::test]
async fn cancelling_verification_discards_a_late_background_result() {
    let mut shell = ShellState::snapshot_fixture();
    let mut backend = RecordingBackend::default();
    shell.pending_elicitation = PendingElicitation::from_request(&verification_request());
    shell
        .resolve_pending_elicitation(&mut backend, ElicitationChoice::Accept)
        .await
        .unwrap();
    assert!(shell.has_pending_backend_action(ActionGroup::UserVerification));
    shell
        .resolve_pending_elicitation(&mut backend, ElicitationChoice::Cancel)
        .await
        .unwrap();
    complete_backend_actions(&mut shell, &backend).await;
    assert!(shell.pending_elicitation.is_none());
    assert_eq!(
        *backend.resolved_requests.lock().unwrap(),
        vec![(
            RequestId::Integer(45),
            json!({ "action": "cancel", "content": null, "_meta": null })
        )]
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn nonblocking_input_uses_native_deadline_and_user_interaction_snoozes_it() {
    let mut request = tool_user_input_request();
    let ServerRequest::ToolRequestUserInput { params, .. } = &mut request else {
        unreachable!()
    };
    params.auto_resolution_ms = Some(1);
    let blocking = PendingUserInput::from_request(&request).unwrap();
    assert_eq!(blocking.auto_resolution_ms(), None);
    let ServerRequest::ToolRequestUserInput { params, .. } = &mut request else {
        unreachable!()
    };
    params.is_blocking = false;
    params.auto_resolution_ms = None;
    let mut pending = PendingUserInput::from_request(&request).unwrap();
    assert_eq!(pending.auto_resolution_ms(), Some(120_000));
    pending.snooze_auto_resolution();
    assert_eq!(pending.auto_resolution_ms(), None);
}

#[test]
fn native_function_outputs_are_visible_in_the_transcript() {
    let mut shell = ShellState::snapshot_fixture();
    shell.ingest_completed_item(
        ThreadItem::untimed(ThreadItemPayload::FunctionCallOutput {
            id: "native-function-output".to_string(),
            namespace: Some("functions".to_string()),
            name: "lookup".to_string(),
            output: codex_protocol::models::FunctionCallOutputBody::Text(
                "Found the requested record.".to_string(),
            ),
        }),
        CompletedItemOrigin::Live,
    );
    insta::assert_snapshot!(
        "native_function_output",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

#[test]
fn hook_completion_updates_activity_with_its_output() {
    let mut shell = ShellState::snapshot_fixture();
    let mut run = codex_app_server_protocol::HookRunSummary {
        id: "post-tool-check".to_string(),
        event_name: codex_app_server_protocol::HookEventName::PostToolUse,
        handler_type: codex_app_server_protocol::HookHandlerType::Command,
        execution_mode: codex_app_server_protocol::HookExecutionMode::Sync,
        scope: codex_app_server_protocol::HookScope::Turn,
        source_path: AbsolutePathBuf::from_absolute_path_checked(
            "/workspace/better-codex/config.toml",
        )
        .unwrap()
        .into(),
        source: codex_app_server_protocol::HookSource::Project,
        display_order: 0,
        status: codex_app_server_protocol::HookRunStatus::Running,
        status_message: None,
        started_at: 1,
        completed_at: None,
        duration_ms: None,
        entries: Vec::new(),
    };
    shell.record_hook_activity(run.clone());
    run.status = codex_app_server_protocol::HookRunStatus::Completed;
    run.status_message = Some("Workspace checks passed.".to_string());
    shell.record_hook_activity(run);
    insta::assert_snapshot!(
        "hook_activity",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

#[tokio::test]
async fn side_conversation_preserves_the_running_parent_and_draft() {
    let mut shell = ShellState::snapshot_fixture();
    let mut backend = RecordingBackend::default();
    let parent_id = shell.thread_id;
    shell.clear_streaming_assistant();
    shell.active_turn_id = Some("parent-turn".to_string());
    shell.composer.set_text("keep my draft");
    let side_id = test_thread_id("11111111-1111-4111-8111-111111111111");
    shell.complete_side_fork(
        &backend,
        parent_id,
        String::new(),
        Ok(started_thread(
            "Side conversation",
            side_id,
            Some(parent_id),
        )),
    );
    assert_eq!(shell.thread_id, side_id);
    assert!(
        shell
            .transcript
            .iter()
            .all(|line| line.kind != TranscriptKind::User)
    );
    shell
        .handle_app_server_event(
            &mut backend,
            AppServerEvent::ServerNotification(Box::new(ServerNotification::AgentMessageDelta(
                codex_app_server_protocol::AgentMessageDeltaNotification {
                    thread_id: parent_id.to_string(),
                    turn_id: "parent-turn".to_string(),
                    item_id: "parent-answer".to_string(),
                    delta: "Still working in the main conversation.".to_string(),
                },
            ))),
        )
        .await
        .unwrap();
    insta::assert_snapshot!(
        "side_conversation",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
    shell.return_from_side(&mut backend).await.unwrap();
    assert_eq!(
        (
            shell.thread_id,
            shell.active_turn_id.as_deref(),
            shell.composer.text()
        ),
        (parent_id, Some("parent-turn"), "keep my draft")
    );
    assert_eq!(
        shell.streaming_assistant,
        "Still working in the main conversation."
    );
}

#[test]
fn resumed_view_only_agents_cannot_receive_turns() {
    let mut shell = ShellState::snapshot_fixture();
    let backend = RecordingBackend::default();
    let mut started = started_thread(
        "Approval reviewer",
        test_thread_id("11111111-1111-4111-8111-111111111111"),
        None,
    );
    started.session.can_accept_direct_input = false;
    shell.replace_started_session(started);
    shell.submit_prompt(&backend, "Run this anyway".to_string());
    assert!(!shell.has_pending_backend_action(ActionGroup::TurnStart));
    assert!(backend.calls.lock().unwrap().is_empty());
    insta::assert_snapshot!(
        "view_only_agent",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

#[tokio::test]
async fn guardian_warning_is_retained_in_diagnostics_while_the_tool_displays_the_review() {
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::GuardianWarningNotification;
    use codex_app_server_protocol::ServerNotification;
    let mut shell = ShellState::snapshot_fixture();
    let mut backend = RecordingBackend::default();
    let hint = shell.input_hint.clone();
    let message = "Automatic approval review approved".to_string();
    let warning = GuardianWarningNotification {
        thread_id: shell.thread_id.to_string(),
        message: message.clone(),
    };
    shell
        .handle_app_server_event(
            &mut backend,
            AppServerEvent::ServerNotification(Box::new(ServerNotification::GuardianWarning(
                warning,
            ))),
        )
        .await
        .unwrap();
    assert_eq!(shell.input_hint, hint);
    shell.show_warnings();
    assert!(render_shell(&shell, Rect::new(0, 0, 100, 26)).contains(&message));
}

#[tokio::test]
async fn guardian_review_reports_terminal_decision_without_creating_duplicate_activity() {
    let config = test_config().await;
    let mut backend = RecordingBackend::default();
    let mut shell = ShellState::snapshot_fixture();
    shell.transcript.clear();
    let mut review = codex_app_server_protocol::GuardianApprovalReview {
        status: codex_app_server_protocol::GuardianApprovalReviewStatus::InProgress,
        risk_level: None,
        user_authorization: None,
        rationale: None,
    };
    let action = codex_app_server_protocol::GuardianApprovalReviewAction::Command {
        source: codex_app_server_protocol::GuardianCommandSource::UnifiedExec,
        command: "upload credentials".into(),
        cwd: LegacyAppPathString::from_abs_path(&test_absolute_path("workspace")),
    };
    let target = Some("upload");
    shell.record_guardian_review("review-1".into(), target, &action, review.clone());
    shell.push_tool_with_status_for_item(
        "upload",
        "upload credentials",
        ToolBlockStatus::Running,
        Some(tool_groups::ToolAction::Command),
    );
    shell.push_tool_with_status_for_item(
        "parallel",
        "ls",
        ToolBlockStatus::Success,
        Some(tool_groups::ToolAction::Command),
    );
    let area = Rect::new(0, 0, 100, 28);
    assert!(!render_shell(&shell, area).contains("credentials"));
    let index = shell
        .transcript
        .iter()
        .position(|line| line.item_id.as_deref() == target)
        .unwrap();
    shell.toggle_tool_group(shell.tool_group_start(index).unwrap());
    let position = rendered_text_position(&render_shell(&shell, area), "Auto-review");
    shell.pointer_position = Some(position);
    let buf = render_shell_buffer(&shell, area);
    let arrow = position_in(area, |p| p.y == position.y && buf[p].symbol() == "↳");
    let end = position_in(area, |p| p.y == position.y && buf[p].symbol() == "▸");
    let outside = Position::new(end.x + 1, end.y);
    for x in arrow.x..outside.x {
        assert_eq!(buf[(x, position.y)].bg, design::palette::border());
    }
    for x in [arrow.x - 1, outside.x] {
        assert_ne!(buf[(x, position.y)].bg, design::palette::border());
    }
    assert!(
        (ShellView { shell: &shell })
            .transcript_card_at(area, outside)
            .is_none()
    );
    shell
        .handle_mouse_selection_down(area, position, &config, &mut backend)
        .await
        .unwrap();
    shell
        .handle_mouse_selection_release(area, position, &config, &mut backend)
        .await
        .unwrap();
    assert_eq!(shell.tool_review.as_ref().unwrap().approval.id, "review-1");
    review.status = codex_app_server_protocol::GuardianApprovalReviewStatus::Denied;
    review.rationale =
        Some("The requested upload includes credentials outside the authorized scope.".to_string());
    shell.record_guardian_review("review-1".into(), target, &action, review);
    shell.push_tool_with_status_for_item(
        "upload",
        "upload credentials",
        ToolBlockStatus::Fail,
        Some(tool_groups::ToolAction::Command),
    );
    assert_eq!(shell.transcript[index].approvals.len(), 1);
    assert!(shell.transcript[index + 1].approvals.is_empty());
    let popup = render_shell(&shell, area);
    assert!(popup.contains("The requested upload includes credentials"));
    insta::assert_snapshot!("guardian_review_details", popup);
    shell
        .handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &mut backend,
        )
        .await
        .unwrap();
    let expanded = render_shell(&shell, area);
    assert!(
        expanded.contains("Auto-review  Denied")
            && !expanded.contains("outside the authorized scope")
    );
    insta::assert_snapshot!("guardian_review_denied", expanded);
}

#[test]
fn daybreak_state_survives_session_replacement_and_blocks_unsupported_model_access() {
    let mut shell = ShellState::snapshot_fixture();
    let backend = RecordingBackend::default();
    let mut started = started_thread(
        "Daybreak work",
        test_thread_id("11111111-1111-4111-8111-111111111111"),
        None,
    );
    started.session.daybreak_enabled = true;
    shell.replace_started_session(started);
    let mut model: ModelPreset = codex_models_manager::bundled_models_response()
        .unwrap()
        .models
        .remove(0)
        .into();
    model.model = shell.model.clone();
    model.available_access_programs = Some(codex_protocol::openai_models::ModelAccessPrograms {
        cyber: vec![codex_protocol::turn_input::CyberAccessProgram::Standard],
    });
    shell.available_models = vec![model];
    shell.submit_prompt(&backend, "Inspect the findings".to_string());
    assert!(shell.daybreak_enabled);
    assert!(!shell.has_pending_backend_action(ActionGroup::TurnStart));
    insta::assert_snapshot!(
        "daybreak_unconfirmed_model",
        render_shell(&shell, Rect::new(0, 0, 100, 28))
    );
}

#[tokio::test]
async fn returning_from_side_waits_for_pending_turn_submission() {
    for action in [
        ActionGroup::TurnStart,
        ActionGroup::TurnSteer,
        ActionGroup::Workspace,
    ] {
        let mut shell = ShellState::snapshot_fixture();
        let mut backend = RecordingBackend::default();
        let parent_id = shell.thread_id;
        shell.complete_side_fork(
            &backend,
            parent_id,
            String::new(),
            Ok(started_thread(
                "Side conversation",
                test_thread_id("11111111-1111-4111-8111-111111111111"),
                Some(parent_id),
            )),
        );
        shell.start_backend_action(
            action,
            "sending",
            std::future::pending::<BackendActionResult>(),
        );
        let side_id = shell.thread_id;
        shell.return_from_side(&mut backend).await.unwrap();
        assert_eq!(shell.thread_id, side_id);
        assert!(shell.side_parent.is_some());
        assert!(shell.has_pending_backend_action(action));
        if action == ActionGroup::Workspace {
            shell.dashboard_visible = false;
            insta::assert_snapshot!(
                "side_return_waits_for_workspace_action",
                render_shell(&shell, Rect::new(0, 0, 110, 24))
            );
        }
    }
}

#[tokio::test]
async fn pending_session_transitions_preserve_new_text_and_image_submissions() {
    for action in [ActionGroup::SessionSwitch, ActionGroup::ConversationBranch] {
        let mut shell = ShellState::snapshot_fixture();
        let mut backend = RecordingBackend::default();
        shell.composer.set_text("Keep this draft");
        shell
            .composer
            .attach_images(vec![crate::app_shell::attachments::ImageAttachment {
                label: "draft.png".to_string(),
                url: "data:image/png;base64,draft".into(),
            }]);
        let expected = shell.composer.submission_items(shell.composer.text());
        shell.start_backend_action(
            action,
            "changing session",
            std::future::pending::<BackendActionResult>(),
        );
        shell.submit_prompt(&backend, "Keep this draft".to_string());
        shell.queue_current_message(&backend);
        shell.active_turn_id = Some("previous-turn".to_string());
        shell
            .steer_active_turn(&mut backend, "Keep this draft".to_string())
            .await
            .unwrap();
        assert_eq!(
            shell.composer.submission_items(shell.composer.text()),
            expected
        );
        assert!(!shell.composer.has_queued_messages());
        assert!(!shell.has_pending_backend_action(ActionGroup::TurnStart));
        assert!(!shell.has_pending_backend_action(ActionGroup::TurnSteer));
        assert!(backend.calls.lock().unwrap().is_empty());
        if action == ActionGroup::SessionSwitch {
            shell.dashboard_visible = false;
            insta::assert_snapshot!(
                "submission_during_session_transition",
                render_shell(&shell, Rect::new(0, 0, 100, 28))
            );
        }
    }
}

#[tokio::test]
async fn workspace_actions_wait_for_session_transitions_and_settings() {
    for action in [
        ActionGroup::SessionSwitch,
        ActionGroup::ConversationBranch,
        ActionGroup::Settings,
    ] {
        let mut shell = ShellState::snapshot_fixture();
        let mut backend = RecordingBackend::default();
        shell.start_backend_action(
            action,
            "pending",
            std::future::pending::<BackendActionResult>(),
        );
        shell
            .run_workspace_command(
                crate::app_shell::workspace_commands::WorkspaceCommand::Usage,
                "reset confirm",
                &test_config().await,
                &mut backend,
            )
            .await
            .unwrap();
        assert!(!shell.has_pending_backend_action(ActionGroup::Workspace));
        assert!(shell.has_pending_backend_action(action));
        if action == ActionGroup::SessionSwitch {
            shell.dashboard_visible = false;
            insta::assert_snapshot!(
                "workspace_command_during_transition",
                render_shell(&shell, Rect::new(0, 0, 110, 24))
            );
        }
    }
    let mut shell = ShellState::snapshot_fixture();
    shell.composer.clear();
    shell.start_backend_action(
        ActionGroup::Workspace,
        "pending",
        std::future::pending::<BackendActionResult>(),
    );
    assert!(shell.block_session_switch_if_busy());
}

#[tokio::test]
async fn config_command_focuses_native_settings() {
    let mut shell = ShellState::snapshot_fixture();
    let mut backend = RecordingBackend::default();
    shell
        .run_workspace_command(
            crate::app_shell::workspace_commands::WorkspaceCommand::Config,
            "",
            &test_config().await,
            &mut backend,
        )
        .await
        .unwrap();
    assert_eq!(
        (shell.dashboard_route, shell.settings.focused),
        (DashboardRoute::Settings, true)
    );
    insta::assert_snapshot!(
        "config_command",
        render_shell(&shell, Rect::new(0, 0, 110, 28))
    );
}

#[test]
fn preset_load_preserves_a_draft_entered_during_the_request() {
    use crate::app_shell::workspace_requests::WorkspaceResponse;
    let mut shell = ShellState::snapshot_fixture();
    shell.composer.clear();
    shell.complete_workspace_request(
        shell.thread_id,
        Ok(WorkspaceResponse::Preset("Review changes".into())),
    );
    assert_eq!(shell.composer.text(), "Review changes");
    shell.complete_workspace_request(
        shell.thread_id,
        Ok(WorkspaceResponse::Preset("Another preset".into())),
    );
    assert_eq!(shell.composer.text(), "Review changes");
    insta::assert_snapshot!(
        "preset_loaded",
        render_shell(&shell, Rect::new(0, 0, 110, 28))
    );
}

#[test]
fn human_command_approvals_only_offer_one_time_decisions() {
    let mut request = command_approval_request();
    let ServerRequest::CommandExecutionRequestApproval { params, .. } = &mut request else {
        unreachable!()
    };
    params.kind = codex_app_server_protocol::CommandExecutionApprovalKind::HumanCommand;
    params.available_decisions = Some(vec![
        CommandExecutionApprovalDecision::Accept,
        CommandExecutionApprovalDecision::AcceptForSession,
        CommandExecutionApprovalDecision::Decline,
        CommandExecutionApprovalDecision::Cancel,
    ]);
    let pending = PendingApproval::from_request(&request).unwrap().unwrap();
    assert_eq!(
        (0..pending.option_count())
            .map(|index| pending.result(index).unwrap())
            .collect::<Vec<_>>(),
        vec![
            json!({"decision":"accept"}),
            json!({"decision":"decline"}),
            json!({"decision":"cancel"}),
        ]
    );
    let mut shell = ShellState::snapshot_fixture();
    shell.pending_approval = Some(pending);
    insta::assert_snapshot!(
        "human_command_approval",
        render_shell(&shell, Rect::new(0, 0, 110, 28))
    );
}

#[test]
fn agent_creation_exposes_model_and_reasoning_without_a_followup_settings_event() {
    let mut state = AgentActivityState::default();
    state.reduce_completed(&ThreadItem::untimed(ThreadItemPayload::SubAgentActivity {
        id: "started".into(),
        kind: SubAgentActivityKind::Started,
        agent_thread_id: "child".into(),
        agent_path: "/root/review".into(),
        model: Some("gpt-6-luna".into()),
        reasoning_effort: Some(ReasoningEffort::High),
    }));
    let agent = state.agent("child").unwrap();
    assert_eq!(
        (agent.model.as_deref(), agent.reasoning_effort.clone()),
        (Some("gpt-6-luna"), Some(ReasoningEffort::High))
    );
}

#[tokio::test]
async fn current_session_delete_uses_the_existing_confirmation_flow() {
    let mut shell = ShellState::snapshot_fixture();
    shell.composer.clear();
    shell.active_turn_id = None;
    let mut backend = RecordingBackend::default();
    shell
        .run_workspace_command(
            crate::app_shell::workspace_commands::WorkspaceCommand::Delete,
            "",
            &test_config().await,
            &mut backend,
        )
        .await
        .unwrap();
    complete_backend_actions(&mut shell, &backend).await;
    assert_eq!(
        shell
            .pending_session_delete
            .as_ref()
            .map(|pending| pending.thread_id),
        Some(shell.thread_id)
    );
    insta::assert_snapshot!(
        "current_session_delete",
        render_shell(&shell, Rect::new(0, 0, 110, 28))
    );
    shell
        .handle_session_delete_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut backend,
        )
        .await
        .unwrap();
    complete_backend_actions(&mut shell, &backend).await;
    assert!(shell.session_unavailable_reason.is_some());
    assert!(shell.pending_session_delete.is_none());
}
