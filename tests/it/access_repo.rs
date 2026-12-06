//! The scenes shipped from this repo start with `VITRAL_ACCESS=enforce`, with no public function
//! lacking `access` and no public `action`, and the lint in `src/access_lint.rs` flags exactly what
//! the load rejects. Needs Postgres.
//!
//! Each set is what a deployment loads together (scenes that share a single namespace): the repo
//! folders and the mixes copied into a `SCENES_DIR`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use vitral::access::{self, Mode};
use vitral::access_lint;
use vitral::harness::TestServer;

use crate::support;
use support::{Dir, booking_set, crm_set, keep, names_in_error, orgs_set, scene_files, stripped};

/// The scene sets that get deployed, with a label.
fn sets() -> Vec<(&'static str, Vec<PathBuf>)> {
    vec![
        ("scenes/", scene_files("scenes")),
        ("templates/scenes-repo", scene_files("templates/scenes-repo/scenes")),
        ("templates/crm + members.ts", crm_set()),
        ("templates/booking + members.ts", booking_set()),
        ("templates/dev", scene_files("templates/dev/scenes")),
        ("scenes/orgs", orgs_set()),
    ]
}

#[tokio::test]
async fn repo_scenes_start_under_enforce() {
    for (label, files) in sets() {
        let dir = Dir::new(&files, keep);
        let server = TestServer::start_with(dir.path(), false, Mode::Enforce)
            .await
            .unwrap_or_else(|err| panic!("[{label}] does not start under enforce: {err}"));
        let report = access::report(&server.engine.registry_snapshot());
        assert!(report.missing.is_empty(), "[{label}] without access: {:?}", report.missing);
        assert!(!report.by_mode.is_empty(), "[{label}] no function declares access");
        server.shutdown().await;
    }
}

#[tokio::test]
async fn scenes_folder_declares_each_function_mode() {
    let dir = Dir::new(&scene_files("scenes"), keep);
    let server = TestServer::start_with(dir.path(), false, Mode::Enforce).await.unwrap();
    let registry = server.engine.registry_snapshot();
    let report = access::report(&registry);
    let mode = |name: &str| {
        registry.funcs().find(|(n, _)| n.as_str() == name).and_then(|(_, f)| f.access.as_ref().map(|a| a.label())).unwrap_or("-")
    };
    for name in [
        "listTasks", "addTask", "listProducts", "listPings", "reserveAttachment", "searchTasks", "nearestNotes", "membersList",
    ] {
        assert_eq!(mode(name), "member", "{name}");
    }
    for name in ["memberAdd", "memberSetRole", "memberRemove"] {
        assert_eq!(mode(name), "role", "{name}");
    }
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    // `deliverPing` is no longer a public action.
    assert!(registry.funcs().all(|(n, f)| n != "deliverPing" || f.internal));
    // The codegen comment carries each function's mode.
    let api = vitral::codegen::api(&registry);
    assert!(api.contains("  /** access: member */\n  \"listTasks\":"), "{api}");
    assert!(!api.contains("access: undeclared"), "{api}");
    server.shutdown().await;
}

#[tokio::test]
async fn lint_and_load_flag_the_same_set() {
    for (label, files) in sets() {
        let dir = Dir::new(&files, stripped);
        let lint: BTreeSet<String> = access_lint::check_dir(dir.path())
            .unwrap()
            .findings
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert!(lint.len() >= 2, "[{label}] the lint flagged nothing: {lint:?}");
        let err = match TestServer::start_with(dir.path(), false, Mode::Enforce).await {
            Ok(_) => panic!("[{label}] started under enforce without access"),
            Err(err) => err,
        };
        let load = names_in_error(&err);
        assert_eq!(lint, load, "[{label}] the lint and the load do not flag the same set\n{err}");
        // With `warn` it starts and leaves the warning: the change does not break anyone who has not annotated yet.
        TestServer::start_with(dir.path(), false, Mode::Warn)
            .await
            .unwrap_or_else(|err| panic!("[{label}] does not start under warn: {err}"))
            .shutdown()
            .await;
    }
}
