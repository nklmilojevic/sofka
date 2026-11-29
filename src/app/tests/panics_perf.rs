use super::*;
use ratatui::{Terminal, backend::TestBackend};
use std::sync::Mutex;
use std::time::Duration;

fn draw_once(app: &mut App, width: u16, height: u16) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
}

#[tokio::test]
async fn namespace_switch_with_configured_sort_on_last_column_never_panics_or_shifts() {
    let (mut app, _rx) = test_app();
    install_views(&mut app, "[views.pods]\nsort = \"MEM:desc\"\n");
    palette(&mut app, "pods all");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default"},
            "status": {"phase": "Running"}
        }),
    );
    let all_headers = app.display_headers();
    assert_eq!(all_headers[0], "NAMESPACE");
    assert_eq!(app.sort_column, Some(all_headers.len() - 1));
    assert_eq!(all_headers[app.sort_column.unwrap()], "MEM");
    assert!(app.sort_desc);
    draw_once(&mut app, 120, 24);

    // Switch from <all> to a single namespace via the `n` namespace picker.
    // Removing the leading NAMESPACE column shrinks headers by 1; draw_table
    // must not panic OOB and sort must stay anchored to MEM.
    app.ns_list = vec!["<all>".into(), "default".into(), "prod".into()];
    app.handle_key(press(KeyCode::Char('n'))).unwrap();
    for c in "default".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.namespace, "default");
    let single_headers = app.display_headers();
    assert_eq!(single_headers.len(), all_headers.len() - 1);
    assert_eq!(app.sort_column, Some(single_headers.len() - 1));
    assert_eq!(single_headers[app.sort_column.unwrap()], "MEM");
    assert!(app.sort_desc);
    draw_once(&mut app, 120, 24);

    // Switch back to <all> via `n` picker (`Up` moves from `default` to `<all>`).
    app.handle_key(press(KeyCode::Char('n'))).unwrap();
    app.handle_key(press(KeyCode::Up)).unwrap();
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert!(app.all_namespaces());
    let back_headers = app.display_headers();
    assert_eq!(back_headers[app.sort_column.unwrap()], "MEM");
    assert!(app.sort_desc);
    draw_once(&mut app, 120, 24);
}

#[tokio::test]
async fn namespace_switch_keeps_configured_middle_column_anchored_and_applies_ns_override() {
    let (mut app, _rx) = test_app();
    install_views(
        &mut app,
        r#"
        [views.pods]
        sort = "STATUS:asc"

        [views."pods@prod"]
        sort = "AGE:desc"
        "#,
    );
    palette(&mut app, "pods all");
    assert_eq!(app.display_headers()[app.sort_column.unwrap()], "STATUS");
    assert!(!app.sort_desc);

    app.ns_list = vec!["<all>".into(), "default".into(), "prod".into()];
    app.handle_key(press(KeyCode::Char('n'))).unwrap();
    for c in "default".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.display_headers()[app.sort_column.unwrap()], "STATUS");
    assert!(!app.sort_desc);
    draw_once(&mut app, 120, 24);

    // Switching to @prod picks up its namespace-scoped configured sort.
    app.handle_key(press(KeyCode::Char('n'))).unwrap();
    for c in "prod".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.display_headers()[app.sort_column.unwrap()], "AGE");
    assert!(app.sort_desc);
    draw_once(&mut app, 120, 24);

    // Switching back to <all> via `0` restores the base pods sort without shifting.
    app.handle_key(press(KeyCode::Char('0'))).unwrap();
    assert!(app.all_namespaces());
    assert_eq!(app.display_headers()[app.sort_column.unwrap()], "STATUS");
    assert!(!app.sort_desc);
    draw_once(&mut app, 120, 24);
}

