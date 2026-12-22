//! The client as data: what the node sends and what keys do, with no
//! terminal and no node.

use super::*;
use crossterm::event::{KeyEventKind, KeyEventState};
use thumbs_proto::{Account, Event, ModelChoice};

pub(crate) fn ev(seq: Seq, kind: EventKind) -> ServerMsg {
    ServerMsg::Event(Event {
        seq,
        parent: seq.checked_sub(1),
        session: "main".into(),
        at: "2026-12-04T19:30:01.120Z".into(),
        kind,
    })
}
pub(crate) fn info(id: &str, state: SessionState) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        cwd: "/tmp".into(),
        model: "gemma-4-e4b".into(),
        state,
        parent: None,
        name: None,
        created_at: "2026-12-04T19:00:00Z".into(),
        last_seq: 0,
        work: Default::default(),
    }
}
/// A short turn: the user asks, the agent streams, runs bash, answers.
pub(crate) fn canned() -> Vec<ServerMsg> {
    vec![
        ServerMsg::Welcome {
            protocol: thumbs_proto::PROTOCOL,
            node: "n".into(),
            version: "0.1.0".into(),
            sessions: vec![info("main", SessionState::Idle)],
        },
        ev(
            1,
            EventKind::InboxReceived {
                from: "client:web".into(),
                text: "run the tests".into(),
                urgent: false,
            },
        ),
        ev(
            2,
            EventKind::Message {
                role: "user".into(),
                text: "run the tests".into(),
                from: Some("client:web".into()),
            },
        ),
        ev(3, EventKind::TurnStarted {}),
        ev(
            0,
            EventKind::TextDelta {
                text: "Running ".into(),
            },
        ),
        ev(
            0,
            EventKind::TextDelta {
                text: "them.".into(),
            },
        ),
        ev(
            4,
            EventKind::ModelCalled {
                model: "gemma-4-e4b".into(),
                req: "blob:a".into(),
                resp: "blob:b".into(),
                tokens_in: 1000,
                tokens_out: 50,
                cached: 800,
                ms: 900,
                ttft_ms: 100,
                finish: "tool_calls".into(),
            },
        ),
        ev(
            5,
            EventKind::Message {
                role: "assistant".into(),
                text: "Running them now.".into(),
                from: None,
            },
        ),
        ev(
            6,
            EventKind::ToolCalled {
                call_id: "c1".into(),
                tool: "bash".into(),
                version: 1,
                args: r#"{"command":"cargo test"}"#.into(),
                input: "blob:c".into(),
            },
        ),
        ev(
            7,
            EventKind::ToolReturned {
                call_id: "c1".into(),
                tool: "bash".into(),
                ok: true,
                ms: 1234,
                preview: "test result: ok. 3 passed".into(),
                output: "blob:d".into(),
                bytes: 30,
                effect: String::new(),
            },
        ),
        ev(
            8,
            EventKind::InboxReceived {
                from: "agent:helper".into(),
                text: "done on my side".into(),
                urgent: false,
            },
        ),
        ev(
            9,
            EventKind::TurnEnded {
                reason: "done".into(),
                ms: 4200,
                steps: 2,
                tokens_in: 1000,
                tokens_out: 50,
                cached: 800,
            },
        ),
        ServerMsg::Live {
            session: "main".into(),
            seq: 9,
            open: Vec::new(),
        },
    ]
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..key(KeyCode::Char(c))
    }
}

fn typed(app: &mut App, s: &str) {
    for c in s.chars() {
        app.key(key(KeyCode::Char(c)));
    }
}

fn live(session: &str) -> App {
    let mut app = App::new(session);
    for m in canned() {
        app.apply(m);
    }
    app
}

