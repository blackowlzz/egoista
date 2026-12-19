//! Behavioural tests ported from `store*.test.ts`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use egoista_contracts::{
    DiffDecision, DomainEvent, DomainEventStatus, ItemStatus, ProviderId, ThreadLifecycle, ThreadLifecycleReason,
};
use serde_json::json;

use crate::history::page::{HistoryPageRequest, read_history_page};
use crate::history::replay::compact_history_replay;
use crate::history::tail::read_indexed_newest_history_page;
use crate::test_support::*;
use crate::*;

fn store() -> Store {
    Store::open_in_memory().unwrap()
}

fn thread(store: &mut Store, id: &str, project: &str) -> StoredThread {
    store.add_project(project, None).unwrap();
    store.add_thread(NewThread::new(id, project, ProviderId::Codex, "Chat")).unwrap()
}

fn seqs(entries: &[crate::history::HistoryEntry]) -> Vec<i64> {
    entries.iter().map(|entry| entry.seq).collect()
}

#[test]
fn opens_with_the_ts_schema_and_reopens_a_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tastecode.db");
    {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "t1", "/p");
        store.append("t1", &turn_started("turn", 1.0)).unwrap();
        store.close().unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    let tables: Vec<String> = store
        .connection()
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'session_search_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in [
        "app_settings",
        "checkpoints",
        "events",
        "history_keys",
        "inbox_events",
        "provider_accounts",
        "queued_turns",
        "recovery_lifecycles",
        "session_search",
        "subagent_runs",
        "thread_deletions",
        "threads",
        "usage_events",
    ] {
        assert!(tables.iter().any(|name| name == table), "{table} missing");
    }
    assert_eq!(store.history("t1", 0).unwrap().len(), 1);
    assert_eq!(store.thread("t1").unwrap().unwrap().title, "Chat");
    // The watermark was written on close: the index stays complete.
    assert!(store.history_indexed("t1"));
}

#[test]
fn adds_columns_an_older_build_did_not_have() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("old.db");
    {
        let db = rusqlite::Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, project_path TEXT NOT NULL, provider TEXT NOT NULL,
               title TEXT NOT NULL, created_at INTEGER NOT NULL, closed_at INTEGER);
             CREATE TABLE projects (path TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL);
             INSERT INTO projects VALUES ('/p', 'p', 5);
             INSERT INTO threads VALUES ('old', '/p', 'codex', 'Old chat', 7, NULL);",
        )
        .unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    let thread = store.thread("old").unwrap().unwrap();
    assert_eq!(thread.last_active_at, 7);
    assert_eq!(thread.lifecycle, ThreadLifecycle::Active { keep_active: false, woke_at: None });
    assert!(!thread.pinned);
    assert_eq!(store.projects().unwrap()[0].name, "p");
}

#[test]
fn replays_a_thread_in_order_and_after_a_sequence() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    let first = store.append("t", &turn_started("turn", 1.0)).unwrap();
    store.append("t", &item_delta("turn", "m", "Hel")).unwrap();
    store.append("t", &item_delta("turn", "m", "lo")).unwrap();
    let last = store.append("t", &turn_completed("turn", DomainEventStatus::Completed)).unwrap();
    assert_eq!(seqs(&store.history("t", 0).unwrap()).len(), 4);
    assert_eq!(seqs(&store.history("t", first).unwrap()).len(), 3);
    assert_eq!(store.last_seq("t").unwrap(), last);
    assert_eq!(store.last_seq("missing").unwrap(), 0);
}

#[test]
fn returns_the_exact_stored_json_with_js_numbers() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    let appended = store.append_with_serialized_event("t", &turn_started("turn", 1_700_000_000_000.0)).unwrap();
    assert!(appended.serialized_event.contains("\"createdAt\":1700000000000"));
    let stored: String = store
        .connection()
        .query_row("SELECT payload FROM events WHERE seq = ?", [appended.seq], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, *appended.serialized_event);
}

#[test]
fn persists_a_cross_thread_window_with_ordered_sequences_and_never_mixes_threads() {
    let mut store = store();
    thread(&mut store, "a", "/p");
    thread(&mut store, "b", "/p");
    let appended = store
        .append_batch_with_serialized_events(&[
            ("a".into(), item_delta("t", "m", "one")),
            ("b".into(), item_delta("t", "m", "two")),
            ("a".into(), item_delta("t", "m", "three")),
        ])
        .unwrap();
    assert!(appended.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(store.history("a", 0).unwrap().len(), 2);
    assert_eq!(store.history("b", 0).unwrap().len(), 1);
}

#[test]
fn survives_text_that_would_break_naive_escaping() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    let text = "quote \" backslash \\ newline \n nul \u{0} emoji 🎉 '; DROP TABLE events; --";
    store.append("t", &item_completed(&message_item("m", "turn", ItemStatus::Completed, text))).unwrap();
    let history = store.history("t", 0).unwrap();
    let DomainEvent::ItemCompleted { item } = &*history[0].event else { panic!() };
    assert_eq!(item.text.as_deref(), Some(text));
}