#[tokio::test]
async fn user_namespace_column_sort_hides_in_single_ns_and_returns_in_all_ns() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "pods all");
    app.handle_key(press(KeyCode::Char('S'))).unwrap();
    for c in "NAMESPACE".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.sort_column, Some(0));
    assert_eq!(app.display_headers()[0], "NAMESPACE");

    app.ns_list = vec!["<all>".into(), "default".into()];
    app.handle_key(press(KeyCode::Char('n'))).unwrap();
    for c in "default".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.sort_column, None);
    draw_once(&mut app, 120, 24);

    app.handle_key(press(KeyCode::Char('0'))).unwrap();
    assert!(app.all_namespaces());
    assert_eq!(app.sort_column, Some(0));
    assert_eq!(app.display_headers()[0], "NAMESPACE");
    draw_once(&mut app, 120, 24);
}

#[tokio::test]
async fn draw_table_defends_against_out_of_bounds_sort_column() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "pods default");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default"},
            "status": {"phase": "Running"}
        }),
    );
    app.sort_column = Some(99);
    draw_once(&mut app, 120, 24);
}

#[tokio::test]
async fn sorting_custom_columns_with_nan_and_inf_never_panics_driftsort() {
    let (mut app, _rx) = test_app();
    install_views(
        &mut app,
        r#"
        [views.pods]
        replace = true
        columns = [
            { name = "NAME", builtin = "NAME" },
            { name = "SCORE", path = "/metadata/annotations/score", type = "number" },
            { name = "CAP", path = "/metadata/annotations/cap", type = "quantity" },
        ]
        "#,
    );
    palette(&mut app, "pods default");
    let scores = [
        "NaN", "10", "inf", "-inf", "2.5", "NaN", "-0", "0", "100", "nan", "1e309", "3", "bad",
        "50", "NaN", "-1", "7", "8", "9", "11", "12", "13", "14", "15", "16", "NaN", "17", "18",
        "19", "20", "21", "22", "23", "24", "25",
    ];
    let caps = [
        "NaNKi", "1Gi", "infm", "500m", "2", "1k", "NaN", "1e308Ki", "256Mi", "-inf", "100n",
        "2Ki", "500 m", "1e3Ki", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14",
        "15", "16", "17", "18", "19", "20", "21", "22", "23",
    ];
    for (i, (score, cap)) in scores.iter().zip(caps.iter()).enumerate() {
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {
                    "name": format!("pod-{i:02}"),
                    "namespace": "default",
                    "annotations": { "score": score, "cap": cap }
                }
            }),
        );
    }
    for header in ["SCORE", "CAP"] {
        app.handle_key(press(KeyCode::Char('S'))).unwrap();
        for c in header.chars() {
            app.handle_key(press(KeyCode::Char(c))).unwrap();
        }
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(app.rows().len(), scores.len());
        app.handle_key(press(KeyCode::Char('I'))).unwrap();
        assert_eq!(app.rows().len(), scores.len());
        draw_once(&mut app, 100, 24);
    }

    // Also verify SortKey::cmp_to directly on raw NaN / -0.0 / +0.0 / inf values.
    let mut keys = vec![
        SortKey::Num(f64::NAN),
        SortKey::Num(1.0),
        SortKey::Num(f64::NEG_INFINITY),
        SortKey::Num(-0.0),
        SortKey::Num(0.0),
        SortKey::Num(f64::INFINITY),
        SortKey::Num(f64::NAN),
        SortKey::Num(2.0),
    ];
    for i in 0..32 {
        keys.push(SortKey::Num(if i % 3 == 0 { f64::NAN } else { i as f64 }));
    }
    keys.sort_unstable_by(SortKey::cmp_to);
}

