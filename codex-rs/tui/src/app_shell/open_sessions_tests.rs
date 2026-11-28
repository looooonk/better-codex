use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn session_switch_preserves_an_empty_unsaved_queued_edit() {
    let config = test_config().await;
    let target_id = test_thread_id("01900000-0000-7000-8000-000000000408");
    let mut shell = ShellState::snapshot_fixture();
    let source_id = shell.thread_id;
    let mut backend = RecordingBackend::with_threads(vec![thread_fixture(
        target_id,
        Some("switch target"),
        "switch preview",
    )]);
    backend.extend_queued_submissions(
        source_id,
        [queued_submission("queue-1", "client-1", "keep me")],
    );
    shell.request_queue_hydration(&backend);
    complete_backend_actions(&mut shell, &backend).await;
    backend.clear_calls();
    shell.composer.clear();
    assert!(shell.composer.edit_previous_queued_message());
    shell.composer.clear();
    shell.session_list.focused = true;
    refresh_session_list(&mut shell, &backend).await;

    shell
        .handle_session_list_key(key_char('r'), &config, &mut backend)
        .await
        .expect("session switch should succeed");
    complete_backend_actions(&mut shell, &backend).await;
    assert_eq!(shell.thread_id, target_id);
    assert!(shell.focus_open_session(&backend, source_id));
    assert_eq!(shell.composer.text(), "");
    assert_eq!(shell.composer.queued_edit_position(), Some((1, 1)));
    assert_eq!(queued_message_texts(&shell), vec!["keep me"]);
}

fn delta(id: ThreadId, item: &str, text: &str) -> AppServerEvent {
    AppServerEvent::ServerNotification(Box::new(ServerNotification::AgentMessageDelta(
        codex_app_server_protocol::AgentMessageDeltaNotification {
            thread_id: id.to_string(),
            turn_id: "turn-1".into(),
            item_id: item.into(),
            delta: text.into(),
        },
    )))
}

#[tokio::test]
async fn switching_live_sessions_preserves_frames_and_routes_background_work() {
    let config = test_config().await;
    let mut backend = RecordingBackend::default();
    let mut shell = ShellState::snapshot_fixture();
    shell.animations = false;
    shell.dashboard_visible = true;
    shell.dashboard_route = DashboardRoute::Sessions;
    shell.thread_name = Some("First session".into());
    shell.clear_streaming_assistant();
    shell.composer.set_text("unfinished draft");
    shell.composer.set_cursor(3);
    shell
        .composer
        .attach_images(vec![super::super::attachments::ImageAttachment {
            label: "draft.png".into(),
            url: "data:image/png;base64,cGl4ZWxz".into(),
        }]);
    let draft_items = shell.composer.submission_items(shell.composer.text());
    let first = shell.thread_id;
    shell.record_active_turn_started("turn-1".into());
    shell
        .start_new_session(&config, &mut backend)
        .await
        .unwrap();
    complete_backend_actions(&mut shell, &backend).await;
    finish_session_hydration(&mut shell, &backend).await;
    let second = shell.thread_id;
    assert_ne!(first, second);
    assert!(shell.composer.is_empty());
    shell.input_hint = None;
    shell.composer.set_text("another draft");
    shell.record_active_turn_started("turn-2".into());
    backend.clear_calls();

    assert!(
        !shell
            .handle_app_server_event(&mut backend, delta(first, "answer", "background output"))
            .await
            .unwrap()
    );
    assert!(shell.streaming_assistant.is_empty());
    assert!(
        shell
            .handle_app_server_event(
                &mut backend,
                turn_completed_event(first, "turn-1", TurnStatus::Completed)
            )
            .await
            .unwrap()
    );
    let frame = render_shell_buffer(&shell, Rect::new(0, 0, 112, 24));
    assert!(
        frame
            .content
            .iter()
            .any(|cell| cell.symbol() == "●" && cell.fg == Color::Red)
    );
    assert!(frame.content.iter().any(|cell| cell.symbol() == "⠋"));
    insta::assert_snapshot!(
        "running_and_unread_sessions",
        render_shell(&shell, frame.area)
    );

    shell.resume_session(&config, &backend, first).await;
    assert!(shell.session_marker(first).is_none());
    assert_eq!(shell.composer.text(), "unfinished draft");
    assert_eq!(shell.composer.cursor(), 3);
    assert_eq!(
        shell.composer.submission_items(shell.composer.text()),
        draft_items
    );
    let first_frame = render_shell_buffer(&shell, frame.area);
    let text = render_shell(&shell, frame.area);
    assert!(text.contains("background output"), "{text}");
    shell.resume_session(&config, &backend, second).await;
    let second_frame = render_shell_buffer(&shell, frame.area);
    for _ in 0..20 {
        shell.resume_session(&config, &backend, first).await;
        assert_eq!(render_shell_buffer(&shell, frame.area), first_frame);
        shell.resume_session(&config, &backend, second).await;
        assert_eq!(render_shell_buffer(&shell, frame.area), second_frame);
    }
    assert_eq!(shell.composer.text(), "another draft");
    assert_eq!(shell.background_sessions.len(), 1);
    assert_eq!(backend.calls(), Vec::new());
}

