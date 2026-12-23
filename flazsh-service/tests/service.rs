use flazsh_history::{Event, EventKind};
use flazsh_service::{Error, Mode, Request, Response, Service};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(1);
struct Database(PathBuf);
impl Database {
    fn new() -> Self {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory.join(format!(
            "service-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
    fn start(&self, mode: Mode) -> Service {
        let (service, ready) = Service::start(self.0.clone(), mode).unwrap();
        assert!(matches!(
            ready.blocking_recv().unwrap().unwrap(),
            Response::Ready
        ));
        service
    }
}
// The SQLite connection/lane closes asynchronously when all service handles drop;
// unique test paths prevent cross-test reuse without racing a cleanup writer.
fn call(service: &Service, request: Request) -> Result<Response, Error> {
    service.try_request(request)?.blocking_recv().unwrap()
}
fn begin(sequence: u64, command: &[u8]) -> Event {
    Event {
        session: "stable-session".into(),
        sequence,
        kind: EventKind::Begin {
            command: command.to_vec(),
            host: b"fixture-host".to_vec(),
            directory: b"/fixture/project".to_vec(),
            started: 1_000_000 + sequence as i64 * 1000,
        },
    }
}

#[test]
fn mixed_write_burst_keeps_query_lane_fifo_resume_and_error_isolation_correct() {
    use flazsh_history::feedback::{Episode, Impression};
    use flazsh_service::UtilityEvent;
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let mut durable = Vec::new();
    let mut counts = Vec::new();
    let mut suggestions = Vec::new();
    let mut resumes = Vec::new();
    for index in 0..32 {
        let session = format!("mixed-{index}");
        let mut first = begin(1, format!("mixed command {index}").as_bytes());
        first.session = session.clone();
        let end = Event {
            session: session.clone(),
            sequence: 2,
            kind: EventKind::End {
                begin_sequence: 1,
                exit_status: index % 2,
                finished: 1_002_000,
            },
        };
        durable.push((
            service.try_request(Request::Commit(vec![first])).unwrap(),
            session.clone(),
            1,
        ));
        counts.push(
            service
                .try_request(Request::RecordUtility {
                    session: session.clone(),
                    event_id: 1,
                    event: UtilityEvent::EligibleCommand,
                })
                .unwrap(),
        );
        suggestions.push(
            service
                .try_request(Request::Suggest {
                    context: None,
                    prefix: b"mixed ".to_vec(),
                })
                .unwrap(),
        );
        durable.push((
            service.try_request(Request::Commit(vec![end])).unwrap(),
            session.clone(),
            2,
        ));
        let mut episode = Episode::shown(Impression {
            episode_id: 1,
            candidate_id: 1,
            policy_version: 2,
            catalog_generation: 1,
            context_generation: 0,
            prefix_chars: 4,
            candidate_chars: 12,
            shown_at_ms: 1,
        })
        .unwrap();
        episode.accept(8);
        counts.push(
            service
                .try_request(Request::RecordUtility {
                    session: session.clone(),
                    event_id: 2,
                    event: UtilityEvent::Episode(episode.finish(Some(1), 8)),
                })
                .unwrap(),
        );
        resumes.push(service.try_request(Request::Resume { session }).unwrap());
    }
    let malformed = service
        .try_request(Request::Commit(vec![begin(1, b"")]))
        .unwrap();
    let mut following = begin(1, b"after malformed caller");
    following.session = "following".into();
    let following = service
        .try_request(Request::Commit(vec![following]))
        .unwrap();
    for (reply, session, minimum) in durable {
        let Response::Durable(marks) = reply.blocking_recv().unwrap().unwrap() else {
            panic!("missing durable receipt")
        };
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].session, session);
        assert!(marks[0].sequence >= minimum && marks[0].sequence <= 2);
    }
    for reply in counts {
        assert!(matches!(
            reply.blocking_recv().unwrap().unwrap(),
            Response::UtilityRecorded
        ));
    }
    for reply in suggestions {
        assert!(matches!(
            reply.blocking_recv().unwrap().unwrap(),
            Response::Suggestion(_)
        ));
    }
    for reply in resumes {
        assert!(
            matches!(reply.blocking_recv().unwrap().unwrap(),Response::Resumed(watermark) if watermark.sequence==2)
        );
    }
    assert!(malformed.blocking_recv().unwrap().is_err());
    assert!(matches!(
        following.blocking_recv().unwrap().unwrap(),
        Response::Durable(_)
    ));
    let Response::Metrics(metrics) = call(&service, Request::Metrics).unwrap() else {
        panic!("missing utility totals")
    };
    assert_eq!(metrics.eligible_commands, 32);
    assert_eq!(metrics.shown_episodes, 32);
    assert_eq!(metrics.estimated_saved_keys, 224);
    let history = flazsh_history::History::open_readonly(&database.0).unwrap();
    assert_eq!(history.commands().unwrap().len(), 33);
    for index in 0..32 {
        assert_eq!(history.watermark(&format!("mixed-{index}")).unwrap(), 2);
    }
}

fn catalog_generation(service: &Service) -> u64 {
    let Response::Search { token, page } = call(
        service,
        Request::SearchOpen {
            query: Vec::new(),
            limit: 1,
        },
    )
    .unwrap() else {
        panic!("missing catalog generation")
    };
    let generation = page.generation;
    call(service, Request::SearchClose { token }).unwrap();
    generation
}

#[test]
fn unchanged_watch_refresh_reuses_generation_and_context_while_manual_refresh_forces() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let token = 77;
    call(
        &service,
        Request::PrepareContext {
            token,
            directory: b"/fixture".to_vec(),
        },
    )
    .unwrap();
    let mut verified = false;
    // The production contract deliberately uses exact seconds. Retry only a
    // sample crossing a clock boundary; never weaken the aging assertion.
    for _ in 0..5 {
        let second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        call(&service, Request::Refresh).unwrap();
        let before = catalog_generation(&service);
        let Response::ContextReady {
            generation: context_before,
            ..
        } = call(
            &service,
            Request::PrepareContext {
                token,
                directory: b"/fixture".to_vec(),
            },
        )
        .unwrap()
        else {
            panic!("missing context")
        };
        call(&service, Request::RefreshIfChanged).unwrap();
        let after = catalog_generation(&service);
        let Response::ContextReady {
            generation: context_after,
            ..
        } = call(
            &service,
            Request::PrepareContext {
                token,
                directory: b"/fixture".to_vec(),
            },
        )
        .unwrap()
        else {
            panic!("missing context")
        };
        if std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            != second
        {
            continue;
        }
        assert_eq!(
            before, after,
            "unchanged watch hints must not rebuild index/catalog"
        );
        assert_eq!(
            context_before, context_after,
            "unchanged watch hints must not allocate context overlays"
        );
        call(&service, Request::Refresh).unwrap();
        assert!(
            catalog_generation(&service) > after,
            "manual refresh must remain forced"
        );
        verified = true;
        break;
    }
    assert!(
        verified,
        "need one same-second sample to check exact aging semantics"
    );
}