#[tokio::test]
async fn unified_quantity_filters_and_mem_formatting_work_through_keys() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "pods default");
    for name in ["tiny", "mid", "huge"] {
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": name, "namespace": "default"},
                "status": {"phase": "Running"}
            }),
        );
    }
    const KI: i64 = 1024;
    const MI: i64 = 1024 * KI;
    const TI: i64 = 1024 * 1024 * MI;
    app.handle_msg(Msg::Metrics {
        generation: app.generation,
        data: HashMap::from([
            ("default/tiny".into(), (250, 256 * KI)),
            ("default/mid".into(), (2_000, 512 * MI)),
            ("default/huge".into(), (1_500_000, 2 * TI)),
        ]),
        containers: HashMap::new(),
    });
    let (headers, rows) = app.snapshot_table();
    let mem_col = headers.iter().position(|h| h == "MEM").unwrap();
    let by_name: HashMap<String, String> = rows
        .into_iter()
        .map(|r| (r[0].clone(), r[mem_col].clone()))
        .collect();
    assert_eq!(by_name["tiny"], "256Ki");
    assert_eq!(by_name["mid"], "512Mi");
    assert_eq!(by_name["huge"], "2.0Ti");

    type_filter(&mut app, "cpu>=1k");
    assert_eq!(row_names(&app), ["huge"]);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    type_filter(&mut app, "mem>=1Ti");
    assert_eq!(row_names(&app), ["huge"]);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    type_filter(&mut app, "mem<=256Ki");
    assert_eq!(row_names(&app), ["tiny"]);
}

#[tokio::test]
async fn attached_quoted_selectors_work_through_filter_input() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "pods default");
    type_filter(&mut app, r#"-l"app=api,env=prod" -f'spec.nodeName=node-1'"#);
    assert_eq!(
        app.applied_filter_labels.as_deref(),
        Some("app=api,env=prod")
    );
    assert_eq!(
        app.applied_filter_fields.as_deref(),
        Some("spec.nodeName=node-1")
    );
    assert_eq!(app.parsed_filter().error(), None);

    app.handle_key(press(KeyCode::Esc)).unwrap();
    type_filter(&mut app, "-l'tier in (web, api)'");
    assert_eq!(
        app.applied_filter_labels.as_deref(),
        Some("tier in (web, api)")
    );
    assert_eq!(app.parsed_filter().error(), None);
}

#[tokio::test]
async fn logs_toggle_timestamps_never_panics_with_brackets_utf8_or_json() {
    let (mut app, _rx) = test_app();
    app.mode = Mode::Logs;
    app.return_mode = Mode::Table;
    app.handle_msg(Msg::LogLines {
        generation: app.log_gen,
        lines: vec![
            r#"["x] 2026-01-01T00:00:00Z "]"#.into(),
            r#"["é] 2026-01-01T00:00:00Z "]"#.into(),
            r#"["\u0041\u0041\u0041\u0041\u0041\u0041\u0041\u0041] 2026-01-01T00:00:00Z "]"#.into(),
            r#"[hello world] 2026-01-01T00:00:00Z {"level":"info","msg":"hi"}"#.into(),
            r#"[pod:app] 2026-01-01T00:00:00Z {"level":"info","msg":"structured"}"#.into(),
            "[pod:app] 2026-01-01T00:00:00Z plain message".into(),
        ],
    });
    // Cycle Raw -> Record -> Pretty -> Raw while toggling timestamps on/off at
    // every mode via handle_key.
    for _ in 0..3 {
        for _ in 0..3 {
            app.handle_key(press(KeyCode::Char('t'))).unwrap();
            draw_once(&mut app, 100, 24);
        }
        app.handle_key(press(KeyCode::Char('J'))).unwrap();
        draw_once(&mut app, 100, 24);
    }
    // Ensure real prefixed timestamp lines still toggle properly.
    if !app.logs.timestamps {
        app.handle_key(press(KeyCode::Char('t'))).unwrap();
    }
    assert!(
        app.logs
            .view
            .lines
            .iter()
            .any(|l| l == "[pod:app] 2026-01-01T00:00:00Z plain message")
    );
    app.handle_key(press(KeyCode::Char('t'))).unwrap();
    assert!(
        app.logs
            .view
            .lines
            .iter()
            .any(|l| l == "[pod:app] plain message")
    );
}