#[tokio::test]
async fn background_questions_keep_their_owner_and_deadline() {
    let mut backend = RecordingBackend::default();
    let mut shell = ShellState::snapshot_fixture();
    let first = shell.thread_id;
    let second = ThreadId::default();
    shell
        .complete_session_switch(started_thread("second", second, None), &backend)
        .await;
    shell
        .handle_app_server_event(
            &mut backend,
            AppServerEvent::ServerRequest(Box::new(tool_user_input_request_with_auto_resolution(
                60_000,
            ))),
        )
        .await
        .unwrap();
    assert!(shell.pending_user_input.is_none());
    assert!(shell.next_input_deadline().is_some());
    assert!(shell.focus_open_session(&backend, first));
    assert!(shell.pending_user_input.is_some());
    assert!(shell.focus_open_session(&backend, second));
    assert!(shell.next_input_deadline().is_some());
}

#[tokio::test]
async fn late_start_reply_preserves_a_background_completion_and_draft() {
    let config = test_config().await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let mut backend = RecordingBackend {
        turn_start_gate: Some(Arc::clone(&gate)),
        ..RecordingBackend::default()
    };
    let mut shell = ShellState::snapshot_fixture();
    shell.composer.set_text("first request");
    let first = shell.thread_id;
    press_plain_key(&mut shell, &config, &mut backend, KeyCode::Enter).await;
    shell.composer.set_text("follow-up draft");
    let second = ThreadId::default();
    shell
        .complete_session_switch(started_thread("second", second, None), &backend)
        .await;
    assert!(shell.background_sessions[&first].session_working());

    shell
        .handle_app_server_event(
            &mut backend,
            turn_completed_event(first, "turn-submit", TurnStatus::Completed),
        )
        .await
        .unwrap();
    gate.add_permits(1);
    let parked = shell.background_sessions.get_mut(&first).unwrap();
    complete_backend_actions(parked, &backend).await;
    assert!(!parked.session_working());
    assert!(parked.unread_completion);
    assert!(shell.focus_open_session(&backend, first));
    assert_eq!(shell.composer.text(), "follow-up draft");
    assert_eq!(shell.active_turn_id, None);
    assert!(!shell.unread_completion);
}

#[tokio::test]
async fn closing_an_idle_session_releases_only_its_subscription_and_protects_drafts() {
    let backend = RecordingBackend::default();
    let mut shell = ShellState::snapshot_fixture();
    let first = shell.thread_id;
    let second = ThreadId::default();
    shell
        .complete_session_switch(started_thread("second", second, None), &backend)
        .await;
    shell.session_list.move_selection_up();
    while shell.session_list.selected_thread_id() != Some(first) {
        assert!(shell.session_list.move_selection_down());
    }
    backend.clear_calls();
    shell.close_selected_background_session(&backend).await;
    assert!(shell.background_sessions.contains_key(&first));
    assert!(backend.calls().is_empty());
    assert!(shell.focus_open_session(&backend, first));
    shell.composer.clear();
    assert!(shell.focus_open_session(&backend, second));
    shell.close_selected_background_session(&backend).await;
    assert!(shell.background_sessions.is_empty());
    assert_eq!(
        backend.calls(),
        vec![RecordedBackendCall::Unsubscribe(first)]
    );
}

#[tokio::test]
async fn revisiting_three_scrolled_sessions_rebuilds_identical_cold_layouts() {
    let backend = RecordingBackend::default();
    let mut shell = ShellState::snapshot_fixture();
    let ids = [shell.thread_id, ThreadId::default(), ThreadId::default()];
    let area = Rect::new(0, 0, 96, 24);
    shell.dashboard_visible = false;
    for (index, id) in ids.into_iter().enumerate() {
        if id != shell.thread_id {
            shell
                .complete_session_switch(started_thread("another session", id, None), &backend)
                .await;
        }
        for n in 0..40 {
            shell.push_assistant(format!("Session {index}, response {n}"));
        }
        render_shell_buffer(&shell, area);
        shell.scroll_transcript_up(10 + index);
    }
    let references = ids.map(|id| {
        assert!(shell.focus_open_session(&backend, id));
        render_shell_buffer(&shell, area)
    });
    for _ in 0..3 {
        for (index, id) in ids.into_iter().enumerate() {
            assert!(shell.focus_open_session(&backend, id));
            assert_eq!(render_shell_buffer(&shell, area), references[index]);
        }
    }
}
