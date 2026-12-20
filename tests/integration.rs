use sky_harbor::{
    devices::Inventory,
    fs_ops::Control,
    integration::{
        workspace::{Restore, Snapshot},
        *,
    },
    navigation::{Browser, Place, VolumeRef},
};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
fn fixture() -> (TempDir, Client, UnixListener) {
    let dir = TempDir::new().unwrap();
    let scope = dir.path().join("sky-mirror");
    fs::create_dir(&scope).unwrap();
    for d in [dir.path(), &scope] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap()
    }
    let sock = scope.join("wayland-lab.harbor-v1.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    let client = Client::for_display(dir.path().to_owned(), "wayland-lab".into()).unwrap();
    (dir, client, listener)
}
fn recv(conn: &mut UnixStream) -> Frame {
    conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut size = [0; 4];
    conn.read_exact(&mut size).unwrap();
    let n = u32::from_be_bytes(size) as usize;
    assert!(n <= FRAME_LIMIT);
    let mut b = vec![0; n];
    conn.read_exact(&mut b).unwrap();
    serde_json::from_slice(&b).unwrap()
}
fn send(conn: &mut UnixStream, frame: Frame) {
    let bytes = serde_json::to_vec(&frame).unwrap();
    conn.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
    conn.write_all(&bytes).unwrap();
}
fn greet(l: &UnixListener, session: &Id, major: u16) -> UnixStream {
    let mut conn = l.accept().unwrap().0;
    let Frame::Hello { nonce, .. } = recv(&mut conn) else {
        panic!()
    };
    send(
        &mut conn,
        Frame::Welcome {
            major,
            minor: 1,
            nonce,
            session: session.clone(),
            capabilities: [
                "locate".into(),
                "workspace".into(),
                "unknown_future_feature".into(),
            ]
            .into(),
        },
    );
    conn
}
fn locate() -> Action {
    Action::Locate {
        window: "harbor-x".to_owned().try_into().unwrap(),
        target: Slot::Other,
        focus: Focus::Preserve,
    }
}
fn reply(session: &Id, request: &Id, status: Status) -> Frame {
    Frame::Reply {
        session: session.clone(),
        request: request.clone(),
        status,
        cards: vec![],
    }
}

const EXAMPLES: &str = include_str!("fixtures/mirror-v1.json");

#[test]
fn protocol_fixture_pins_the_handshake_and_all_advertised_actions() {
    use std::collections::{BTreeMap, BTreeSet, HashSet};

    let frames: Vec<Frame> = serde_json::from_str(EXAMPLES).unwrap();
    let wire: serde_json::Value = serde_json::from_str(EXAMPLES).unwrap();
    assert_eq!(serde_json::to_value(&frames).unwrap(), wire);
    assert!(!serde_json::to_string(&frames).unwrap().contains('/'));
    let hello = &wire[0];
    let welcome = &wire[1];
    assert_eq!(hello["type"], "hello");
    assert_eq!(welcome["type"], "welcome");
    for frame in [hello, welcome] {
        assert_eq!(frame["major"], MAJOR);
        assert_eq!(frame["minor"], MINOR);
    }
    assert_eq!(hello["nonce"], welcome["nonce"]);
    let session = &welcome["session"];
    let mut ids = HashSet::from([&hello["nonce"], &hello["client"], session]);
    assert_eq!(ids.len(), 3);

    let mut required = BTreeMap::from([
        ("locate", Capability::Locate),
        ("place", Capability::Place),
        ("preview", Capability::Preview),
        ("cycle", Capability::Cycle),
        ("save", Capability::Workspace),
        ("restore", Capability::Workspace),
        ("pending", Capability::Workspace),
        ("attach", Capability::Workspace),
        ("availability", Capability::Workspace),
        ("close", Capability::Cleanup),
    ]);
    let advertised: BTreeSet<Capability> =
        serde_json::from_value(welcome["capabilities"].clone()).unwrap();
    assert_eq!(advertised, required.values().copied().collect());
    let mut snapshots = HashSet::new();
    for (i, frame) in frames.iter().enumerate().skip(2) {
        let sample = &wire[i];
        assert_eq!(&sample["session"], session);
        if let Frame::Request {
            action,
            deadline_ms,
            ..
        } = frame
        {
            assert!(ids.insert(&sample["request"]));
            assert!(*deadline_ms > 0);
            action.validate().unwrap();
            let op = sample["action"]["op"].as_str().unwrap();
            assert_eq!(required.remove(op), Some(action.capability()), "{op}");
            if action.capability() == Capability::Workspace {
                snapshots.insert(&sample["action"]["snapshot"]);
            }
        }
    }
    assert!(required.is_empty(), "missing examples: {required:?}");
    assert_eq!(snapshots.len(), 1);
    assert!(ids.is_disjoint(&snapshots));
}