#[tokio::test]
async fn paused_out_of_order_log_batch_keeps_scroll_anchor() {
    let (mut app, _rx) = test_app();
    app.mode = Mode::Logs;
    app.return_mode = Mode::Table;
    app.handle_msg(Msg::LogLines {
        generation: app.log_gen,
        lines: (1000..1020)
            .map(|s| format!("2026-01-01T00:{:02}:{:02}Z anchor-{s}", s / 60, s % 60))
            .collect(),
    });
    draw_once(&mut app, 100, 12);
    // Pause autoscroll by pressing Home then moving down 5 lines via handle_key.
    app.handle_key(press(KeyCode::Home)).unwrap();
    for _ in 0..5 {
        app.handle_key(press(KeyCode::Down)).unwrap();
    }
    assert!(!app.logs.follow);
    let anchored_before = app.logs.view.lines[app.logs.view.scroll].clone();
    assert!(anchored_before.contains("anchor-1005"), "{anchored_before}");

    // Deliver a batch of 500 earlier out-of-order lines in one Msg::LogLines.
    let batch: Vec<String> = (0..500)
        .rev()
        .map(|s| format!("2026-01-01T00:{:02}:{:02}Z early-{s}", s / 60, s % 60))
        .collect();
    app.handle_msg(Msg::LogLines {
        generation: app.log_gen,
        lines: batch,
    });
    let anchored_after = app.logs.view.lines[app.logs.view.scroll].clone();
    assert_eq!(anchored_after, anchored_before);
}

#[tokio::test]
async fn logs_enforce_per_line_and_total_byte_budgets() {
    // 1. BoundedLineReader caps oversized lines on a UTF-8 char boundary.
    let huge_utf8 = format!(
        "2026-01-01T00:00:00Z {}\n2026-01-01T00:00:01Z next\n",
        "🦀".repeat(logs::MAX_LOG_LINE_BYTES)
    );
    let mut cursor = futures_util::io::Cursor::new(huge_utf8.into_bytes());
    let mut reader = crate::app::log_follow::BoundedLineReader::default();
    let first = reader
        .next_line(&mut cursor, logs::MAX_LOG_LINE_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert!(first.len() <= logs::MAX_LOG_LINE_BYTES);
    assert!(first.starts_with("2026-01-01T00:00:00Z "));
    assert!(first.ends_with(logs::TRUNCATED_SUFFIX));
    let second = reader
        .next_line(&mut cursor, logs::MAX_LOG_LINE_BYTES)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second, "2026-01-01T00:00:01Z next");

    // 1b. Exact max_bytes CRLF line must NOT be truncated by its trailing `\r`.
    let exact_crlf = format!("{}\r\nafter\r\n", "a".repeat(32));
    let mut cursor = futures_util::io::Cursor::new(exact_crlf.into_bytes());
    let first = reader.next_line(&mut cursor, 32).await.unwrap().unwrap();
    assert_eq!(first, "a".repeat(32));
    let second = reader.next_line(&mut cursor, 32).await.unwrap().unwrap();
    assert_eq!(second, "after");

    // 2. LogsView evicts oldest lines when total raw bytes exceed byte_cap.
    let (mut app, _rx) = test_app();
    app.mode = Mode::Logs;
    app.logs.byte_cap = 2048;
    let lines: Vec<String> = (0..100)
        .map(|i| format!("line-{i:03}-{}", "x".repeat(90)))
        .collect();
    app.handle_msg(Msg::LogLines {
        generation: app.log_gen,
        lines,
    });
    assert!(app.logs.raw_bytes <= 2048);
    assert!(app.logs.view.lines.len() < 100);
    assert!(
        app.logs
            .view
            .lines
            .back()
            .is_some_and(|l| l.starts_with("line-099-"))
    );
}