#[test]
fn a_canned_turn_builds_the_transcript() {
    let app = live("main");
    let kinds: Vec<&str> = app
        .entries
        .iter()
        .map(|e| match e {
            Entry::User { .. } => "user",
            Entry::Assistant { .. } => "assistant",
            Entry::Tool { .. } => "tool",
            Entry::Inbox { .. } => "inbox",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["user", "assistant", "tool", "inbox"]);
    assert!(app.entries.iter().all(Entry::done));
    assert_eq!((app.tokens_in, app.turns), (1000, 1));
    assert!(app.live && app.state == SessionState::Idle);
    let text = transcript_text(&app);
    assert!(text.contains("> run the tests"), "{text}");
    assert!(
        text.contains("⏺ bash(cargo test)\n  ⎿  test result: ok. 3 passed"),
        "{text}"
    );
}

#[test]
fn a_streaming_message_and_a_running_tool_wait_for_the_scrollback() {
    let mut app = App::new("main");
    app.apply(ev(1, EventKind::TurnStarted {}));
    app.apply(ev(
        0,
        EventKind::TextDelta {
            text: "Look".into(),
        },
    ));
    assert!(!app.entries[0].done());
    app.apply(ev(
        2,
        EventKind::ToolCalled {
            call_id: "c".into(),
            tool: "ls".into(),
            version: 1,
            args: "{}".into(),
            input: String::new(),
        },
    ));
    assert!(app.entries[0].done(), "a tool call ends the message");
    assert!(!app.entries[1].done());
    app.apply(ev(
        3,
        EventKind::TurnEnded {
            reason: "cancelled".into(),
            ms: 1,
            steps: 1,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
        },
    ));
    assert!(app.entries[1].done(), "the turn's end settles its tools");
}

#[test]
fn replayed_events_are_not_applied_twice_and_others_are_ignored() {
    let mut app = live("main");
    let n = app.entries.len();
    let traced = canned()
        .into_iter()
        .filter(|m| !matches!(m, ServerMsg::Event(e) if !e.kind.traced()));
    for m in traced {
        app.apply(m);
    }
    assert_eq!(app.entries.len(), n);
    let mut other = live("zeta");
    assert!(other.entries.is_empty());
    other.apply(ev(1, EventKind::TurnStarted {}));
    assert_eq!(other.state, SessionState::Idle);
}

#[test]
fn enter_says_when_idle_queues_when_working_and_waits_until_live() {
    let mut early = App::new("");
    typed(&mut early, "hi");
    assert!(early.key(key(KeyCode::Enter)).is_empty());
    assert_eq!(early.pending.as_deref(), Some("hi"));
    let mut app = live("main");
    typed(&mut app, "next");
    assert_eq!(
        app.key(key(KeyCode::Enter)),
        [Action::Send(ClientMsg::Say {
            session: "main".into(),
            text: "next".into()
        })]
    );
    app.state = SessionState::Working;
    typed(&mut app, "also");
    assert!(matches!(
        &app.key(key(KeyCode::Enter))[..],
        [Action::Send(ClientMsg::Steer { urgent: false, .. })]
    ));
    assert!(matches!(
        &app.key(key(KeyCode::Esc))[..],
        [Action::Send(ClientMsg::Cancel { .. })]
    ));
}

#[test]
fn keys_edit_like_a_shell_prompt() {
    let mut app = App::new("s");
    typed(&mut app, "hello world");
    app.key(ctrl('w'));
    assert_eq!(app.input.text, "hello ");
    app.key(ctrl('a'));
    typed(&mut app, ">");
    assert_eq!(app.input.text, ">hello ");
    app.key(ctrl('e'));
    app.key(ctrl('j'));
    typed(&mut app, "two");
    assert_eq!(app.input.text, ">hello \ntwo");
    app.key(ctrl('u'));
    assert_eq!(app.input.text, ">hello \n");
    typed(&mut app, "x\\");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        app.input.text, ">hello \nx\n",
        "a backslash then Enter is a new line"
    );
    let shift_enter = KeyEvent {
        modifiers: KeyModifiers::SHIFT,
        ..key(KeyCode::Enter)
    };
    let mut live_app = live("main");
    typed(&mut live_app, "first");
    assert!(live_app.key(shift_enter).is_empty());
    typed(&mut live_app, "second");
    assert_eq!(live_app.input.text, "first\nsecond");
    assert_eq!(
        live_app.key(key(KeyCode::Enter)),
        [Action::Send(ClientMsg::Say {
            session: "main".into(),
            text: "first\nsecond".into()
        })]
    );
}

#[test]
fn emacs_keys_move_kill_and_yank() {
    let alt = |c| KeyEvent {
        modifiers: KeyModifiers::ALT,
        ..key(KeyCode::Char(c))
    };
    let mut app = App::new("s");
    typed(&mut app, "one two-three é");
    app.key(alt('b'));
    app.key(alt('b'));
    app.key(alt('d'));
    assert_eq!(app.input.text, "one two- é");
    app.key(ctrl('a'));
    app.key(ctrl('y'));
    assert_eq!(app.input.text, "threeone two- é");
    app.key(ctrl('d'));
    app.key(ctrl('h'));
    assert_eq!(app.input.text, "threne two- é");

    app.key(ctrl('e'));
    app.key(ctrl('w'));
    app.key(ctrl('w'));
    assert_eq!(app.input.text, "threne ");
    app.key(ctrl('y'));
    assert_eq!(app.input.text, "threne two- é", "kills in a row are one");
    app.key(ctrl('t'));
    assert_eq!(app.input.text, "threne two-é ");

    let mut app = App::new("s");
    typed(&mut app, "abc");
    app.key(ctrl('j'));
    typed(&mut app, "défg");
    app.key(ctrl('p'));
    typed(&mut app, "!");
    assert_eq!(
        app.input.text, "abc!\ndéfg",
        "a short line stops at its end"
    );
    app.key(ctrl('k'));
    assert_eq!(
        app.input.text, "abc!défg",
        "at a line's end the newline goes"
    );
    app.key(ctrl('y'));
    app.key(ctrl('b'));
    app.key(ctrl('b'));
    app.key(ctrl('n'));
    typed(&mut app, "?");
    assert_eq!(app.input.text, "abc!\ndéf?g");
}