#[test]
fn sample_replies_and_cancellation_address_the_right_request() {
    use std::collections::HashMap;

    let frames: Vec<Frame> = serde_json::from_str(EXAMPLES).unwrap();
    let mut requests = HashMap::new();
    let mut located = Vec::new();
    let mut restored = 0;
    let mut cancelled = 0;
    for frame in &frames {
        match frame {
            Frame::Request {
                session,
                request,
                action,
                ..
            } => {
                assert!(requests.insert((session, request), action).is_none());
            }
            Frame::Reply {
                session,
                request,
                status,
                cards,
            } => match requests[&(session, request)] {
                Action::Locate {
                    focus: Focus::Preserve,
                    ..
                } => {
                    assert!(cards.is_empty());
                    located.push(*status);
                }
                Action::Restore { cards: saved, .. } => {
                    assert_eq!(*status, Status::Partial);
                    assert_eq!(cards.len(), saved.len());
                    for (result, input) in cards.iter().zip(saved) {
                        assert_eq!(result.card, input.card);
                        let expected = if input.online {
                            State::Visible
                        } else {
                            State::Offline
                        };
                        assert_eq!(result.state, expected);
                    }
                    restored += 1;
                }
                _ => panic!("mismatched reply example"),
            },
            Frame::Cancel { session, request } => {
                assert!(matches!(
                    requests[&(session, request)],
                    Action::Cycle {
                        direction: Direction::Next,
                        ..
                    }
                ));
                cancelled += 1;
            }
            Frame::Hello { .. } | Frame::Welcome { .. } => assert!(requests.is_empty()),
        }
    }
    assert_eq!(located, [Status::Accepted, Status::Completed]);
    assert_eq!((restored, cancelled), (1, 1));
}

#[test]
fn rejects_open_ended_input_and_invalid_targets() {
    assert!(
        serde_json::from_str::<Action>(
            r#"{"op":"cycle","window":"w","direction":"next","command":"do something"}"#
        )
        .is_err()
    );
    assert!(Handle::try_from("../file".to_owned()).is_err());
    assert!(Id::try_from("0".repeat(32)).is_err());
    assert!(
        Action::Place {
            window: "w".to_owned().try_into().unwrap(),
            target: Slot::Index(4),
            focus: Focus::Take
        }
        .validate()
        .is_err()
    );
    assert!(Client::for_display("/tmp".into(), "../outside".into()).is_err())
}

#[test]
fn missing_and_nonprivate_endpoints_fail_closed() {
    let (dir, client, l) = fixture();
    let cancel = Control::default();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(client.perform(locate(), &cancel), Err(Error::Untrusted));
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    drop(l);
    fs::remove_file(dir.path().join("sky-mirror/wayland-lab.harbor-v1.sock")).unwrap();
    assert_eq!(client.perform(locate(), &cancel), Err(Error::Unavailable))
}

#[test]
fn no_actions_for_an_old_peer_or_missing_capability() {
    for major in [0, 1] {
        let (_dir, client, l) = fixture();
        let job = thread::spawn(move || {
            let mut stream = greet(&l, &Id::random().unwrap(), major);
            assert_eq!(stream.read(&mut [0u8; 4]).unwrap(), 0);
        });
        let res = client.perform(
            Action::Cycle {
                window: "a".to_owned().try_into().unwrap(),
                direction: Direction::Next,
            },
            &Control::default(),
        );
        assert_eq!(
            res,
            Err(if major == 0 {
                Error::Incompatible
            } else {
                Error::Unsupported
            })
        );
        job.join().unwrap();
    }
}