#[tokio::test]
async fn logs_warnings_only_keeps_pino_numeric_levels_across_json_views() {
    let (mut app, _rx) = test_app();
    app.mode = Mode::Logs;
    app.return_mode = Mode::Table;
    app.handle_msg(Msg::LogLines {
        generation: app.log_gen,
        lines: vec![
            r#"{"level":20,"msg":"pino-debug"}"#.into(),
            r#"{"level":30,"msg":"request error: pino-info"}"#.into(),
            r#"{"level":30,"msg":"request error: pino-trunc-info"#.into(),
            r#"app: {"level":30,"msg":"request error: pino-prefix-info"}"#.into(),
            r#"{"level":40,"msg":"pino-warn"}"#.into(),
            r#"{"level":50,"msg":"pino-error"}"#.into(),
            r#"{"level":60,"msg":"pino-fatal"}"#.into(),
            r#"{"lvl":50,"msg":"pino-lvl-error"}"#.into(),
            r#"{"level":null,"severity":"ERROR","msg":"pino-null-shadow"}"#.into(),
            r#"[pod:app] 2026-01-01T00:00:00Z {"level":50,"msg":"pino-prefixed"}"#.into(),
            r#"app: {"level":50,"msg":"pino-truncated"#.into(),
        ],
    });
    app.handle_key(ctrl(KeyCode::Char('z'))).unwrap();
    assert!(app.logs.warnings_only);
    for _ in 0..3 {
        let text = app.filtered_log_text();
        assert!(!text.contains("pino-debug"), "{text}");
        assert!(!text.contains("pino-info"), "{text}");
        assert!(!text.contains("pino-trunc-info"), "{text}");
        assert!(!text.contains("pino-prefix-info"), "{text}");
        assert!(text.contains("pino-warn"), "{text}");
        assert!(text.contains("pino-error"), "{text}");
        assert!(text.contains("pino-fatal"), "{text}");
        assert!(text.contains("pino-lvl-error"), "{text}");
        assert!(text.contains("pino-null-shadow"), "{text}");
        assert!(text.contains("pino-prefixed"), "{text}");
        assert!(text.contains("pino-truncated"), "{text}");
        app.handle_key(press(KeyCode::Char('J'))).unwrap();
    }
}

