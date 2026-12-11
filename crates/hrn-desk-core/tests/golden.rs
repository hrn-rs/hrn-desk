use hrn_desk_core::protocol::{
    AgentDriverKind, ApprovalDecision, ApprovalGrantScope, DiffState, MuxEventEnvelope,
    StructuredProtocol, TabAttention, TabDto, TabEvent, TabEventEnvelope, TabRole, TabStatus,
    TabTransport,
};
use hrn_desk_core::store::{Item, Priority, Store, TurnState};

fn old_tabs() -> Vec<TabDto> {
    serde_json::from_str(include_str!("fixtures/tabs_ec4ffe7.json")).unwrap()
}

fn w4_events() -> Vec<TabEventEnvelope> {
    include_str!("fixtures/tab_events_w4.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn ec4ffe7_tabs_decode_with_defaults() {
    let tabs = old_tabs();
    assert_eq!(tabs.len(), 4);
    let dir = &tabs[0];
    assert_eq!(dir.transport, TabTransport::Pty);
    assert_eq!(dir.effective_role(), TabRole::Director);
    assert_eq!((dir.last_seq, dir.pending_approvals), (0, 0));
    assert_eq!(dir.attention, TabAttention::None);
    assert!(dir.has_pty() && !dir.is_structured());
    assert_eq!(dir.chat_history.len(), 2);
    assert_eq!(tabs[1].subagents.len(), 1);
    assert_eq!(
        tabs[2].transport,
        TabTransport::Acp {
            client: Some("zed".into())
        }
    );
    assert_eq!(tabs[2].role, TabRole::Session);
    let future = &tabs[3];
    assert_eq!(future.driver, AgentDriverKind::Unknown);
    assert_eq!(future.transport, TabTransport::Unknown);
    assert_eq!(future.role, TabRole::Unknown);
    assert_eq!(future.status, TabStatus::Unknown);
}

#[test]
fn w4_tab_decodes_structured_fields() {
    let tab: TabDto = serde_json::from_str(include_str!("fixtures/tab_w4.json")).unwrap();
    assert_eq!(
        tab.transport,
        TabTransport::Structured {
            protocol: StructuredProtocol::HrnAcp
        }
    );
    assert!(tab.is_structured() && !tab.has_pty());
    assert_eq!(tab.last_seq, 42);
    assert_eq!(tab.pending_approvals, 1);
    assert_eq!(tab.attention, TabAttention::Approval);
    assert!(tab.capabilities.unwrap().switch_to_pty);
}

#[test]
fn w4_envelopes_decode_every_variant() {
    let events = w4_events();
    assert_eq!(events.len(), 9);
    assert_eq!(events[2].sub_id.as_deref(), Some("sub_1"));
    assert!(matches!(
        &events[2].event,
        TabEvent::FileDiff {
            state: DiffState::Proposed,
            artifact: Some(_),
            ..
        }
    ));
    assert!(matches!(
        &events[4].event,
        TabEvent::ApprovalResolved {
            decision: ApprovalDecision::Approve {
                scope: ApprovalGrantScope::File
            },
            ..
        }
    ));
    assert!(matches!(
        &events[6].event,
        TabEvent::TransportSwitched {
            to: TabTransport::Pty,
            generation: 3,
            ..
        }
    ));
    assert_eq!(events[7].event, TabEvent::Unknown);
}

#[test]
fn store_projects_w4_timeline() {
    let mut store = Store::default();
    let tab: TabDto = serde_json::from_str(include_str!("fixtures/tab_w4.json")).unwrap();
    store.set_snapshot(Vec::new(), vec![tab]);
    let events = w4_events();
    store.apply_tab_events("tab_9", &events[..4]);
    let timeline = &store.timelines["tab_9"];
    assert_eq!(timeline.pending_approvals.len(), 1);
    assert_eq!(
        store.priority(store.tab("tab_9").unwrap()),
        Priority::Waiting
    );

    store.apply_tab_events("tab_9", &events[4..]);
    // Replayed overlap after a reconnect.
    assert!(!store.apply_tab_events("tab_9", &events[2..4]));
    let timeline = &store.timelines["tab_9"];
    assert!(timeline.pending_approvals.is_empty());
    assert_eq!(timeline.last_seq, 47);
    assert_eq!(timeline.generation, 3);
    assert_eq!(timeline.context_window, Some(200_000));
    let turn = &timeline.turns[0];
    assert_eq!(turn.state, TurnState::Done);
    let items: Vec<&Item> = turn.steps.iter().flat_map(|s| &s.items).collect();
    assert!(items.iter().any(|i| matches!(
        i,
        Item::Approval { resolution: Some(r), .. } if r.starts_with("approved (file) by desk")
    )));
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Thinking { live: false, .. }))
    );
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Message { text, .. } if text == "ok"))
    );
}

#[test]
fn mux_envelope_tab_updated_round_trips() {
    let tab = &old_tabs()[1];
    let json = serde_json::json!({"seq": 9, "timestamp_ms": 1,
        "event": {"type": "tab_updated", "tab": tab}});
    let env: MuxEventEnvelope = serde_json::from_value(json).unwrap();
    let mut store = Store::default();
    store.apply_mux(&env.event);
    assert_eq!(store.tabs.len(), 1);
    let unknown: MuxEventEnvelope =
        serde_json::from_str(r#"{"seq":10,"event":{"type":"hook_received","tab_id":"x"}}"#)
            .unwrap();
    store.apply_mux(&unknown.event);
    assert_eq!(store.tabs.len(), 1);
}