#[test]
fn accepted_is_not_completion_and_replay_preserves_request_and_deadline() {
    let (_dir, client, l) = fixture();
    let job = thread::spawn(move || {
        let sid = Id::random().unwrap();
        let mut prev = None;
        for i in 0..2 {
            let mut conn = greet(&l, &sid, 1);
            let Frame::Request {
                session,
                request,
                action,
                deadline_ms,
            } = recv(&mut conn)
            else {
                panic!()
            };
            assert_eq!(session, sid);
            assert_eq!(action, locate());
            if let Some(old) = prev {
                assert_eq!((request.clone(), deadline_ms), old)
            }
            prev = Some((request.clone(), deadline_ms));
            if i == 0 {
                send(&mut conn, reply(&sid, &request, Status::Accepted));
            } else {
                send(&mut conn, reply(&sid, &request, Status::Existing));
            }
        }
        drop(greet(&l, &Id::random().unwrap(), 1))
    });
    let c = Control::default();
    let mut conn = client.connect(&c).unwrap();
    let t = conn.ticket(locate(), Duration::from_secs(1)).unwrap();
    let mut accepted = false;
    let result = conn.execute(&t, &c, || accepted = true);
    assert!(accepted);
    assert_eq!(result, Err(Error::Disconnected));
    let mut conn = client.connect(&c).unwrap();
    assert_eq!(
        conn.execute(&t, &c, || {}).unwrap().status,
        Status::Existing
    );
    let mut changed = client.connect(&c).unwrap();
    assert_eq!(changed.execute(&t, &c, || {}), Err(Error::Changed));
    job.join().unwrap()
}
#[test]
fn timeouts_and_cancellation_invalidate_the_stream_and_send_cancel() {
    for cancelled in [true, false] {
        let (_dir, client, l) = fixture();
        let job = thread::spawn(move || {
            let sid = Id::random().unwrap();
            let mut conn = greet(&l, &sid, 1);
            let Frame::Request { request, .. } = recv(&mut conn) else {
                panic!()
            };
            send(&mut conn, reply(&sid, &request, Status::Accepted));
            let Frame::Cancel {
                session,
                request: id,
            } = recv(&mut conn)
            else {
                panic!()
            };
            assert_eq!(session, sid);
            assert_eq!(request, id);
            let data = serde_json::to_vec(&reply(&sid, &request, Status::Completed)).unwrap();
            let _ = conn.write_all(&(data.len() as u32).to_be_bytes());
            let _ = conn.write_all(&data);
        });
        let c = Control::default();
        let mut conn = client.connect(&c).unwrap();
        let t = conn
            .ticket(
                locate(),
                Duration::from_millis(if cancelled { 1000 } else { 110 }),
            )
            .unwrap();
        let start = Instant::now();
        let result = conn.execute(&t, &c, || {
            if cancelled {
                c.cancel()
            }
        });
        assert_eq!(
            result,
            Err(if cancelled {
                Error::Cancelled
            } else {
                Error::Timeout
            })
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            conn.execute(&t, &Control::default(), || {}),
            Err(Error::Disconnected)
        );
        job.join().unwrap()
    }
}
#[test]
fn wrong_request_oversized_length_and_session_change_are_rejected() {
    for mode in 0..3 {
        let (_dir, client, l) = fixture();
        let job = thread::spawn(move || {
            let sid = Id::random().unwrap();
            let mut conn = greet(&l, &sid, 1);
            let Frame::Request { request, .. } = recv(&mut conn) else {
                panic!()
            };
            let other = Id::random().unwrap();
            match mode {
                0 => send(&mut conn, reply(&sid, &other, Status::Completed)),
                1 => send(&mut conn, reply(&other, &request, Status::Completed)),
                _ => conn.write_all(&u32::MAX.to_be_bytes()).unwrap(),
            }
        });
        let result = client.perform(locate(), &Control::default());
        assert_eq!(
            result,
            Err(if mode == 2 {
                Error::Protocol
            } else {
                Error::Changed
            })
        );
        job.join().unwrap();
    }
}