#[test]
fn skips_stored_events_a_newer_build_wrote() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &turn_started("turn", 1.0)).unwrap();
    store
        .connection()
        .execute_batch(
            "INSERT INTO events (thread_id, at, payload) VALUES ('t', 1, '{\"type\":\"future.event\"}');
             INSERT INTO events (thread_id, at, payload) VALUES ('t', 1, 'not json');",
        )
        .unwrap();
    store.append("t", &turn_completed("turn", DomainEventStatus::Completed)).unwrap();
    assert_eq!(store.history("t", 0).unwrap().len(), 2);
}

#[test]
fn keeps_lists_usable_when_a_thread_row_has_an_unknown_provider() {
    let mut store = store();
    thread(&mut store, "known", "/p");
    store
        .connection()
        .execute(
            "INSERT INTO threads (id, project_path, provider, title, created_at, last_active_at) VALUES ('x', '/p', 'future', 'X', 1, 1)",
            [],
        )
        .unwrap();
    assert_eq!(store.threads(None).unwrap().len(), 1);
    assert_eq!(store.sidebar_threads().unwrap().len(), 1);
    assert!(store.thread("x").unwrap().is_none());
}

#[test]
fn keeps_side_chats_addressable_without_listing_or_indexing_them_and_purges_them_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "main", "/p");
        let mut side = NewThread::new("side", "/p", ProviderId::Codex, "Side");
        side.ephemeral = true;
        side.parent_thread_id = Some("main".into());
        store.add_thread(side).unwrap();
        let mut sub = NewThread::new("sub", "/p", ProviderId::Codex, "Sub");
        sub.ephemeral = true;
        sub.owner_thread_id = Some("main".into());
        store.add_thread(sub).unwrap();
        store.append("side", &item_completed(&message_item("m", "t", ItemStatus::Completed, "secret words"))).unwrap();
        assert!(store.thread("side").unwrap().is_some());
        assert_eq!(store.threads(None).unwrap().len(), 1);
        let page = store.search_sessions(&SessionSearchOptions { query: "secret".into(), ..Default::default() }).unwrap();
        assert!(page.results.is_empty());
        store.close().unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    assert!(store.thread("side").unwrap().is_none());
    assert!(store.history("side", 0).unwrap().is_empty());
    assert!(store.thread("sub").unwrap().is_some());
}

#[test]
fn keeps_settings_across_a_restart_and_degrades_damaged_ones() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    {
        let store = Store::open(&file).unwrap();
        store.write_app_setting(schema::settings::FEEDBACK_LEDGER, "ledger").unwrap();
        store.set_hidden_models(&["a".into()]).unwrap();
        assert_eq!(store.provider_roster().unwrap(), None);
        store.set_provider_roster(&[]).unwrap();
        assert!(store.composer_defaults().unwrap().is_none());
        assert!(store.agent_note_settings().unwrap().reply_first);
        store.update_agent_note_settings(Some(false)).unwrap();
        store.update_provider_executable_path("codex", "/bin/codex").unwrap();
        store.update_provider_runtime_settings(ProviderId::Codex, Some("app-server")).ok();
        store.close().unwrap();
    }
    let store = Store::open(&file).unwrap();
    assert_eq!(store.app_setting(schema::settings::FEEDBACK_LEDGER).unwrap().as_deref(), Some("ledger"));
    assert_eq!(store.hidden_models().unwrap(), vec!["a".to_string()]);
    assert_eq!(store.provider_roster().unwrap(), Some(Vec::new()));
    assert!(!store.agent_note_settings().unwrap().reply_first);
    assert_eq!(store.provider_executable_paths().unwrap().get("codex").map(String::as_str), Some("/bin/codex"));
    store.update_provider_executable_path("codex", "").unwrap();
    assert!(store.provider_executable_paths().unwrap().is_empty());
    store.write_app_setting(schema::settings::HIDDEN_MODELS, "{damaged").unwrap();
    assert!(store.hidden_models().unwrap().is_empty());
}

#[test]
fn starts_with_the_classic_sidebar_and_three_day_settling() {
    let mut store = store();
    let settings = store.sidebar_settings().unwrap();
    assert_eq!(settings.mode, egoista_contracts::SidebarSettingsMode::Classic);
    assert_eq!(settings.auto_settle_days.map(|days| days.get()), Some(3));
    let updated = store.update_sidebar_settings(Some(egoista_contracts::SidebarSettingsMode::Inbox), Some(None)).unwrap();
    assert_eq!(updated.auto_settle_days, None);
    assert_eq!(store.next_lifecycle_refresh_at().unwrap(), None);
}

#[test]
fn keeps_earlier_sidebar_snapshots_immutable_and_updates_one_row() {
    let mut store = store();
    thread(&mut store, "a", "/p");
    thread(&mut store, "b", "/p");
    let before = store.sidebar_threads().unwrap();
    store
        .batch_sidebar_thread_updates(|store| {
            store.rename_thread("a", "Renamed")?;
            let mid = store.sidebar_threads()?;
            assert!(mid.iter().any(|thread| thread.title == "Renamed"));
            store.set_thread_pinned("b", true)
        })
        .unwrap();
    assert!(before.iter().all(|thread| thread.title == "Chat" && !thread.pinned));
    let after = store.sidebar_threads().unwrap();
    assert!(after.iter().any(|thread| thread.id == "a" && thread.title == "Renamed"));
    assert!(after.iter().any(|thread| thread.id == "b" && thread.pinned));
    store.set_thread_settings("a", Some("gpt-5"), None, None).unwrap();
    let with_model = store.sidebar_threads().unwrap();
    assert_eq!(with_model.iter().find(|thread| thread.id == "a").unwrap().model.as_deref(), Some("gpt-5"));
    assert_eq!(store.thread_settings("a").unwrap().model.as_deref(), Some("gpt-5"));
}