#[tokio::test]
async fn selector_logs_include_native_sidecar_init_containers() {
    let pod_json = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": "api-0", "namespace": "default", "uid": "u-1", "resourceVersion": "2"},
        "spec": {
            "initContainers": [
                {"name": "migrate", "image": "busybox"},
                {"name": "envoy", "image": "envoy", "restartPolicy": "Always"}
            ],
            "containers": [
                {"name": "app", "image": "app"}
            ]
        },
        "status": {"phase": "Running"}
    });
    let pod: Pod = serde_json::from_value(pod_json.clone()).unwrap();
    assert_eq!(
        crate::app::log_follow::selector_container_names(&pod),
        ["app", "envoy"]
    );

    // End-to-end through `handle_key('l')` on a Deployment: verify log HTTP
    // requests are opened for both `app` and `envoy`, and not for `migrate`.
    let (mut app, mut rx) = test_app();
    app.switch_kind("deployments");
    apply(
        &mut app,
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "api", "namespace": "default"},
            "spec": {"selector": {"matchLabels": {"app": "api"}}}
        }),
    );
    app.table_state.select(Some(0));
    let seen_containers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_containers);
    let paths_clone = Arc::clone(&seen_paths);
    app.cluster.client = kube::Client::new(
        tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let path = request.uri().path().to_owned();
            let query = request.uri().query().unwrap_or_default().to_owned();
            paths_clone.lock().unwrap().push(format!("{path}?{query}"));
            let body = if path.ends_with("/log") {
                if let Some(c) = query.split('&').find_map(|p| p.strip_prefix("container=")) {
                    seen_clone.lock().unwrap().push(c.to_string());
                    open_body(format!("2026-01-01T00:00:00Z hello from {c}\n"))
                } else {
                    open_body("")
                }
            } else if path.ends_with("/pods/api-0") {
                closed_body(pod_json.to_string())
            } else if query.contains("watch=true") {
                open_body("")
            } else {
                closed_body(
                    json!({
                        "apiVersion": "v1", "kind": "PodList",
                        "metadata": {"resourceVersion": "1"},
                        "items": [pod_json]
                    })
                    .to_string(),
                )
            };
            async move { Ok::<_, std::convert::Infallible>(http::Response::new(body)) }
        }),
        "default",
    );
    app.handle_key(press(KeyCode::Char('l'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);

    let wait_res = tokio::time::timeout(Duration::from_secs(2), async {
        while app.logs.view.lines.len() < 2 {
            if let Some(msg) = rx.recv().await {
                app.handle_msg(msg);
            }
        }
    })
    .await;
    assert!(
        wait_res.is_ok(),
        "timed out waiting for sidecar logs; paths={:?}, requested={:?}, lines={:?}",
        seen_paths.lock().unwrap(),
        seen_containers.lock().unwrap(),
        app.logs.view.lines
    );
    let requested = seen_containers.lock().unwrap().clone();
    assert!(requested.iter().any(|c| c == "app"), "{requested:?}");
    assert!(requested.iter().any(|c| c == "envoy"), "{requested:?}");
    assert!(!requested.iter().any(|c| c == "migrate"), "{requested:?}");
    let text = app.filtered_log_text();
    assert!(text.contains("[api-0:app]"), "{text}");
    assert!(text.contains("[api-0:envoy]"), "{text}");
    app.handle_key(press(KeyCode::Esc)).unwrap();
}

#[test]
fn emit_xray_handles_owner_reference_cycles_and_deep_chains() {
    let obj_with_uid = |name: &str, uid: &str| -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet",
            "metadata": {"name": name, "namespace": "default", "uid": uid}
        }))
        .unwrap()
    };

    // Self-cycle: A -> A
    let a = obj_with_uid("a", "uid-a");
    let mut children = HashMap::new();
    children.insert("uid-a".to_string(), vec![("replicaset".into(), a.clone())]);
    let mut items = Vec::new();
    emit_xray("replicaset", &a, 0, &children, &mut items);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "a");

    // 2-node cycle: A -> B -> A
    let b = obj_with_uid("b", "uid-b");
    let mut children = HashMap::new();
    children.insert("uid-a".to_string(), vec![("replicaset".into(), b.clone())]);
    children.insert("uid-b".to_string(), vec![("replicaset".into(), a.clone())]);
    let mut items = Vec::new();
    emit_xray("replicaset", &a, 0, &children, &mut items);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].name, "a");
    assert_eq!(items[1].name, "b");

    // Pathological depth > 64 is capped cleanly.
    let mut children = HashMap::new();
    for i in 0..100 {
        let child = obj_with_uid(&format!("n-{i}"), &format!("uid-{}", i + 1));
        children.insert(format!("uid-{i}"), vec![("replicaset".into(), child)]);
    }
    let root = obj_with_uid("root", "uid-0");
    let mut items = Vec::new();
    emit_xray("replicaset", &root, 0, &children, &mut items);
    assert_eq!(items.len(), 65);

    // Adversarial diamond DAG (2^30 paths without a total item cap) terminates
    // cleanly at the 10_000 item budget.
    let mut diamond = HashMap::new();
    for level in 0..30 {
        let left = obj_with_uid(&format!("l-{level}"), &format!("l-{}", level + 1));
        let right = obj_with_uid(&format!("r-{level}"), &format!("r-{}", level + 1));
        let pair = vec![("replicaset".into(), left), ("replicaset".into(), right)];
        if level == 0 {
            diamond.insert("root".to_string(), pair);
        } else {
            diamond.insert(format!("l-{level}"), pair.clone());
            diamond.insert(format!("r-{level}"), pair);
        }
    }
    let root = obj_with_uid("root", "root");
    let mut items = Vec::new();
    emit_xray("replicaset", &root, 0, &diamond, &mut items);
    assert_eq!(items.len(), 10_000);
}

#[test]
fn csr_decision_body_guards_non_object_status() {
    for bad_status in [
        Value::Null,
        json!("unexpected"),
        json!(42),
        json!(true),
        json!(["not", "an", "object"]),
    ] {
        let csr: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "certificates.k8s.io/v1",
            "kind": "CertificateSigningRequest",
            "metadata": {"name": "csr-1"},
            "status": bad_status,
        }))
        .unwrap();
        let body = csr_decision_body(
            &csr,
            "certificates.k8s.io/v1",
            "CertificateSigningRequest",
            true,
            "2026-01-01T00:00:00Z",
        );
        let conds = body
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .expect("status.conditions must be an array");
        assert_eq!(conds.len(), 1);
        assert_eq!(conds[0]["type"], "Approved");
    }
}