#[test]
fn in_memory_workspace_keeps_only_the_state_that_survives_a_restart() {
    use sky_harbor::{
        fs_ops::EntryId,
        navigation::{Selected, View},
    };

    let dir = TempDir::new().unwrap();
    let mut browser = Browser::default();
    let current = browser.new_window(Place::Home);
    let here = Place::folder(dir.path());
    let tab = browser.tab_mut(current).unwrap();
    tab.visit(here.clone());
    tab.view = View::Icons;
    tab.show_hidden = true;
    tab.query = "temporary".into();
    let selected = dir.path().join("selected.txt");
    fs::write(&selected, b"sample").unwrap();
    let identity = EntryId::read(&selected).unwrap();
    tab.selected.insert(selected, Selected::File(identity));
    let closed = browser.new_tab(current.window, Place::Trash).unwrap();
    assert!(
        browser
            .window_mut(current.window)
            .unwrap()
            .pane_mut()
            .close(closed.tab)
    );

    let mut snapshot = Snapshot::capture(&browser).unwrap();
    let path = dir.path().join("workspace.json");
    snapshot.persist(&path).unwrap();
    let mut from_disk = Snapshot::load(&path).unwrap().unwrap();
    assert_eq!(snapshot.id, from_disk.id);
    for b in [&mut snapshot.browser, &mut from_disk.browser] {
        assert_eq!(
            serde_json::to_vec(&*b).unwrap(),
            serde_json::to_vec(&browser).unwrap()
        );
        let pane = b.window_mut(current.window).unwrap().pane_mut();
        let saved = pane.tab();
        assert_eq!(saved.place, here);
        assert_eq!(saved.view, View::Icons);
        assert!(saved.show_hidden);
        assert!(saved.selected.is_empty());
        assert!(saved.query.is_empty());
        assert!(!saved.can_back());
        assert!(!pane.reopen());
    }
    let live = browser.window_mut(current.window).unwrap().pane_mut();
    assert_eq!(live.tab().selected.len(), 1);
    assert_eq!(live.tab().query, "temporary");
    assert!(live.tab().can_back());
    assert!(live.reopen());
}