#[test]
fn names_projects_after_their_folder_and_keeps_a_given_name() {
    let mut store = store();
    assert_eq!(store.add_project("/work/app", None).unwrap().name, "app");
    store.rename_project("/work/app", "Mine").unwrap();
    assert_eq!(store.add_project("/work/app", Some("Other")).unwrap().name, "Mine");
    thread(&mut store, "t", "/work/app");
    store.remove_project("/work/app").unwrap();
    assert!(store.projects().unwrap().is_empty());
    assert_eq!(store.threads(Some("/work/app")).unwrap().len(), 1);
}

#[test]
fn touches_snoozes_wakes_and_settles_threads() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.snooze_thread("t", 500, 100).unwrap();
    assert_eq!(store.due_snoozed_thread_ids(499).unwrap(), Vec::<String>::new());
    assert_eq!(store.due_snoozed_thread_ids(500).unwrap(), vec!["t".to_string()]);
    assert_eq!(store.next_lifecycle_refresh_at().unwrap(), Some(500));
    let woke = store.wake_snoozed_thread("t", 500, 600).unwrap().unwrap();
    assert_eq!(woke, ThreadLifecycle::Active { keep_active: false, woke_at: Some(600) });
    store.mark_thread_read("t").unwrap();
    assert_eq!(store.thread("t").unwrap().unwrap().lifecycle, ThreadLifecycle::Active { keep_active: false, woke_at: None });
    store.touch_thread("t", true, 700).unwrap();
    let touched = store.thread("t").unwrap().unwrap();
    assert!(touched.unread);
    assert_eq!(touched.last_active_at, 700);
    assert_eq!(store.inactive_thread_candidates(700).unwrap(), vec![("t".to_string(), true)]);
    assert!(store.settle_inactive_thread("t", 699, 800).unwrap().is_none());
    let settled = store.settle_inactive_thread("t", 700, 800).unwrap().unwrap();
    assert_eq!(settled, ThreadLifecycle::Settled { reason: ThreadLifecycleReason::Inactivity, settled_at: 800 });
    // A closed thread is frozen history.
    store.close_thread("t").unwrap();
    assert_eq!(store.touch_thread("t", false, 900).unwrap(), settled);
    assert!(matches!(store.settle_thread("missing", ThreadLifecycleReason::Manual, 1), Err(StoreError::ThreadNotFound)));
}

#[test]
fn rolls_back_a_failed_lifecycle_batch_and_clears_cached_projections() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.sidebar_threads().unwrap();
    let result = store.batch_lifecycle_updates(|store| {
        store.set_thread_pinned("t", true)?;
        store.settle_thread("missing", ThreadLifecycleReason::Manual, 1)
    });
    assert!(result.is_err());
    assert!(!store.thread("t").unwrap().unwrap().pinned);
    assert!(!store.sidebar_threads().unwrap()[0].pinned);
}

#[test]
fn queued_turns_survive_restarts_and_follow_claims() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    let turn = |id: &str, channel| NewQueuedTurn {
        id: id.into(),
        thread_id: "t".into(),
        client_submission_id: Some(format!("client-{id}")),
        text: format!("prompt {id}"),
        attachments: vec![],
        options: TurnOptions { model: Some("m".into()), ..Default::default() },
        created_at: 1,
        channel,
    };
    {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "t", "/p");
        store.enqueue_queued_turn(&turn("q1", Some(QueueChannel::Side))).unwrap();
        store.enqueue_queued_turn(&turn("q2", None)).unwrap();
        assert!(store.move_queued_turn("t", "q2", QueueDirection::Up).unwrap());
        assert!(store.queued_thread_ids().unwrap().contains("t"));
        let claimed = store.claim_queued_turn("t", "q2", QueuedTurnIntent::Steer).unwrap().unwrap();
        assert_eq!(claimed.intent, QueuedTurnIntent::Steer);
        assert!(store.has_queued_submission("t", "client-q1").unwrap());
        store.close().unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    // A claim a crash interrupted is queued again, in its order.
    let queued = store.queued_turns("t").unwrap();
    assert_eq!(queued.iter().map(|turn| turn.id.as_str()).collect::<Vec<_>>(), vec!["q2", "q1"]);
    assert_eq!(queued[1].channel, Some(QueueChannel::Side));
    assert_eq!(queued[0].channel, None);
    store.claim_queued_turn("t", "q2", QueuedTurnIntent::Normal).unwrap();
    assert!(store.restore_queued_turn("t", "q2").unwrap());
    store.claim_queued_turn("t", "q2", QueuedTurnIntent::Normal).unwrap();
    store.append_and_complete_queued_turn("t", "q2", &item_completed(&user_message("u", "turn", "prompt q2"))).unwrap();
    assert!(matches!(
        store.append_and_complete_queued_turn("t", "q2", &turn_started("x", 1.0)),
        Err(StoreError::QueuedTurnNotClaimed)
    ));
    assert_eq!(store.queued_turns("t").unwrap().len(), 1);
    store.close_thread("t").unwrap();
    assert!(store.queued_turns("t").unwrap().is_empty());
    assert!(!store.queued_thread_ids().unwrap().contains("t"));
}