#[tokio::test]
async fn table_column_widths_large_store_avoids_full_store_scan() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "pods default");
    for i in 0..700 {
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": format!("pod-{i:04}"), "namespace": "default", "resourceVersion": "1"},
                "status": {"phase": "Running"}
            }),
        );
    }
    draw_once(&mut app, 120, 24);
    let warmed_after_initial = app.rows_cache.borrow().cells.len();
    assert!(
        warmed_after_initial <= 30,
        "large table should only measure visible rows, not all 700 (warmed {warmed_after_initial})"
    );

    // Watch update on an offscreen pod must not trigger a full-store width scan.
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "pod-0699", "namespace": "default", "resourceVersion": "2"},
            "status": {"phase": "Succeeded"}
        }),
    );
    draw_once(&mut app, 120, 24);
    let warmed_after_watch = app.rows_cache.borrow().cells.len();
    assert!(
        warmed_after_watch <= 30,
        "watch event on large table must not scan all 700 rows (warmed {warmed_after_watch})"
    );

    // Scrolling via handle_key measures only the newly visible page.
    app.handle_key(press(KeyCode::PageDown)).unwrap();
    draw_once(&mut app, 120, 24);
    let warmed_after_page = app.rows_cache.borrow().cells.len();
    assert!(warmed_after_page < 100, "warmed {warmed_after_page}");
}

#[tokio::test]
async fn open_events_for_batches_initial_list_until_init_done() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default", "uid": "pod-uid-1"},
            "status": {"phase": "Running"}
        }),
    );
    app.table_state.select(Some(0));
    let event_items: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "apiVersion": "v1", "kind": "Event",
                "metadata": {"name": format!("ev-{i:02}"), "namespace": "default", "resourceVersion": "1"},
                "involvedObject": {"kind": "Pod", "name": "web", "namespace": "default", "uid": "pod-uid-1"},
                "type": "Normal",
                "reason": "Started",
                "message": format!("event message {i}"),
                "lastTimestamp": "2026-01-01T00:00:00Z"
            })
        })
        .collect();
    let list_body = json!({
        "apiVersion": "v1", "kind": "EventList",
        "metadata": {"resourceVersion": "1"},
        "items": event_items
    })
    .to_string();
    app.cluster.client = kube::Client::new(
        tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let query = request.uri().query().unwrap_or_default().to_owned();
            let body = if query.contains("watch=true") {
                open_body("")
            } else {
                closed_body(list_body.clone())
            };
            async move { Ok::<_, std::convert::Infallible>(http::Response::new(body)) }
        }),
        "default",
    );

    // Open events via `E` key.
    app.handle_key(press(KeyCode::Char('E'))).unwrap();
    assert_eq!(app.mode, Mode::Events);

    // Receive the first Msg::Events snapshot, then drain briefly to verify no
    // per-InitApply storm of snapshots was emitted.
    let mut snapshots = 0usize;
    let first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(msg) = rx.recv().await {
                if matches!(&msg, Msg::Events { .. }) {
                    return msg;
                }
                app.handle_msg(msg);
            }
        }
    })
    .await
    .unwrap();
    snapshots += 1;
    app.handle_msg(first);

    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(msg) = rx.try_recv() {
        if matches!(&msg, Msg::Events { .. }) {
            snapshots += 1;
        }
        app.handle_msg(msg);
    }

    assert_eq!(
        snapshots, 1,
        "initial event list of 25 events should emit 1 snapshot on InitDone, not {snapshots}"
    );
    let rendered = app
        .detail
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("event message 0"), "{rendered}");
    assert!(rendered.contains("event message 24"), "{rendered}");
    app.handle_key(press(KeyCode::Esc)).unwrap();
}