#[test]
fn up_climbs_through_a_recalled_message_to_the_one_before() {
    let mut app = live("main");
    app.history = vec!["one".into(), "a\nb".into()];
    app.key(ctrl('p'));
    assert_eq!(app.input.text, "a\nb");
    app.key(ctrl('p'));
    assert_eq!(app.input.text, "a\nb");
    app.key(ctrl('p'));
    assert_eq!(app.input.text, "one");
}

#[test]
fn control_keys_stay_out_of_a_secret() {
    let mut app = App::new("s");
    app.secret = Some(Secret {
        ask: None,
        provider: "gemini".into(),
        title: String::new(),
        why: String::new(),
        value: String::new(),
    });
    typed(&mut app, "keyy");
    app.key(ctrl('h'));
    app.key(ctrl('a'));
    assert_eq!(app.secret.as_ref().unwrap().value, "key");
    app.key(ctrl('u'));
    assert_eq!(app.secret.as_ref().unwrap().value, "");
}

#[test]
fn ctrl_c_clears_then_exits_on_a_second_press() {
    let mut app = App::new("s");
    typed(&mut app, "draft");
    assert!(app.key(ctrl('c')).is_empty());
    assert!(app.input.text.is_empty());
    assert!(app.key(ctrl('c')).is_empty());
    assert!(app.quit_armed.is_some());
    assert_eq!(app.key(ctrl('c')), [Action::Quit]);
    assert_eq!(App::new("s").key(ctrl('d')), [Action::Quit]);
}

#[test]
fn history_walks_back_and_forth() {
    let mut app = live("main");
    for t in ["one", "two"] {
        typed(&mut app, t);
        app.key(key(KeyCode::Enter));
    }
    app.key(key(KeyCode::Up));
    assert_eq!(app.input.text, "two");
    app.key(key(KeyCode::Up));
    assert_eq!(app.input.text, "one");
    app.key(key(KeyCode::Down));
    assert_eq!(app.input.text, "two");
    app.key(key(KeyCode::Down));
    assert!(app.input.text.is_empty());
}

#[test]
fn slash_commands_complete_and_run() {
    let mut app = live("main");
    typed(&mut app, "/re");
    assert_eq!(app.slash_matches()[0].0, "/resume");
    app.key(key(KeyCode::Tab));
    assert_eq!(app.input.text, "/resume");
    assert_eq!(
        app.key(key(KeyCode::Enter)),
        [Action::Send(ClientMsg::Sessions)]
    );
    assert_eq!(
        app.menu.as_ref().map(|m| m.kind.clone()),
        Some(MenuKind::Sessions)
    );
    app.apply(ServerMsg::Sessions {
        sessions: vec![
            info("main", SessionState::Idle),
            info("older", SessionState::Idle),
        ],
    });
    app.key(key(KeyCode::Down));
    let acts = app.key(key(KeyCode::Enter));
    assert!(matches!(
        &acts[..],
        [Action::Send(ClientMsg::Open { session: Some(s), cwd: None, .. })] if s == "older"
    ));
    assert!(app.switching);
    typed(&mut app, "/clear");
    let acts = app.key(key(KeyCode::Enter));
    assert!(matches!(
        &acts[..],
        [Action::Send(ClientMsg::Open { session: None, .. })]
    ));
    typed(&mut app, "/exit");
    assert_eq!(app.key(key(KeyCode::Enter)), [Action::Quit]);
}

#[test]
fn model_picks_any_providers_model() {
    let mut app = live("main");
    typed(&mut app, "/model");
    app.key(key(KeyCode::Enter));
    let choice = |id: &str| ModelChoice {
        id: id.into(),
        name: id.into(),
        ..ModelChoice::default()
    };
    app.apply(ServerMsg::Accounts(Box::new(Accounts {
        active: "claude".into(),
        connected: vec![
            Account {
                provider: "claude".into(),
                label: "from your config".into(),
                model: "claude-opus-5-5".into(),
                models: vec![choice("claude-opus-5-5")],
            },
            Account {
                provider: "gemini".into(),
                label: "from your config".into(),
                model: "gemini-4-argon".into(),
                models: vec![choice("gemini-4-argon")],
            },
        ],
        ..Accounts::default()
    })));
    let m = app.menu.clone().unwrap();
    assert_eq!(m.items.len(), 2);
    assert!(m.items[0].current && m.selected == 0);
    typed(&mut app, "argon");
    assert_eq!(app.menu.as_ref().unwrap().shown().len(), 1);
    assert_eq!(
        app.key(key(KeyCode::Enter)),
        [Action::Send(ClientMsg::Account(AccountAsk::Use {
            provider: "gemini".into(),
            model: "gemini-4-argon".into()
        }))]
    );
}