#[test]
fn settles_every_lifecycle_a_dead_process_left_open() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &turn_started("turn", 1.0)).unwrap();
    store.append("t", &item_started(&message_item("m", "turn", ItemStatus::Started, ""))).unwrap();
    store.append("t", &item_delta("turn", "m", "partial")).unwrap();
    store.append("t", &approval_requested("a1")).unwrap();
    store.append("t", &user_input_requested("q1", "turn")).unwrap();
    store.append("t", &approval_requested("a2")).unwrap();
    store.append("t", &DomainEvent::ApprovalResolved { id: "a2".into() }).unwrap();
    let last_at: i64 = store.connection().query_row("SELECT MAX(at) FROM events", [], |row| row.get(0)).unwrap();
    let recovered = store.recover_interrupted_threads().unwrap();
    assert_eq!(recovered, vec!["t".to_string()]);
    let events: Vec<DomainEvent> =
        store.history("t", 7).unwrap().into_iter().map(|entry| (*entry.event).clone()).collect();
    assert!(events.iter().any(|event| matches!(event,
        DomainEvent::ItemCompleted { item } if item.id == "m" && item.status == ItemStatus::Failed && item.text.is_none())));
    assert!(events.iter().any(|event| matches!(event, DomainEvent::ApprovalResolved { id } if id == "a1")));
    assert!(!events.iter().any(|event| matches!(event, DomainEvent::ApprovalResolved { id } if id == "a2")));
    assert!(events.iter().any(|event| matches!(event, DomainEvent::UserInputResolved { id } if id == "q1")));
    // The turn ended when the old process last wrote, not at the restart.
    assert!(events.iter().any(|event| matches!(event,
        DomainEvent::TurnCompleted { status: DomainEventStatus::Interrupted, completed_at: Some(at), .. } if *at as i64 == last_at)));
    assert!(matches!(events.last().unwrap(), DomainEvent::ThreadError { message, .. } if *message == restart_interruption_message()));
    assert!(store.thread("t").unwrap().unwrap().unread);
    let inbox = store.inbox_projections().unwrap();
    assert!(inbox["t"].stopped);
    // Nothing is left open the second time.
    assert!(store.recover_interrupted_threads().unwrap().is_empty());
}

#[test]
fn settles_a_request_asked_again_under_an_answered_id() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &approval_requested("a")).unwrap();
    store.append("t", &DomainEvent::ApprovalResolved { id: "a".into() }).unwrap();
    store.append("t", &approval_requested("a")).unwrap();
    let events = store.interrupted_lifecycle_events("t", InterruptOptions::default()).unwrap();
    assert_eq!(events, vec![DomainEvent::ApprovalResolved { id: "a".into() }]);
}

#[test]
fn builds_exact_inbox_projections_and_keeps_only_current_state() {
    let mut store = store();
    thread(&mut store, "a", "/p");
    thread(&mut store, "b", "/p");
    thread(&mut store, "c", "/p");
    for _ in 0..20 {
        store.append("a", &approval_requested("x")).unwrap();
        store.append("a", &DomainEvent::ApprovalResolved { id: "x".into() }).unwrap();
    }
    store.append("a", &approval_requested("open")).unwrap();
    store.append("b", &turn_completed("t", DomainEventStatus::Failed)).unwrap();
    store.append("c", &thread_error("boom")).unwrap();
    store.append("c", &turn_completed("t", DomainEventStatus::Completed)).unwrap();
    let projections = store.inbox_projections().unwrap();
    assert_eq!(projections["a"].approvals.as_ref().unwrap().len(), 1);
    assert_eq!(projections["b"].last, inbox_projection::InboxLast::Failed);
    assert!(!projections.contains_key("c"));
    let rows: i64 = store.connection().query_row("SELECT count(*) FROM inbox_events", [], |row| row.get(0)).unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn restores_reversibly_with_every_index() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &turn_started("t1", 1.0)).unwrap();
    let keep = store.append("t", &turn_completed("t1", DomainEventStatus::Completed)).unwrap();
    store.add_checkpoint("t", keep, "abc", "before").unwrap();
    store.append("t", &item_completed(&user_message("u2", "t2", "second prompt"))).unwrap();
    store.append("t", &diff_updated("t2", "patch")).unwrap();
    store.append("t", &usage(10.0, None, false)).unwrap();
    store.append("t", &approval_requested("a")).unwrap();
    let later = store.append("t", &turn_completed("t2", DomainEventStatus::Completed)).unwrap();
    store.add_checkpoint("t", later, "def", "after").unwrap();

    let token = store.save_restore_undo("t", keep, "snap", Some(&["a.txt".into()])).unwrap();
    assert_eq!(store.last_seq("t").unwrap(), keep);
    assert!(store.history_rewritten_after("t", keep + 1).unwrap());
    assert!(!store.history_rewritten_after("t", keep).unwrap());
    assert!(store.thread_needs_restore_context("t").unwrap());
    assert!(!store.has_user_submission("t", "u2").unwrap());
    assert!(store.turn_diff("t", "t2").unwrap().is_none());
    assert!(store.inbox_projections().unwrap().is_empty());
    assert_eq!(store.checkpoints("t").unwrap().len(), 1);
    assert_eq!(store.restore_undo("t", &token).unwrap().unwrap().files, Some(vec!["a.txt".to_string()]));
    let refs = store.checkpoint_references().unwrap();
    assert_eq!(refs[0].commits, vec!["abc".to_string(), "snap".to_string(), "def".to_string()]);

    store.apply_restore_undo("t", &token).unwrap();
    assert_eq!(store.last_seq("t").unwrap(), later);
    assert!(store.has_user_submission("t", "u2").unwrap());
    assert_eq!(store.turn_diff("t", "t2").unwrap().as_deref(), Some("patch"));
    assert_eq!(store.checkpoints("t").unwrap().len(), 2);
    assert!(store.usage_events().unwrap().len() == 1);
    assert!(matches!(store.apply_restore_undo("t", &token), Err(StoreError::RestoreUndoGone)));
}