#[test]
fn failed_watch_rebuild_never_grants_freshness_or_context_only_generation_credit() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let initial = catalog_generation(&service);
    let external = rusqlite::Connection::open(&database.0).unwrap();
    external
        .execute_batch("ALTER TABLE history RENAME TO held_history")
        .unwrap();
    assert!(call(&service, Request::Refresh).is_err());
    assert!(
        call(&service, Request::RefreshIfChanged).is_err(),
        "failed build must remain unknown even at the same data_version"
    );
    assert!(call(
        &service,
        Request::PrepareContextRich {
            token: 1,
            context: flazsh_service::Context {
                directory: b"/fixture".to_vec(),
                project_type: Some("fixture".into()),
                ..Default::default()
            }
        }
    )
    .is_err());
    assert_eq!(
        catalog_generation(&service),
        initial,
        "context-only work after failed catalog work cannot publish an unbuilt generation"
    );
    external
        .execute_batch("ALTER TABLE held_history RENAME TO history")
        .unwrap();
    call(&service, Request::RefreshIfChanged).unwrap();
    assert!(catalog_generation(&service) > initial);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        * 1000;
    let mut external_event = begin(1, b"external refresh command");
    if let EventKind::Begin { started, .. } = &mut external_event.kind {
        *started = at;
    }
    let mut writer = flazsh_history::History::open(&database.0).unwrap();
    writer.commit(&[external_event]).unwrap();
    call(&service, Request::RefreshIfChanged).unwrap();
    let Response::Suggestion(Some(suggestion)) = call(
        &service,
        Request::Suggest {
            context: None,
            prefix: b"external ".to_vec(),
        },
    )
    .unwrap() else {
        panic!("external commit not reflected in catalog")
    };
    assert_eq!(suggestion.text.as_ref(), b"external refresh command");
    let mut native = begin(2, b"native refresh command");
    if let EventKind::Begin { started, .. } = &mut native.kind {
        *started = at;
    }
    call(&service, Request::Commit(vec![native])).unwrap();
    call(&service, Request::RefreshIfChanged).unwrap();
    let Response::Suggestion(Some(suggestion)) = call(
        &service,
        Request::Suggest {
            context: None,
            prefix: b"native ".to_vec(),
        },
    )
    .unwrap() else {
        panic!("native commit not reflected in catalog")
    };
    assert_eq!(suggestion.text.as_ref(), b"native refresh command");
}
#[test]
fn durable_replay_resume_and_readonly_detail() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let event = begin(1, b"printf 'full command' && pwd");
    for _ in 0..3 {
        let Response::Durable(receipts) =
            call(&service, Request::Commit(vec![event.clone()])).unwrap()
        else {
            panic!()
        };
        assert_eq!(receipts[0].sequence, 1);
    }
    let Response::Resumed(watermark) = call(
        &service,
        Request::Resume {
            session: "stable-session".into(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(watermark.sequence, 1);
    let readonly = database.start(Mode::ReadOnly);
    let Response::Detail(rows) = call(
        &readonly,
        Request::Occurrences {
            command: b"printf 'full command' && pwd".to_vec(),
            offset: 0,
            limit: 1000,
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    assert_eq!(rows[0].directory, b"/fixture/project");
    let Response::Detail(detail) = call(&readonly, Request::Detail { history_id: id }).unwrap()
    else {
        panic!()
    };
    assert_eq!(detail, rows);
    assert!(matches!(
        call(&readonly, Request::Commit(vec![begin(2, b"forbidden")])),
        Err(Error::ReadOnly)
    ));
    // The only candidate, /fixture/project, is not a directory on this host: no jump.
    let Response::Jump(path) = call(
        &readonly,
        Request::Jump {
            query: b"proj".to_vec(),
            now: 2000,
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(path, None);
}
#[test]
fn frozen_pages_keep_original_commands_after_refresh() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    call(
        &service,
        Request::Commit(vec![
            begin(1, b"cmd first"),
            begin(2, b"cmd second"),
            begin(3, b"cmd /tmp/one-off && full-chain"),
        ]),
    )
    .unwrap();
    call(&service, Request::Refresh).unwrap();
    let Response::Search { token, page } = call(
        &service,
        Request::SearchOpen {
            query: b"cmd".to_vec(),
            limit: 1,
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(page.commands[0].as_ref(), b"cmd /tmp/one-off && full-chain");
    let generation = page.generation;
    call(&service, Request::Commit(vec![begin(4, b"cmd latest")])).unwrap();
    call(&service, Request::Refresh).unwrap();
    let Response::Search { page, .. } =
        call(&service, Request::SearchPage { token, limit: 20 }).unwrap()
    else {
        panic!()
    };
    assert_eq!(page.generation, generation);
    assert_eq!(
        page.commands
            .iter()
            .map(|text| text.as_ref())
            .collect::<Vec<_>>(),
        vec![b"cmd second".as_slice(), b"cmd first"]
    );
    let Response::Search { page, .. } = call(
        &service,
        Request::SearchOpen {
            query: b"cmd".to_vec(),
            limit: 20,
        },
    )
    .unwrap() else {
        panic!()
    };
    assert!(page.generation > generation);
    assert_eq!(page.commands[0].as_ref(), b"cmd latest");
}
#[test]
fn bounded_context_and_search_sessions() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    for token in 0..1025 {
        call(
            &service,
            Request::PrepareContext {
                token,
                directory: b"/fixture".to_vec(),
            },
        )
        .unwrap();
    }
    // An evicted or unknown context never errors: EDIT is total.
    assert!(matches!(
        call(
            &service,
            Request::Suggest {
                context: Some(0),
                prefix: b"cmd".to_vec()
            }
        ),
        Ok(Response::Suggestion(_))
    ));
    for _ in 0..32 {
        call(
            &service,
            Request::SearchOpen {
                query: vec![],
                limit: 20,
            },
        )
        .unwrap();
    }
    assert!(matches!(
        call(
            &service,
            Request::SearchOpen {
                query: vec![],
                limit: 20
            }
        ),
        Err(Error::Busy)
    ));
    assert!(matches!(
        service.try_request(Request::Suggest {
            context: None,
            prefix: vec![b'x'; 513]
        }),
        Err(Error::Invalid(_))
    ));
}
#[test]
fn readonly_legacy_database_does_not_migrate() {
    let database = Database::new();
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    connection.execute_batch("CREATE TABLE commands(id INTEGER PRIMARY KEY,argv TEXT); CREATE TABLE places(id INTEGER PRIMARY KEY,host TEXT,dir TEXT); CREATE TABLE history(id INTEGER PRIMARY KEY,session INT,command_id INT,place_id INT,exit_status INT,start_time INT,duration INT); INSERT INTO commands VALUES(1,'legacy command'); INSERT INTO places VALUES(1,'host','/legacy'); INSERT INTO history VALUES(1,7,1,1,0,1000,2);").unwrap();
    drop(connection);
    let before = std::fs::read(&database.0).unwrap();
    let service = database.start(Mode::ReadOnly);
    let Response::Resumed(watermark) = call(
        &service,
        Request::Resume {
            session: "not-migrated".into(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(watermark.sequence, 0);
    let Response::Detail(rows) = call(&service, Request::Detail { history_id: 1 }).unwrap() else {
        panic!()
    };
    assert_eq!(rows[0].command, b"legacy command");
    assert_eq!(std::fs::read(&database.0).unwrap(), before);
    let connection = rusqlite::Connection::open_with_flags(
        &database.0,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'flazsh_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn contextual_literal_suggestions_and_replay_keep_scores_stable() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        * 1000;
    let events: Vec<_> = (1..=20)
        .map(|sequence| {
            let mut event = begin(sequence, b"git status --short");
            if let EventKind::Begin { started, .. } = &mut event.kind {
                *started = timestamp;
            }
            event
        })
        .collect();
    call(&service, Request::Commit(events.clone())).unwrap();
    call(&service, Request::Refresh).unwrap();
    call(
        &service,
        Request::PrepareContext {
            token: 10,
            directory: b"/fixture/project".to_vec(),
        },
    )
    .unwrap();
    let Response::Suggestion(Some(before)) = call(
        &service,
        Request::Suggest {
            context: Some(10),
            prefix: b"git st".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(before.text.as_ref(), b"git status --short");
    call(&service, Request::Commit(events)).unwrap();
    call(&service, Request::Refresh).unwrap();
    call(
        &service,
        Request::PrepareContext {
            token: 10,
            directory: b"/fixture/project".to_vec(),
        },
    )
    .unwrap();
    let Response::Suggestion(Some(after)) = call(
        &service,
        Request::Suggest {
            context: Some(10),
            prefix: b"git st".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert!(
        (after.score - before.score).abs() < 0.0001,
        "replays must not inflate usage"
    );
    let Response::Suggestion(no_fuzzy) = call(
        &service,
        Request::Suggest {
            context: Some(10),
            prefix: b"gts".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert!(no_fuzzy.is_none());
}

#[test]
fn context_adopts_background_generation_on_next_prepare_without_eager_reprepare() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    call(
        &service,
        Request::PrepareContext {
            token: 7,
            directory: b"/fixture/project".to_vec(),
        },
    )
    .unwrap();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        * 1000;
    let events = (1..=10)
        .map(|sequence| {
            let mut event = begin(sequence, b"cargo check --all-targets");
            if let EventKind::Begin { started, .. } = &mut event.kind {
                *started = timestamp;
            }
            event
        })
        .collect();
    call(&service, Request::Commit(events)).unwrap();
    call(&service, Request::Refresh).unwrap();
    // The refresh leaves the cached overlay alone (it stays bound and valid); the
    // next CONTEXT for the shell re-prepares lazily against the new catalog.
    assert!(matches!(
        call(
            &service,
            Request::Suggest {
                context: Some(7),
                prefix: b"cargo ch".to_vec(),
            }
        ),
        Ok(Response::Suggestion(_))
    ));
    call(
        &service,
        Request::PrepareContext {
            token: 7,
            directory: b"/fixture/project".to_vec(),
        },
    )
    .unwrap();
    let Response::Suggestion(Some(suggestion)) = call(
        &service,
        Request::Suggest {
            context: Some(7),
            prefix: b"cargo ch".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert!(suggestion.context_generation > 1);
    assert!(suggestion.catalog_generation > 1);
    assert_eq!(suggestion.text.as_ref(), b"cargo check --all-targets");
}

struct TrainingRow<'a> {
    command: &'a str,
    host: &'a str,
    directory: &'a str,
    session: i64,
    status: i32,
}
fn train(database: &Database, rows: &[TrainingRow<'_>]) {
    let _schema = flazsh_history::History::open(&database.0).unwrap();
    let mut connection = rusqlite::Connection::open(&database.0).unwrap();
    let transaction = connection.transaction().unwrap();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for (offset, row) in rows.iter().enumerate() {
        transaction
            .execute(
                "INSERT OR IGNORE INTO commands(argv) VALUES(?1)",
                [row.command],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT OR IGNORE INTO places(host,dir) VALUES(?1,?2)",
                rusqlite::params![row.host, row.directory],
            )
            .unwrap();
        transaction.execute("INSERT INTO history(session,command_id,place_id,exit_status,start_time,duration) SELECT ?1,c.id,p.id,?2,?3,1 FROM commands c,places p WHERE c.argv=?4 AND p.host=?5 AND p.dir=?6",rusqlite::params![row.session,row.status,timestamp-rows.len() as i64+offset as i64,row.command,row.host,row.directory]).unwrap();
    }
    transaction.commit().unwrap();
}
fn predict(
    service: &Service,
    token: u64,
    context: flazsh_service::Context,
    prefix: &[u8],
) -> flazsh_history::suggest::Suggestion {
    call(service, Request::PrepareContextRich { token, context }).unwrap();
    let Response::Suggestion(Some(suggestion)) = call(
        service,
        Request::Suggest {
            context: Some(token),
            prefix: prefix.to_vec(),
        },
    )
    .unwrap() else {
        panic!("expected supported literal suggestion")
    };
    suggestion
}
#[test]
fn previous_command_and_exit_status_change_supported_predictions() {
    use flazsh_service::{Context, RecentCommand};
    let database = Database::new();
    let mut rows = Vec::new();
    for session in 0..60 {
        let (previous, status, next) = match session % 3 {
            0 => ("probe", 0, "build alpha"),
            1 => ("probe", 1, "build beta"),
            _ => ("inspect", 0, "build beta"),
        };
        rows.push(TrainingRow {
            command: previous,
            status,
            session,
            host: "fixture",
            directory: "/training",
        });
        rows.push(TrainingRow {
            command: next,
            status: 0,
            session,
            host: "fixture",
            directory: "/training",
        });
    }
    train(&database, &rows);
    let service = database.start(Mode::ReadWrite);
    let context = |previous: &[u8], status| Context {
        directory: b"/unseen".to_vec(),
        recent: vec![RecentCommand {
            command: previous.to_vec(),
            exit_status: Some(status),
        }],
        ..Context::default()
    };
    assert_eq!(
        predict(&service, 1, context(b"probe", 0), b"build ")
            .text
            .as_ref(),
        b"build alpha"
    );
    assert_eq!(
        predict(&service, 1, context(b"probe", 1), b"build ")
            .text
            .as_ref(),
        b"build beta"
    );
    assert_eq!(
        predict(&service, 1, context(b"inspect", 0), b"build ")
            .text
            .as_ref(),
        b"build beta"
    );
    // Unknown older commands back off to the supported immediate predecessor.
    let mut longer = context(b"probe", 0);
    longer.recent.insert(
        0,
        RecentCommand {
            command: b"unseen older command".to_vec(),
            exit_status: Some(0),
        },
    );
    assert_eq!(
        predict(&service, 1, longer, b"build ").text.as_ref(),
        b"build alpha"
    );
}
#[test]
fn sparse_project_backs_off_and_transition_never_crosses_host_or_session() {
    use flazsh_service::{Context, RecentCommand};
    let database = Database::new();
    let mut rows = Vec::new();
    for session in 0..30 {
        rows.push(TrainingRow {
            command: "probe",
            status: 0,
            session: session * 3,
            host: "source-host",
            directory: "/outside",
        });
        rows.push(TrainingRow {
            command: "task popular",
            status: 0,
            session: session * 3 + 1,
            host: "source-host",
            directory: "/outside",
        });
        rows.push(TrainingRow {
            command: "task popular",
            status: 0,
            session: session * 3,
            host: "other-host",
            directory: "/outside",
        });
    }
    rows.push(TrainingRow {
        command: "task rare",
        status: 0,
        session: 999,
        host: "fixture",
        directory: "/project",
    });
    train(&database, &rows);
    let service = database.start(Mode::ReadWrite);
    let Response::Suggestion(Some(global)) = call(
        &service,
        Request::Suggest {
            context: None,
            prefix: b"task ".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    let no_links = Context {
        directory: b"/unseen".to_vec(),
        recent: vec![RecentCommand {
            command: b"probe".to_vec(),
            exit_status: Some(0),
        }],
        ..Context::default()
    };
    let contextual = predict(&service, 1, no_links, b"task ");
    assert_eq!(
        contextual.score, global.score,
        "unrelated host/session rows must not create transitions"
    );
    let sparse = Context {
        directory: b"/project".to_vec(),
        project_root: Some(b"/project".to_vec()),
        ..Context::default()
    };
    assert_eq!(
        predict(&service, 2, sparse, b"task ").text.as_ref(),
        b"task popular"
    );
}
#[test]
fn utility_feedback_is_replay_safe_persistent_and_cancel_is_not_dislike() {
    use flazsh_history::feedback::{Episode, Impression};
    use flazsh_service::UtilityEvent;
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let mut episode = Episode::shown(Impression {
        episode_id: 1,
        candidate_id: 42,
        policy_version: 1,
        catalog_generation: 1,
        context_generation: 1,
        prefix_chars: 2,
        candidate_chars: 10,
        shown_at_ms: 1,
    })
    .unwrap();
    episode.accept(8);
    let cancelled = episode.finish(None, 8);
    for _ in 0..3 {
        call(
            &service,
            Request::RecordUtility {
                session: "stable-feedback".into(),
                event_id: 1,
                event: UtilityEvent::EligibleCommand,
            },
        )
        .unwrap();
        call(
            &service,
            Request::RecordUtility {
                session: "stable-feedback".into(),
                event_id: 2,
                event: UtilityEvent::Episode(cancelled.clone()),
            },
        )
        .unwrap();
    }
    assert!(matches!(
        call(
            &service,
            Request::RecordUtility {
                session: "stable-feedback".into(),
                event_id: 2,
                event: UtilityEvent::EligibleCommand
            }
        ),
        Err(Error::Invalid(_))
    ));
    let readonly = database.start(Mode::ReadOnly);
    let Response::Metrics(metrics) = call(&readonly, Request::Metrics).unwrap() else {
        panic!()
    };
    assert_eq!(metrics.eligible_commands, 1);
    assert_eq!(metrics.shown_episodes, 1);
    assert_eq!(metrics.cancelled_episodes, 1);
    assert_eq!(metrics.useful_executed_accepts, 0);
    assert_eq!(metrics.estimated_saved_keys, 0);
    assert_eq!(metrics.correction_actions, 0);
    assert!(matches!(
        call(
            &readonly,
            Request::RecordUtility {
                session: "readonly".into(),
                event_id: 1,
                event: UtilityEvent::EligibleCommand
            }
        ),
        Err(Error::ReadOnly)
    ));
}

#[test]
fn project_type_uses_explicit_labels_and_context_revisions_are_distinct() {
    use flazsh_service::Context;
    let database = Database::new();
    let mut rows = Vec::new();
    for session in 0..60 {
        rows.push(TrainingRow {
            command: if session < 40 {
                "task global --run"
            } else {
                "task typed --run"
            },
            host: "fixture",
            directory: if session < 40 {
                "/unknown/rust-looking-name"
            } else {
                "/labelled"
            },
            session,
            status: 0,
        });
    }
    train(&database, &rows);
    let service = database.start(Mode::ReadWrite);
    let unknown = Context {
        directory: b"/new-project/src".to_vec(),
        project_root: Some(b"/new-project".to_vec()),
        project_type: Some("rust".into()),
        ..Context::default()
    };
    let before = predict(&service, 1, unknown.clone(), b"task typed");
    let repeated = predict(&service, 1, unknown.clone(), b"task typed");
    assert_eq!(
        before.context_generation, repeated.context_generation,
        "identical cached context must avoid repeat preparation"
    );
    let Response::Suggestion(Some(global)) = call(
        &service,
        Request::Suggest {
            context: None,
            prefix: b"task typed".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(
        before.score, global.score,
        "directory names do not imply a language"
    );
    call(
        &service,
        Request::PrepareContextRich {
            token: 2,
            context: Context {
                directory: b"/labelled".to_vec(),
                project_root: Some(b"/labelled".to_vec()),
                project_type: Some("rust".into()),
                ..Context::default()
            },
        },
    )
    .unwrap();
    let after = predict(&service, 1, unknown.clone(), b"task typed");
    assert!(
        after.score > before.score,
        "explicitly labelled historical project contributes type evidence"
    );
    assert!(after.context_generation > before.context_generation);
    assert_eq!(
        after.catalog_generation, before.catalog_generation,
        "label-only updates reuse the global catalog"
    );
    let boundary = Context {
        directory: b"/labelled-extra".to_vec(),
        project_root: Some(b"/labelled".to_vec()),
        ..Context::default()
    };
    assert!(matches!(
        service.try_request(Request::PrepareContextRich {
            token: 3,
            context: boundary
        }),
        Err(Error::Invalid(_))
    ));
    let readonly = database.start(Mode::ReadOnly);
    let persisted = predict(&readonly, 1, unknown, b"task typed");
    assert!(
        // Recency is time-dependent and weighted 14x, so a restart seconds later moves the
        // score by about 1e-4 per second; the label evidence it must keep is far larger.
        (persisted.score - after.score).abs() < 0.01,
        "explicit labels survive service restart"
    );
}

#[test]
fn scoped_indexes_isolate_directory() {
    use flazsh_service::SearchScope;
    let database = Database::new();
    train(
        &database,
        &[
            TrainingRow {
                command: "only host a",
                host: "host-a",
                directory: "/one",
                session: 1,
                status: 0,
            },
            TrainingRow {
                command: "only host b",
                host: "host-b",
                directory: "/two",
                session: 1,
                status: 0,
            },
            TrainingRow {
                command: "different session",
                host: "host-a",
                directory: "/one",
                session: 2,
                status: 0,
            },
        ],
    );
    let service = database.start(Mode::ReadOnly);
    call(
        &service,
        Request::PrepareSearchScope {
            token: 51,
            scope: SearchScope::Directory(b"/one".to_vec()),
        },
    )
    .unwrap();
    let Response::Search { page, .. } = call(
        &service,
        Request::SearchScopedOpen {
            scope_token: 51,
            query: vec![],
            limit: 20,
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(page.commands.len(), 2);
    assert!(!page
        .commands
        .iter()
        .any(|command| command.as_ref() == b"only host b"));
}
#[test]
fn prepared_scope_is_patched_by_external_writes_not_rebuilt_or_stale() {
    use flazsh_service::SearchScope;
    let database = Database::new();
    let row = |command, directory| TrainingRow {
        command,
        host: "host-a",
        directory,
        session: 1,
        status: 0,
    };
    train(
        &database,
        &[row("alpha one", "/one"), row("beta two", "/two")],
    );
    let service = database.start(Mode::ReadOnly);
    let search = |token: u64, query: &[u8]| -> Vec<Vec<u8>> {
        let Response::Search { page, .. } = call(
            &service,
            Request::SearchScopedOpen {
                scope_token: token,
                query: query.to_vec(),
                limit: 20,
            },
        )
        .unwrap() else {
            panic!()
        };
        page.commands
            .iter()
            .map(|command| command.to_vec())
            .collect()
    };
    let prepare = |token| {
        call(
            &service,
            Request::PrepareSearchScope {
                token,
                scope: SearchScope::Directory(b"/one".to_vec()),
            },
        )
        .unwrap()
    };
    let Response::ScopeReady {
        generation: first, ..
    } = prepare(60)
    else {
        panic!()
    };
    assert_eq!(search(60, b""), vec![b"alpha one".to_vec()]);
    // A write elsewhere changes data_version but not this scope: same snapshot.
    train(&database, &[row("beta three", "/two")]);
    let Response::ScopeReady {
        generation: untouched,
        ..
    } = prepare(61)
    else {
        panic!()
    };
    assert_eq!(untouched, first, "unchanged scope must reuse its index");
    // A write inside the scope shows up on the next open, including a repeat
    // of an existing command (recency) and a brand-new one.
    train(
        &database,
        &[row("alpha two", "/one"), row("alpha one", "/one")],
    );
    let Response::ScopeReady {
        generation: patched,
        ..
    } = prepare(62)
    else {
        panic!()
    };
    assert!(patched > first);
    let mut found = search(62, b"alpha");
    found.sort();
    assert_eq!(found, vec![b"alpha one".to_vec(), b"alpha two".to_vec()]);
    assert!(search(62, b"beta").is_empty());
    // Earlier connections keep their frozen snapshots.
    assert_eq!(search(60, b"alpha"), vec![b"alpha one".to_vec()]);
}
#[test]
fn global_scope_opens_on_the_current_index_and_pins_no_generation() {
    use flazsh_service::SearchScope;
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    call(&service, Request::Commit(vec![begin(1, b"cmd before")])).unwrap();
    call(&service, Request::Refresh).unwrap();
    call(
        &service,
        Request::PrepareSearchScope {
            token: 70,
            scope: SearchScope::Global,
        },
    )
    .unwrap();
    call(&service, Request::Commit(vec![begin(2, b"cmd after")])).unwrap();
    call(&service, Request::Refresh).unwrap();
    let Response::Search { page, .. } = call(
        &service,
        Request::SearchScopedOpen {
            scope_token: 70,
            query: b"cmd".to_vec(),
            limit: 20,
        },
    )
    .unwrap() else {
        panic!()
    };
    // A global scope entry holds no index of its own, so a closed picker never
    // pins an old generation; paging still freezes the index per open.
    assert!(page
        .commands
        .iter()
        .any(|command| command.as_ref() == b"cmd after"));
}
#[test]
fn previous_pages_replay_the_same_frozen_cursor_and_page_size() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    call(
        &service,
        Request::Commit(vec![
            begin(1, b"cmd first"),
            begin(2, b"cmd second"),
            begin(3, b"cmd third"),
        ]),
    )
    .unwrap();
    call(&service, Request::Refresh).unwrap();
    let Response::Search { token, page: first } = call(
        &service,
        Request::SearchOpen {
            query: b"cmd".to_vec(),
            limit: 1,
        },
    )
    .unwrap() else {
        panic!()
    };
    let Response::Search { page: second, .. } =
        call(&service, Request::SearchPage { token, limit: 1 }).unwrap()
    else {
        panic!()
    };
    let Response::Search { page: previous, .. } =
        call(&service, Request::SearchPrevious { token, limit: 20 }).unwrap()
    else {
        panic!()
    };
    assert_eq!(previous.commands, first.commands);
    assert_eq!(previous.generation, first.generation);
    let Response::Search { page: again, .. } =
        call(&service, Request::SearchPage { token, limit: 20 }).unwrap()
    else {
        panic!()
    };
    assert_eq!(again.commands, second.commands);
}

#[test]
fn three_hundred_identical_context_requests_all_ready_and_retain_contextual_suggestions() {
    let database = Database::new();
    let rows: Vec<_> = (0..20)
        .map(|session| TrainingRow {
            command: "git status --short",
            host: "fixture",
            directory: "/shared/project",
            session,
            status: 0,
        })
        .collect();
    train(&database, &rows);
    let service = database.start(Mode::ReadWrite);
    let replies: Vec<_> = (0..300)
        .map(|token| {
            service
                .try_request(Request::PrepareContext {
                    token,
                    directory: b"/shared/project".to_vec(),
                })
                .expect("identical300 context admission")
        })
        .collect();
    let mut version = None;
    for (token, reply) in replies.into_iter().enumerate() {
        let Response::ContextReady {
            token: actual,
            generation,
        } = reply
            .blocking_recv()
            .unwrap()
            .expect("identical contexts must coalesce")
        else {
            panic!()
        };
        assert_eq!(actual, token as u64);
        if let Some(first) = version {
            assert_eq!(generation, first);
        } else {
            version = Some(generation);
        }
    }
    for token in 0..300 {
        let Response::Suggestion(Some(suggestion)) = call(
            &service,
            Request::Suggest {
                context: Some(token),
                prefix: b"git st".to_vec(),
            },
        )
        .unwrap() else {
            panic!("shared token lost contextual model")
        };
        assert_eq!(suggestion.context_generation, version.unwrap());
        assert_eq!(suggestion.text.as_ref(), b"git status --short");
    }
    let Response::ContextReady { generation, .. } = call(
        &service,
        Request::PrepareContext {
            token: 700,
            directory: b"/shared/project".to_vec(),
        },
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(
        generation,
        version.unwrap(),
        "new token should bind the cached shared snapshot"
    );
    // A catalog refresh leaves cached overlays untouched; re-preparing afterwards
    // yields one new shared model rather than one generation per token binding.
    call(&service, Request::Refresh).unwrap();
    let mut refreshed = None;
    for token in [0, 149, 299, 700] {
        let Response::ContextReady { generation, .. } = call(
            &service,
            Request::PrepareContext {
                token,
                directory: b"/shared/project".to_vec(),
            },
        )
        .unwrap() else {
            panic!()
        };
        assert!(generation > version.unwrap());
        if let Some(first) = refreshed {
            assert_eq!(generation, first);
        } else {
            refreshed = Some(generation);
        }
    }
}
#[test]
fn edit_for_unbound_context_answers_global_suggestion_not_error() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let mut event = begin(1, b"make install");
    if let EventKind::Begin { started, .. } = &mut event.kind {
        *started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            * 1000;
    }
    call(&service, Request::Commit(vec![event])).unwrap();
    call(&service, Request::RefreshIfChanged).unwrap();
    let Response::Suggestion(Some(suggestion)) = call(
        &service,
        Request::Suggest {
            context: Some(987_654),
            prefix: b"make ".to_vec(),
        },
    )
    .unwrap() else {
        panic!("unbound token must fall back to global suggestions")
    };
    assert_eq!(suggestion.text.as_ref(), b"make install");
    // Context generation 0 tells the client the context is gone, so it resends CONTEXT.
    assert_eq!(suggestion.context_generation, 0);
}
#[test]
fn stats_count_global_fallbacks_context_preps_and_refreshes() {
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    assert_eq!(service.optional_stats().edits_global_fallback, 0);
    call(
        &service,
        Request::PrepareContext {
            token: 1,
            directory: b"/fixture".to_vec(),
        },
    )
    .unwrap();
    call(&service, Request::Refresh).unwrap();
    call(
        &service,
        Request::Suggest {
            context: Some(424_242),
            prefix: b"x".to_vec(),
        },
    )
    .unwrap();
    let stats = service.optional_stats();
    assert_eq!(stats.edits_global_fallback, 1);
    assert!(stats.context_preps >= 1 && stats.context_prep_max_us > 0);
    assert!(stats.refreshes >= 1);
}
#[test]
fn context_prep_completes_while_refresh_is_requested() {
    // Context preparation has its own lane: a refresh in flight must not delay CONTEXT.
    let database = Database::new();
    let service = database.start(Mode::ReadWrite);
    let refresh = service.try_request(Request::Refresh).unwrap();
    let started = std::time::Instant::now();
    call(
        &service,
        Request::PrepareContext {
            token: 5,
            directory: b"/fixture/lane".to_vec(),
        },
    )
    .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    drop(refresh);
}