#[test]
fn restore_checks_all_keys_before_loading_and_never_resurrects_closed_or_offline_cards() {
    let mut b = Browser::default();
    let a = b.new_window(Place::folder("/materials")).window;
    let hidden = b.new_window(Place::folder("/download")).window;
    let offline = b
        .new_window(Place::Directory {
            path: "/mnt/usb".into(),
            volume: Some(VolumeRef {
                uuid: "abc".into(),
                root: "/mnt/usb".into(),
            }),
        })
        .window;
    let snapshot = Snapshot::capture(b).unwrap();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("workspace.json");
    snapshot.persist(&path).unwrap();
    let loaded = Snapshot::load(&path).unwrap().unwrap();
    assert_eq!(loaded.id, snapshot.id);
    fs::write(&path, b"damaged").unwrap();
    assert!(snapshot.persist(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"damaged");
    let inv = Inventory::default();
    let Action::Restore { cards, .. } = loaded.restore_action(&inv) else {
        panic!()
    };
    assert!(!cards[2].online);
    let session = Id::random().unwrap();
    let mut restore = Restore::new(loaded, session.clone());
    let result = |card, state| CardResult { card, state };
    let mut reply = Outcome {
        status: Status::Partial,
        cards: vec![
            result(a, State::Visible),
            result(hidden, State::Hidden),
            result(offline, State::Visible),
            result(999, State::Visible),
        ],
    };
    assert!(restore.update(&session, &reply, &inv).is_err());
    reply.cards.pop();
    assert!(
        restore
            .update(&Id::random().unwrap(), &reply, &inv)
            .is_err()
    );
    let staged = restore.stage_update(&session, &reply).unwrap();
    assert!(staged.needs_mount_check(&restore, &inv));
    let changes = staged.finish(&mut restore, &inv).unwrap();
    assert_eq!(changes.open.len(), 1);
    assert_eq!(changes.open[0].id, a);
    assert_eq!(changes.offline, vec![offline]);
    // Neither a repeated visibility report for a loaded card nor an
    // unchanged offline card should rescan the device list every poll.
    let repeated = restore.stage_update(&session, &reply).unwrap();
    assert!(!repeated.needs_mount_check(&restore, &inv));
    assert!(repeated.finish(&mut restore, &inv).unwrap().open.is_empty());
    restore.closed(a);
    reply.cards[1].state = State::Visible;
    let next = restore.stage_update(&session, &reply).unwrap();
    assert!(next.needs_mount_check(&restore, &inv));
    let changes = next.finish(&mut restore, &inv).unwrap();
    assert_eq!(changes.open.len(), 1);
    assert_eq!(changes.open[0].id, hidden);
}

#[test]
fn empty_partial_never_completes_a_window_action() {
    let (_dir, client, listener) = fixture();
    let peer = thread::spawn(move || {
        let session = Id::random().unwrap();
        let mut conn = greet(&listener, &session, 1);
        let Frame::Request { request, .. } = recv(&mut conn) else {
            panic!()
        };
        send(&mut conn, reply(&session, &request, Status::Partial));
    });
    assert_eq!(
        client.perform(locate(), &Control::default()),
        Err(Error::Protocol)
    );
    peer.join().unwrap();
}

#[test]
fn only_restore_and_pending_may_deliver_card_changes() {
    let snapshot = Id::random().unwrap();
    let window: Handle = "test-handle".to_owned().try_into().unwrap();
    let queries = [
        Action::Restore {
            snapshot: snapshot.clone(),
            cards: vec![SavedCard {
                card: 1,
                online: true,
            }],
        },
        Action::Pending {
            snapshot: snapshot.clone(),
        },
    ];
    let writes = [
        Action::Save {
            snapshot: snapshot.clone(),
            cards: vec![LiveCard {
                card: 1,
                window: window.clone(),
            }],
        },
        Action::Attach {
            snapshot: snapshot.clone(),
            card: 1,
            window,
        },
        Action::Availability {
            snapshot,
            card: 1,
            online: false,
        },
    ];
    for status in [
        Status::Completed,
        Status::Existing,
        Status::Partial,
        Status::Denied,
    ] {
        for action in queries.iter().chain(&writes) {
            let (_dir, client, listener) = fixture();
            let peer = thread::spawn(move || {
                let session = Id::random().unwrap();
                let mut conn = greet(&listener, &session, 1);
                let Frame::Request { request, .. } = recv(&mut conn) else {
                    panic!()
                };
                send(
                    &mut conn,
                    Frame::Reply {
                        session,
                        request,
                        status,
                        cards: vec![CardResult {
                            card: 1,
                            state: State::Offline,
                        }],
                    },
                );
            });
            let result = client.perform(action.clone(), &Control::default());
            peer.join().unwrap();
            if queries.contains(action) && status != Status::Denied {
                assert_eq!(result.unwrap().status, status);
            } else {
                assert_eq!(result, Err(Error::Protocol), "{action:?} {status:?}");
            }
        }
    }
}

#[test]
fn retiring_a_saved_card_never_reopens_it_or_applies_to_a_new_snapshot() {
    let mut b = Browser::default();
    let a = b.new_window(Place::Home).window;
    let b_id = b.new_window(Place::Trash).window;
    let third = b.new_window(Place::Home).window;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("workspace.json");
    let snapshot = Snapshot::capture(&b).unwrap();
    snapshot.persist(&path).unwrap();
    thread::scope(|scope| {
        for card in [a, b_id] {
            let path = &path;
            let id = &snapshot.id;
            scope.spawn(move || Snapshot::retire_saved(path, id, card).unwrap());
        }
    });
    let saved = Snapshot::load(&path).unwrap().unwrap();
    assert!(saved.has_cards());
    assert!(snapshot.persist(&path).is_err());
    let inv = Inventory::default();
    let Action::Restore { cards, .. } = saved.restore_action(&inv) else {
        panic!()
    };
    assert_eq!(
        cards,
        vec![SavedCard {
            card: third,
            online: true
        }]
    );
    let session = Id::random().unwrap();
    let mut restore = Restore::new(saved, session.clone());
    assert!(restore.reuse_live(a).is_err());
    let out = Outcome {
        status: Status::Completed,
        cards: vec![CardResult {
            card: a,
            state: State::Visible,
        }],
    };
    assert!(restore.begin(&session, &out, &inv).is_err());
    assert!(
        restore
            .update(&session, &out, &inv)
            .unwrap()
            .open
            .is_empty()
    );
    Snapshot::retire_saved(&path, &snapshot.id, third).unwrap();
    assert!(!Snapshot::load(&path).unwrap().unwrap().has_cards());
    let fresh = Snapshot::capture(b).unwrap();
    fresh.persist(&path).unwrap();
    Snapshot::retire_saved(&path, &snapshot.id, a).unwrap();
    assert_eq!(
        Snapshot::load(&path).unwrap().unwrap().restore_action(&inv),
        fresh.restore_action(&inv)
    );
}

#[test]
fn initial_restore_is_complete_or_explicitly_partial_and_reserves_hidden_ids() {
    let mut b = Browser::default();
    let a = b.new_window(Place::folder("/unread")).window;
    let hidden = b.new_window(Place::folder("/not_yet")).window;
    let missing = b.new_window(Place::folder("/missing")).window;
    let s = Snapshot::capture(b).unwrap();
    let mut preferences = Browser::default();
    preferences.mirror_locate = true;
    let mut shell = s.shell(&preferences);
    assert!(shell.windows.is_empty() && shell.mirror_locate);
    assert!(shell.new_window(Place::Home).window > missing);
    let session = Id::random().unwrap();
    let inv = Inventory::default();
    let mut plan = Restore::new(s, session.clone());
    plan.reuse_live(a).unwrap();
    let mut out = Outcome {
        status: Status::Completed,
        cards: vec![
            CardResult {
                card: a,
                state: State::Visible,
            },
            CardResult {
                card: hidden,
                state: State::Hidden,
            },
        ],
    };
    assert!(plan.begin(&session, &out, &inv).is_err());
    out.status = Status::Partial;
    let delta = plan.begin(&session, &out, &inv).unwrap();
    assert_eq!(delta.missing, vec![missing]);
    assert!(delta.open.is_empty() && plan.expects_updates() && plan.is_live(a));
    assert!(plan.begin(&session, &out, &inv).is_err());
    out.status = Status::Completed;
    out.cards[1].state = State::Visible;
    let changes = plan.update(&session, &out, &inv).unwrap();
    assert_eq!(changes.open.len(), 1);
    shell.windows.extend(changes.open);
    shell.validate().unwrap();
    assert!(!plan.expects_updates());
    assert!(plan.has_unloaded());
    assert!(plan.update(&session, &out, &inv).unwrap().open.is_empty());
    out.cards[1].state = State::Closed;
    assert_eq!(
        plan.update(&session, &out, &inv).unwrap().close,
        vec![hidden]
    );
    out.cards[1].state = State::Visible;
    assert!(plan.update(&session, &out, &inv).unwrap().open.is_empty());
    assert!(plan.has_unloaded());
    plan.closed(missing);
    assert!(!plan.has_unloaded());
}

#[test]
fn missing_cards_are_protected_without_polling_until_they_open_or_close() {
    let mut b = Browser::default();
    let a = b.new_window(Place::Home).window;
    let z = b.new_window(Place::Trash).window;
    let s = Snapshot::capture(b).unwrap();
    let inv = Inventory::default();
    let session = Id::random().unwrap();
    for explicit in [true, false] {
        let mut plan = Restore::new(s.clone(), session.clone());
        let mut out = Outcome {
            status: Status::Partial,
            cards: vec![CardResult {
                card: a,
                state: State::Visible,
            }],
        };
        if explicit {
            out.cards.push(CardResult {
                card: z,
                state: State::Missing,
            });
        }
        let delta = plan.begin(&session, &out, &inv).unwrap();
        assert_eq!(delta.missing, [z]);
        assert_eq!(delta.open[0].id, a);
        assert!(!plan.expects_updates());
        assert!(plan.has_unloaded());
        out.status = Status::Completed;
        out.cards = vec![CardResult {
            card: z,
            state: State::Visible,
        }];
        assert_eq!(plan.update(&session, &out, &inv).unwrap().open[0].id, z);
        assert!(!plan.has_unloaded());
        assert!(!plan.expects_updates());
    }
}

#[test]
fn a_failed_pending_request_does_not_retire_hidden_cards() {
    let mut b = Browser::default();
    let z = b.new_window(Place::Trash).window;
    let inv = Inventory::default();
    let session = Id::random().unwrap();
    let mut plan = Restore::new(Snapshot::capture(b).unwrap(), session.clone());
    let mut out = Outcome {
        status: Status::Completed,
        cards: vec![CardResult {
            card: z,
            state: State::Hidden,
        }],
    };
    plan.begin(&session, &out, &inv).unwrap();
    assert!(plan.has_unloaded() && plan.expects_updates());
    out.status = Status::Unavailable;
    out.cards[0].state = State::Closed;
    assert!(plan.update(&session, &out, &inv).is_err());
    assert!(plan.has_unloaded());
    out.status = Status::Completed;
    assert_eq!(plan.update(&session, &out, &inv).unwrap().close, [z]);
    assert!(!plan.has_unloaded());
}

#[test]
fn mixed_reply_retires_only_validated_closes_before_the_mount_check() {
    let mut browser = Browser::default();
    let closed = browser.new_window(Place::folder("/first")).window;
    let visible = browser.new_window(Place::folder("/next")).window;
    let snapshot = Snapshot::capture(browser).unwrap();
    let session = Id::random().unwrap();
    let inv = Inventory::default();
    let reply = Outcome {
        status: Status::Completed,
        cards: vec![
            CardResult {
                card: closed,
                state: State::Closed,
            },
            CardResult {
                card: visible,
                state: State::Visible,
            },
        ],
    };
    for first in [true, false] {
        for wait in ["successful", "failed", "closed_during_wait"] {
            let mut plan = Restore::new(snapshot.clone(), session.clone());
            let mut invalid = reply.clone();
            invalid.cards.push(invalid.cards[0].clone());
            assert!(plan.stage_update(&session, &invalid).is_err());
            assert!(plan.stage_begin(&session, &invalid).is_err());
            invalid.cards.truncate(1);
            assert!(plan.stage_begin(&session, &invalid).is_err());
            assert_eq!(plan.availability(&inv).len(), 2);
            let staged = if first {
                plan.stage_begin(&session, &reply)
            } else {
                plan.stage_update(&session, &reply)
            }
            .unwrap();
            assert_eq!(staged.retired(), [closed]);
            assert!(staged.needs_mount_check(&plan, &inv));
            assert!(!plan.is_live(visible) && plan.has_unloaded());
            assert!(matches!(&plan.availability(&inv)[..],
                [Action::Availability { card, .. }] if *card == visible));
            if wait == "failed" {
                drop(staged);
                assert!(!plan.is_live(visible) && plan.has_unloaded());
                assert_eq!(plan.availability(&inv).len(), 1);
                continue;
            }
            if wait == "closed_during_wait" {
                plan.closed(visible);
            }
            let changes = staged.finish(&mut plan, &inv).unwrap();
            assert_eq!(changes.close, [closed]);
            assert_eq!(changes.open.len(), usize::from(wait == "successful"));
            assert!(!plan.is_live(closed) && !plan.has_unloaded());
        }
    }
}