#[test]
fn indexes_messages_and_commands_but_not_reasoning_or_tools_and_paginates() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &item_completed(&message_item("m", "turn", ItemStatus::Completed, "the alpha message"))).unwrap();
    store.append("t", &item_completed(&command_item("c", "turn", "grep alpha", "alpha output"))).unwrap();
    let reasoning: egoista_contracts::Item = serde_json::from_value(json!({
        "id": "r", "turnId": "turn", "type": "reasoning", "status": "completed", "text": "alpha thinking", "createdAt": 1
    }))
    .unwrap();
    store.append("t", &item_completed(&reasoning)).unwrap();
    let page = store.search_sessions(&SessionSearchOptions { query: "alpha".into(), ..Default::default() }).unwrap();
    assert_eq!(page.results.len(), 2);
    assert!(page.next_cursor.is_none());
    let ids: Vec<_> = page.results.iter().map(|result| result.result_id.clone()).collect();
    assert_ne!(ids[0], ids[1]);

    for index in 0..30 {
        store
            .append("t", &item_completed(&message_item(&format!("n{index}"), "turn", ItemStatus::Completed, "needle here")))
            .unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    let mut cursor = None;
    loop {
        let page = store
            .search_sessions(&SessionSearchOptions { query: "needle".into(), cursor: cursor.clone(), limit: Some(7), ..Default::default() })
            .unwrap();
        for result in &page.results {
            assert!(seen.insert(result.result_id.clone()), "repeated result");
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 30);
    // A cursor binds to its query.
    let first = store.search_sessions(&SessionSearchOptions { query: "needle".into(), limit: Some(1), ..Default::default() }).unwrap();
    let mismatch = store.search_sessions(&SessionSearchOptions {
        query: "alpha".into(),
        cursor: first.next_cursor,
        ..Default::default()
    });
    assert!(matches!(mismatch, Err(StoreError::SearchCursorMismatch)));
    assert!(store.search_sessions(&SessionSearchOptions { query: "!!!".into(), ..Default::default() }).unwrap().results.is_empty());
}

#[test]
fn keeps_result_identity_across_restarts_and_index_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    let search = |store: &mut Store| {
        store.search_sessions(&SessionSearchOptions { query: "stable".into(), ..Default::default() }).unwrap().results[0]
            .result_id
            .clone()
    };
    let before = {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "t", "/p");
        store.append("t", &item_completed(&message_item("m", "turn", ItemStatus::Completed, "stable words"))).unwrap();
        let id = search(&mut store);
        // Forget every derived index: the next open rebuilds them from the log.
        store.connection().execute_batch("DELETE FROM schema_migrations").unwrap();
        store.close().unwrap();
        id
    };
    let mut store = Store::open(&file).unwrap();
    assert_eq!(search(&mut store), before);
}

#[test]
fn rebuilds_every_missing_derived_index_from_an_existing_log() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "t", "/p");
        store.append("t", &item_completed(&user_message("u", "turn", "hello"))).unwrap();
        store.append("t", &diff_updated("turn", "patch")).unwrap();
        store.append("t", &usage(3.0, None, false)).unwrap();
        store.append("t", &approval_requested("a")).unwrap();
        store
            .connection()
            .execute_batch(
                "DELETE FROM user_submission_items; DELETE FROM turn_diff_events; DELETE FROM usage_events;
                 DELETE FROM inbox_events; DELETE FROM recovery_lifecycles; DELETE FROM schema_migrations;",
            )
            .unwrap();
        store.close().unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    assert!(store.has_user_submission("t", "u").unwrap());
    assert_eq!(store.turn_diff("t", "turn").unwrap().as_deref(), Some("patch"));
    assert_eq!(store.usage_events().unwrap().len(), 1);
    assert!(store.inbox_projections().unwrap().contains_key("t"));
    assert_eq!(store.interrupted_lifecycle_events("t", InterruptOptions::default()).unwrap().len(), 1);
}