#[test]
fn models_list_smartest_first_then_cheapest() {
    let rated = |id: &str, intelligence: f64, cost: Option<f64>| ModelChoice {
        id: id.into(),
        name: id.into(),
        rating: Some(thumbs_proto::Rating {
            intelligence,
            cost_per_task: cost,
            ..Default::default()
        }),
    };
    let a = Accounts {
        connected: vec![Account {
            provider: "p".into(),
            models: vec![
                ModelChoice {
                    id: "unrated".into(),
                    name: "unrated".into(),
                    ..ModelChoice::default()
                },
                rated("dear", 55.0, Some(12.2)),
                rated("dull", 24.0, Some(0.27)),
                rated("cheap", 55.0, Some(3.8)),
            ],
            ..Account::default()
        }],
        ..Accounts::default()
    };
    let items = model_items(&a);
    let order: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(order, ["cheap", "dear", "dull", "unrated"]);
    assert_eq!(items[0].detail, "p · cheap · AA 55 · $3.80/task");
    assert_eq!(items[1].detail, "p · dear · AA 55 · $12/task");
}

#[test]
fn a_secret_is_typed_as_stars_and_sent_alone() {
    let mut app = live("main");
    app.apply(ev(
        10,
        EventKind::SecretAsked {
            ask: "a1".into(),
            connection: "github".into(),
            name: "token".into(),
            why: "to read your pulls".into(),
            hidden: true,
        },
    ));
    assert!(app.secret.is_some());
    typed(&mut app, "s3cret");
    assert!(app.input.text.is_empty(), "the prompt never holds it");
    let acts = app.key(key(KeyCode::Enter));
    assert!(matches!(
        &acts[..],
        [Action::Send(ClientMsg::Secret { ask, value: Some(v) })] if ask == "a1" && v.0 == "s3cret"
    ));
    typed(&mut app, "/login");
    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Enter));
    typed(&mut app, "sk-1");
    assert!(matches!(
        &app.key(key(KeyCode::Enter))[..],
        [Action::Send(ClientMsg::Account(AccountAsk::Key { provider, .. }))] if provider == "anthropic"
    ));
}

#[test]
fn a_new_session_takes_over_when_the_node_opens_it() {
    let mut app = App::new("");
    app.apply(ServerMsg::Opened {
        session: info("s9", SessionState::Idle),
    });
    assert_eq!(app.session, "s9");
    app.apply(ev(
        1,
        EventKind::SessionOpened {
            cwd: "/w".into(),
            model: "m".into(),
            prompt_hash: String::new(),
            tools_hash: String::new(),
            config: Value::Null,
            parent: None,
        },
    ));
    let mut ev1 = ev(1, EventKind::TurnStarted {});
    if let ServerMsg::Event(e) = &mut ev1 {
        e.session = "s9".into();
    }
    assert!(matches!(
        app.entries.first(),
        None | Some(Entry::Welcome { .. })
    ));
}

#[test]
fn a_write_waits_on_ctrl_y_or_ctrl_n() {
    let mut app = live("main");
    assert!(app.key(ctrl('y')).is_empty(), "nothing to allow");
    let asked = |seq, ask: &str| {
        ev(
            seq,
            EventKind::ConfirmAsked {
                ask: ask.into(),
                connection: "club".into(),
                what: "POST api.example.com/rsvp".into(),
            },
        )
    };
    app.apply(asked(101, "confirm-1"));
    app.apply(asked(102, "confirm-2"));
    let answer = |ask: &str, allow| {
        vec![Action::Send(ClientMsg::Confirm {
            ask: ask.into(),
            allow,
        })]
    };
    assert_eq!(app.key(ctrl('y')), answer("confirm-1", true));
    app.apply(ev(
        103,
        EventKind::ConfirmSettled {
            ask: "confirm-1".into(),
            allowed: true,
        },
    ));
    assert_eq!(app.key(ctrl('n')), answer("confirm-2", false));
    // A replay's prompts wait only while the node says they're open.
    app.apply(ServerMsg::Live {
        session: "main".into(),
        seq: 103,
        open: Vec::new(),
    });
    assert!(app.confirms.is_empty());
}