#[test]
fn turns_cumulative_updates_into_session_and_daily_increments() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &usage(100.0, None, true)).unwrap();
    store.append("t", &usage(150.0, None, true)).unwrap();
    store.append("t", &usage(20.0, None, false)).unwrap();
    let summary = store.usage_summary("t", 0, &|_| true).unwrap();
    assert_eq!(summary.session.input_tokens, 170.0);
    assert_eq!(summary.today.input_tokens, 170.0);
    let none = store.usage_summary("t", 0, &|provider| provider != ProviderId::Codex).unwrap();
    assert_eq!(none.today.input_tokens, 0.0);
    assert_eq!(store.usage_summary("missing", 0, &|_| true).unwrap(), crate::usage::UsageSummary::default());
}

#[test]
fn keeps_usage_with_the_provider_that_spent_it_after_the_chat_moves() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &usage(1.0, None, false)).unwrap();
    store
        .move_thread_to_provider(
            "t",
            &ProviderMove {
                provider: ProviderId::ClaudeCode,
                agent: None,
                account_id: Some("work".into()),
                provider_session_id: "s2".into(),
                carried: false,
            },
        )
        .unwrap();
    assert_eq!(store.usage_events().unwrap()[0].provider, ProviderId::Codex);
    let moved = store.thread("t").unwrap().unwrap();
    assert_eq!(moved.provider, ProviderId::ClaudeCode);
    assert!(store.thread_needs_handover("t").unwrap());
    assert_eq!(store.left_provider_sessions(ProviderId::Codex).unwrap(), vec!["t".to_string()]);
}

#[test]
fn removes_diff_decisions_and_rows_with_a_deleted_chat_and_its_subagents() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    let mut sub = NewThread::new("sub", "/p", ProviderId::Codex, "Sub");
    sub.ephemeral = true;
    sub.owner_thread_id = Some("t".into());
    store.add_thread(sub).unwrap();
    store.set_diff_decision("t", "file", DiffDecision::Reject).unwrap();
    assert_eq!(store.diff_decision("t", "file").unwrap(), Some(DiffDecision::Reject));
    store.append("t", &item_completed(&message_item("m", "turn", ItemStatus::Completed, "doomed words"))).unwrap();
    store.append("sub", &turn_started("x", 1.0)).unwrap();
    store.begin_thread_delete("t", true).unwrap();
    assert!(store.thread("t").unwrap().is_none());
    assert!(store.thread("sub").unwrap().is_none());
    assert!(store.history("t", 0).unwrap().is_empty());
    assert!(store.has_thread_delete_work());
    store.finish_thread_deletes().unwrap();
    let events: i64 = store.connection().query_row("SELECT count(*) FROM events", [], |row| row.get(0)).unwrap();
    assert_eq!(events, 0);
    assert_eq!(store.diff_decision("t", "file").unwrap(), None);
    assert!(store.search_sessions(&SessionSearchOptions { query: "doomed".into(), ..Default::default() }).unwrap().results.is_empty());
    assert_eq!(store.left_provider_sessions(ProviderId::Codex).unwrap(), vec!["t".to_string()]);
    // A new chat may take the id at once.
    thread(&mut store, "t", "/p");
    assert!(store.history("t", 0).unwrap().is_empty());
}

#[test]
fn refuses_to_delete_an_isolated_checkout_before_it_is_discarded() {
    let mut store = store();
    store.add_project("/p", None).unwrap();
    let mut isolated = NewThread::new("t", "/p", ProviderId::Codex, "Chat");
    isolated.worktree_path = Some("/p/.worktrees/t".into());
    isolated.worktree_branch = Some("b".into());
    store.add_thread(isolated).unwrap();
    assert_eq!(store.worktrees().unwrap().len(), 1);
    assert!(matches!(store.delete_thread("t", false), Err(StoreError::CheckoutNotDiscarded)));
    store.forget_worktree("t").unwrap();
    store.delete_thread("t", false).unwrap();
    assert!(store.thread("t").unwrap().is_none());
}

#[test]
fn writes_a_replay_after_the_read_that_built_it_and_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db.sqlite");
    let saved = |store: &Store| -> i64 {
        store.connection().query_row("SELECT count(*) FROM thread_replay_snapshots", [], |row| row.get(0)).unwrap()
    };
    {
        let mut store = Store::open(&file).unwrap();
        thread(&mut store, "t", "/p");
        store.append("t", &turn_started("turn", 1.0)).unwrap();
        let last = store.append("t", &turn_completed("turn", DomainEventStatus::Completed)).unwrap();
        let replay = Arc::new(compact_history_replay(&store.history("t", 0).unwrap()));
        store.save_replay_snapshot("t", last, replay.clone(), false).unwrap();
        assert_eq!(saved(&store), 0);
        assert!(store.has_tail_replay_snapshot_in_memory("t"));
        let due = store.next_maintenance_at().unwrap();
        store.run_maintenance(due + Duration::from_millis(1));
        assert_eq!(saved(&store), 1);
        thread(&mut store, "u", "/p");
        store.save_replay_snapshot("u", 0, Arc::new(Vec::new()), true).unwrap();
        // A newer event: the cached replay stays a base, no longer the tail.
        store.append("t", &turn_started("next", 2.0)).unwrap();
        assert!(!store.has_tail_replay_snapshot_in_memory("t"));
        assert_eq!(store.replay_snapshot_at("t", last).unwrap().unwrap().len(), replay.len());
        assert!(store.replay_snapshot_at("t", last + 100).unwrap().is_none());
        store.close().unwrap();
    }
    let mut store = Store::open(&file).unwrap();
    assert_eq!(saved(&store), 2);
    let (seq, entries) = store.replay_snapshot_base("t").unwrap().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(seq > 0);
    // The saved replay is no longer the tail: a response must rebuild.
    assert!(store.tail_replay_snapshot_for_response("t").unwrap().is_none());
    let fresh = store.tail_replay_snapshot_for_response("u");
    assert!(fresh.unwrap().is_some());
    // Closing a thread drops its saved replay.
    store.close_thread("t").unwrap();
    assert_eq!(saved(&store), 1);
}

#[test]
fn reads_the_newest_page_from_the_indexed_tail_like_the_whole_log() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    for turn in 0..40 {
        let id = format!("turn{turn}");
        store.append("t", &turn_started(&id, turn as f64)).unwrap();
        store.append("t", &item_started(&message_item(&format!("m{turn}"), &id, ItemStatus::Started, ""))).unwrap();
        for _ in 0..5 {
            store.append("t", &item_delta(&id, &format!("m{turn}"), "word ")).unwrap();
        }
        store.append("t", &item_completed(&message_item(&format!("m{turn}"), &id, ItemStatus::Completed, ""))).unwrap();
        // Each turn's own counts: compaction keeps every one, so the tail can vouch.
        store.append("t", &usage(1.0, Some(1000.0), false)).unwrap();
        store.append("t", &turn_completed(&id, DomainEventStatus::Completed)).unwrap();
    }
    let whole = read_history_page(
        "t",
        &compact_history_replay(&store.history("t", 0).unwrap()),
        HistoryPageRequest { turn_limit: Some(5), ..Default::default() },
    );
    let tail = read_indexed_newest_history_page(&store, "t", Some(5), Some(16)).expect("index vouches");
    assert_eq!(tail.events, whole.events);
    assert_eq!(tail.page, whole.page);
    // Running totals fold away in a compact tail: the reader declines rather than guess.
    thread(&mut store, "u", "/p");
    for turn in 0..20 {
        let id = format!("turn{turn}");
        store.append("u", &turn_started(&id, turn as f64)).unwrap();
        store.append("u", &usage(1.0, None, true)).unwrap();
        store.append("u", &turn_completed(&id, DomainEventStatus::Completed)).unwrap();
    }
    assert!(read_indexed_newest_history_page(&store, "u", Some(5), Some(16)).is_none());
}

#[test]
fn imports_provider_history_with_stable_positions_and_retires_changed_entries() {
    let mut store = store();
    store.add_project("/w", None).unwrap();
    let session: ProviderHistorySession = serde_json::from_value(json!({
        "id": "s1", "workspacePath": "/w", "title": "Imported", "createdAt": 10, "updatedAt": 20, "revision": "r1"
    }))
    .unwrap();
    store.add_provider_thread("external:s1", ProviderId::Codex, &session, None).unwrap();
    store.save_provider_history(ProviderId::Codex, "external:s1", &session).unwrap();
    let keyed = |key: &str, event: DomainEvent| KeyedEvent { key: key.into(), event };
    let first = vec![
        keyed("turn", turn_started("import:1", 10.0)),
        keyed("m", item_completed(&message_item("m", "import:1", ItemStatus::Completed, "v1"))),
    ];
    assert!(store.merge_provider_history("external:s1", "r1", &first).unwrap());
    assert!(!store.merge_provider_history("external:s1", "r1", &first).unwrap());
    let changed = vec![
        keyed("turn", turn_started("import:1", 10.0)),
        keyed("m", item_completed(&message_item("m", "import:1", ItemStatus::Completed, "v2"))),
    ];
    assert!(store.merge_provider_history("external:s1", "r2", &changed).unwrap());
    let history = store.history("external:s1", 0).unwrap();
    assert_eq!(history.len(), 2);
    let DomainEvent::ItemCompleted { item } = &*history[1].event else { panic!() };
    assert_eq!(item.text.as_deref(), Some("v2"));
    assert!(store.local_history("external:s1").unwrap().is_empty());
    let records = store.provider_histories().unwrap();
    assert_eq!(records[0].loaded_revision.as_deref(), Some("r2"));
    assert_eq!(store.thread("external:s1").unwrap().unwrap().last_active_at, 20);
}

#[test]
fn keeps_provider_account_rows_and_snapshots_with_their_account() {
    let mut store = store();
    store.add_provider_account(ProviderId::Codex, "work", Some("Work"), None, true, 1).unwrap();
    store.set_provider_account_snapshot(ProviderId::Codex, "work", ProviderAccountSnapshotKind::Limits, "{}").unwrap();
    store.set_provider_account_snapshot(ProviderId::Codex, "ghost", ProviderAccountSnapshotKind::Limits, "{}").unwrap();
    assert!(store.provider_account_snapshot(ProviderId::Codex, "ghost", ProviderAccountSnapshotKind::Limits).unwrap().is_none());
    store.rename_provider_account(ProviderId::Codex, DEFAULT_ACCOUNT_ID, "Personal").unwrap();
    store.set_active_provider_account(ProviderId::Codex, "work").unwrap();
    let accounts = store.provider_accounts(ProviderId::Codex).unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(accounts.iter().any(|account| account.id == "work" && account.active));
    assert!(matches!(store.set_active_provider_account(ProviderId::Codex, "nope"), Err(StoreError::AccountNotFound)));
    assert!(store.remove_provider_account(ProviderId::Codex, "work").unwrap());
    assert!(store.provider_account_snapshot(ProviderId::Codex, "work", ProviderAccountSnapshotKind::Limits).unwrap().is_none());
}

#[test]
fn archives_and_prunes_closed_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store();
    thread(&mut store, "old", "/p");
    thread(&mut store, "live", "/p");
    store.append("old", &turn_started("turn", 1.0)).unwrap();
    store.close_thread("old").unwrap();
    let cutoff = super::store::now_ms() + 1;
    assert_eq!(store.history_cleanup_candidates(cutoff).unwrap(), vec!["old".to_string()]);
    let archive = dir.path().join("archive.jsonl");
    assert_eq!(store.prune_history(cutoff, &archive).unwrap(), 1);
    let text = std::fs::read_to_string(&archive).unwrap();
    assert!(text.lines().next().unwrap().contains("tastecode-history"));
    assert!(text.contains("\"table\":\"events\""));
    assert!(store.thread("old").unwrap().is_none());
    assert!(store.thread("live").unwrap().is_some());
    // Exclusive create: an existing archive is never overwritten.
    assert!(store.export_history(&archive).is_err());
}

#[test]
fn folds_streamed_fragments_a_completed_item_holds() {
    let mut store = store();
    thread(&mut store, "t", "/p");
    store.append("t", &item_started(&message_item("m", "turn", ItemStatus::Started, ""))).unwrap();
    store.append("t", &item_delta("turn", "m", "a")).unwrap();
    store.append("t", &item_delta("turn", "m", "b")).unwrap();
    store.append("t", &item_completed(&message_item("m", "turn", ItemStatus::Completed, "ab"))).unwrap();
    assert_eq!(store.fold_completed_item_deltas().unwrap(), 2);
    assert_eq!(store.history("t", 0).unwrap().len(), 2);
    store.reclaim_history_space().unwrap();
}

#[test]
fn records_subagent_runs_and_interrupts_unfinished_ones_on_recovery() {
    let mut store = store();
    thread(&mut store, "parent", "/p");
    let snapshot: egoista_contracts::Subagent =
        serde_json::from_value(json!({"id": "a1", "state": "running", "background": true})).unwrap();
    store
        .add_subagent_run(&subagent_runs::StoredSubagentRun {
            item_id: "tool".into(),
            parent_thread_id: "parent".into(),
            short_id: "a1".into(),
            turn_id: "turn".into(),
            thread_id: None,
            provider: ProviderId::Codex,
            agent: None,
            model: None,
            name: None,
            task: "x".repeat(5_000),
            state: subagent_runs::SubagentRunState::Running,
            snapshot,
            result: None,
            created_at: 1,
            finished_at: None,
            delivered_at: None,
            follow_up: None,
        })
        .unwrap();
    store.recover_interrupted_threads().unwrap();
    let run = store.subagent_run("tool").unwrap().unwrap();
    assert_eq!(run.state, subagent_runs::SubagentRunState::Interrupted);
    let history = store.history("parent", 0).unwrap();
    let DomainEvent::ItemCompleted { item } = &*history[0].event else { panic!() };
    assert_eq!(item.subagent.as_ref().unwrap().state, egoista_contracts::SubagentState::Interrupted);
    assert!(item.text.as_ref().unwrap().len() < 2_200);
}

#[tokio::test]
async fn the_writer_thread_batches_appends_and_answers_calls_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let handle = StoreHandle::open(dir.path().join("db.sqlite")).await.unwrap();
    handle
        .call(|store| {
            thread(store, "t", "/p");
            Ok(())
        })
        .await
        .unwrap();
    let appends = (0..200).map(|index| {
        let handle = handle.clone();
        async move { handle.append("t", item_delta("turn", "m", &format!("{index} "))).await }
    });
    let results: Vec<_> = futures_join(appends).await;
    let mut seqs: Vec<i64> = results.into_iter().map(|result| result.unwrap().seq).collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), 200);
    let count = handle.call(|store| Ok(store.history("t", 0)?.len())).await.unwrap();
    assert_eq!(count, 200);
    handle.close().await.unwrap();
    assert!(matches!(handle.call(|_| Ok(())).await, Err(StoreError::Closed)));
    let started = Instant::now();
    assert!(started.elapsed() < Duration::from_secs(5));
}

async fn futures_join<F: std::future::Future + Send + 'static>(futures: impl Iterator<Item = F>) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let tasks: Vec<_> = futures.map(tokio::spawn).collect();
    let mut outputs = Vec::with_capacity(tasks.len());
    for task in tasks {
        outputs.push(task.await.unwrap());
    }
    outputs
}

